//! CLI copies use a separate root from interactive Files drops. Each
//! endpoint pins its registration until disconnect. Collect names only,
//! hash bounded pages and stream bytes through the common upload path.
use super::{Active, FileStream, Host, Root, Stamp, Upload, lock, read_file, transfer};
use anyhow::{Context as _, ensure};
use cap_fs_ext::{DirExt as _, FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, OpenOptions};
use deck_protocol::{
    control::{self, Project, Reply},
    files::{COPY_FILES, COPY_PAGE, CopyEntry},
};

pub(super) struct Scope {
    root: Root,
    device: u64,
    inode: u64,
    pending: Option<std::collections::btree_set::IntoIter<String>>,
}

impl Scope {
    fn open(
        &self,
        stream: &mut super::Verification,
        host: &Host,
        source: bool,
    ) -> anyhow::Result<Dir> {
        ensure!(source == self.pending.is_some(), "wrong copy direction");
        if let Root::Project(item) = &self.root {
            ensure!(
                lock(&host.work.registry).projects.contains(item),
                "project registration changed"
            );
            stream.verify(item)?;
        }
        // A replacement directory can have the same canonical path and
        // Git origin. Descend through the handle we actually checked.
        let directory = self.root.open()?;
        let current = directory.dir_metadata()?;
        ensure!(
            current.dev() == self.device && current.ino() == self.inode,
            "copy root changed"
        );
        Ok(directory)
    }
}

fn describe(root: &Dir, path: &str) -> anyhow::Result<Option<CopyEntry>> {
    let Some(parent) = transfer::parent(root, path, false)? else {
        return Ok(None);
    };
    let name = transfer::leaf(path);
    let Some(before) = Stamp::read(&parent, name)? else {
        return Ok(None);
    };
    let file = parent.open_with(
        name,
        OpenOptions::new().read(true).follow(FollowSymlinks::No),
    )?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() == before.size,
        "source changed: {path}"
    );
    let mut digest = blake3::Hasher::new();
    use std::io::Read as _;
    let count = std::io::copy(&mut file.take(before.size.saturating_add(1)), &mut digest)?;
    ensure!(
        count == before.size && Stamp::read(&parent, name)?.as_ref() == Some(&before),
        "file changed: {path}"
    );
    #[cfg(unix)]
    let executable = {
        use cap_std::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    Ok(Some(CopyEntry {
        path: path.to_owned(),
        size: count,
        digest: *digest.finalize().as_bytes(),
        executable,
    }))
}

impl FileStream {
    pub(super) fn start_copy(
        &mut self,
        host: &Host,
        project: &Project,
        source: Option<&str>,
    ) -> anyhow::Result<()> {
        ensure!(
            self.copy.is_none() && self.verified.desktop.is_empty() && self.temporary.is_none(),
            "already bound to a copy"
        );
        let root = match project.id.as_str() {
            control::TEMP => Root::Folder(transfer::temporary_folder()?),
            control::DOWNLOADS => Root::Downloads(dunce::canonicalize(crate::home_folder()?)?),
            id => {
                let checkout = host.work.checkout(id)?;
                ensure!(
                    checkout.project.worktree == project.worktree,
                    "different worktree"
                );
                Root::Project(checkout)
            }
        };
        let dir = root.open()?;
        let pending = if let Some(path) = source {
            let parent = transfer::parent(&dir, path, false)?.context("source folder missing")?;
            let name = transfer::leaf(path);
            let files = if parent.symlink_metadata(name)?.is_dir() {
                transfer::collect_files(&parent.open_dir_nofollow(name)?, path, COPY_FILES)?
            } else {
                std::collections::BTreeSet::from([path.to_owned()])
            };
            ensure!(!files.is_empty(), "no files to copy");
            Some(files.into_iter())
        } else {
            None
        };
        let identity = dir.dir_metadata()?;
        self.copy = Some(Scope {
            root,
            device: identity.dev(),
            inode: identity.ino(),
            pending,
        });
        Ok(())
    }

    pub(super) fn copy_page(&mut self, host: &Host) -> anyhow::Result<Reply> {
        let scope = self.copy.as_mut().context("start a copy first")?;
        let root = scope.open(&mut self.verified, host, true)?;
        let pending = scope.pending.as_mut().context("no copy source")?;
        let mut entries = Vec::new();
        let mut bytes = 0u64;
        for path in pending.by_ref().take(COPY_PAGE) {
            let entry =
                describe(&root, &path)?.with_context(|| format!("file disappeared: {path}"))?;
            bytes = bytes.saturating_add(entry.size);
            entries.push(entry);
            if bytes >= 64 * 1024 * 1024 {
                break;
            }
        }
        Ok(Reply::Copies {
            entries,
            more: pending.len() != 0,
        })
    }

    pub(super) fn copy_plan(
        &mut self,
        host: &Host,
        entries: Vec<CopyEntry>,
    ) -> anyhow::Result<Reply> {
        let scope = self.copy.as_ref().context("start a copy first")?;
        let root = scope.open(&mut self.verified, host, false)?;
        ensure!(entries.len() <= COPY_PAGE, "oversized copy page");
        let mut missing = Vec::new();
        for entry in entries {
            if let Some(existing) = describe(&root, &entry.path)? {
                ensure!(
                    existing.digest == entry.digest,
                    "copy won't overwrite {}",
                    entry.path
                );
            } else {
                missing.push(entry);
            }
        }
        Ok(Reply::Copies {
            entries: missing,
            more: false,
        })
    }

    pub(super) fn copy_file(
        &mut self,
        host: &Host,
        entry: &CopyEntry,
        read: bool,
    ) -> anyhow::Result<()> {
        let scope = self.copy.as_ref().context("start a copy first")?;
        let root = scope.open(&mut self.verified, host, read)?;
        let parent = transfer::parent(&root, &entry.path, !read)?.context("missing copy folder")?;
        let name = transfer::leaf(&entry.path);
        self.active = if read {
            read_file(&parent, name, entry.size)?
        } else {
            let mut upload = Upload::new(
                scope.root.clone(),
                entry.path.clone(),
                parent,
                name.to_owned(),
                entry.size,
                None,
            )?;
            upload.integrity = Some((entry.digest, Box::new(blake3::Hasher::new())));
            #[cfg(unix)]
            if entry.executable {
                use cap_std::fs::{Permissions, PermissionsExt as _};
                upload.file.set_permissions(Permissions::from_mode(0o755))?;
            }
            Active::Writing(Box::new(upload))
        };
        Ok(())
    }
}

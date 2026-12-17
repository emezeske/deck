//! A control connection owns at most one open file. Disconnecting or
//! cancelling drops the staging file. Only Finish makes a copy visible.
use super::{Host, lock, projects, transfer};
use crate::{files, platform};
use anyhow::{Context as _, bail, ensure};
use cap_fs_ext::{DirExt as _, FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, File, OpenOptions};
use deck_protocol::{
    SurfaceKind,
    control::{Checkout, Reply},
    files::{CHUNK, FileCommand, Kind},
};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(crate) struct FileStream {
    active: Active,
    search: Option<Box<super::source::Search>>,
    verified: Verification,
}

#[derive(Default)]
enum Active {
    #[default]
    Idle,
    Reading(std::fs::File, u64),
    Writing(Box<Upload>),
}

struct Upload {
    checkout: Checkout,
    relative: String,
    parent: Dir,
    temporary: String,
    name: String,
    file: File,
    remaining: u64,
}

impl Upload {
    // A concurrent rename can leave an unrelated file under the staging
    // name. Compare open handles before publishing or cleaning it up.
    fn check_temporary(&self) -> std::io::Result<()> {
        let file = self.parent.open_with(
            &self.temporary,
            OpenOptions::new().write(true).follow(FollowSymlinks::No),
        )?;
        let current = file.metadata()?;
        let expected = self.file.metadata()?;
        if current.dev() != expected.dev() || current.ino() != expected.ino() {
            return Err(std::io::Error::other("staging file replaced"));
        }
        Ok(())
    }

    fn check_destination(&self, host: &Host) -> anyhow::Result<()> {
        ensure!(
            lock(&host.work.registry).projects.contains(&self.checkout),
            "project registration changed"
        );
        ensure!(
            projects::folder(Path::new(&self.checkout.path))? == self.checkout.path,
            "project moved"
        );
        let current = parent(&self.checkout, &self.relative)?.dir_metadata()?;
        let expected = self.parent.dir_metadata()?;
        ensure!(
            current.dev() == expected.dev() && current.ino() == expected.ino(),
            "destination moved"
        );
        self.check_temporary()?;
        Ok(())
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if let Err(error) = self
            .check_temporary()
            .and_then(|()| self.parent.remove_file(&self.temporary))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error,"removing unfinished copy");
        }
    }
}

fn validate_name(name: &str) -> anyhow::Result<()> {
    ensure!(
        !name.contains('/') && !name.starts_with(".deck-part-"),
        "expected one file name"
    );
    transfer::validate(name)
}

// A recursive copy uses a fresh control connection per endpoint. Running
// two Git processes per file would dominate even a local copy. Reuse the
// origin check briefly on that link only, while the repository identity
// and config are unchanged. Every access still validates the registered
// path and descends from an open checkout handle without following links.
#[derive(Default)]
struct Verification(Option<(Checkout, blake3::Hash, std::time::Instant)>);

fn config(project: &Checkout) -> Option<blake3::Hash> {
    let root = transfer::root(project).ok()?;
    let identity = root.dir_metadata().ok()?;
    let git = root.open_dir_nofollow(".git").ok()?;
    if !git.symlink_metadata("config").ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    git.open_with(
        "config",
        OpenOptions::new().read(true).follow(FollowSymlinks::No),
    )
    .ok()?
    .take(65_537)
    .read_to_end(&mut bytes)
    .ok()?;
    if bytes.len() > 65_536
        || bytes
            .windows(8)
            .any(|w| w.eq_ignore_ascii_case(b"[include"))
    {
        return None;
    }
    Some(
        blake3::Hasher::new()
            .update(&identity.dev().to_le_bytes())
            .update(&identity.ino().to_le_bytes())
            .update(&bytes)
            .finalize(),
    )
}

impl Verification {
    fn verify(&mut self, project: &Checkout) -> anyhow::Result<()> {
        if project.project.remote.is_none() {
            return projects::verify(project);
        }
        let stamp = config(project);
        if let Some((previous, hash, time)) = &self.0
            && previous == project
            && stamp == Some(*hash)
            && time.elapsed() < std::time::Duration::from_secs(2)
        {
            ensure!(
                projects::folder(Path::new(&project.path))? == project.path,
                "project moved"
            );
            return Ok(());
        }
        projects::verify(project)?;
        self.0 = stamp.map(|hash| (project.clone(), hash, std::time::Instant::now()));
        Ok(())
    }

    fn project_path(
        &mut self,
        host: &Host,
        directory: &str,
        name: &str,
    ) -> anyhow::Result<(Checkout, String)> {
        validate_name(name)?;
        let path = Path::new(directory);
        ensure!(path.is_absolute(), "expected an absolute path");
        let (project, relative) = lock(&host.work.registry)
            .projects
            .iter()
            .filter_map(|project| {
                let root = dunce::simplified(Path::new(&project.path));
                Some((project, path.strip_prefix(root).ok()?))
            })
            .max_by_key(|(item, _)| item.path.len())
            .map(|(item, path)| (item.clone(), path.to_owned()))
            .context("file changes and copies require a registered project")?;
        self.verify(&project)?;
        let path = relative.join(name);
        let mut path = path.to_str().context("invalid project path")?.to_owned();
        if cfg!(windows) {
            path = path.replace('\\', "/");
        }
        Ok((project, path))
    }

    fn checked(&mut self, host: &Host, directory: &str, name: &str) -> anyhow::Result<Dir> {
        let (project, path) = self.project_path(host, directory, name)?;
        parent(&project, &path)
    }
}

fn parent(project: &Checkout, path: &str) -> anyhow::Result<Dir> {
    transfer::parent(&transfer::root(project)?, path, false)?.context("parent directory is gone")
}

fn split(path: &Path) -> anyhow::Result<(&str, &str)> {
    Ok((
        path.parent()
            .and_then(Path::to_str)
            .context("invalid parent")?,
        path.file_name()
            .and_then(|name| name.to_str())
            .context("invalid file name")?,
    ))
}

fn resolve(directory: &str, path: &str) -> anyhow::Result<Reply> {
    let base = if path.starts_with("~/") || path.starts_with("~\\") {
        PathBuf::from(crate::home_folder()?).join(&path[2..])
    } else {
        Path::new(directory).join(path)
    };
    ensure!(base.is_absolute(), "expected an absolute base folder");
    let path =
        dunce::canonicalize(&base).with_context(|| format!("locating {}", base.display()))?;
    let mut entry = files::entry(&path)?;
    ensure!(entry.kind != Kind::Link, "not a regular file or directory");
    if entry.kind == Kind::Other {
        let mut bytes = [0; 4096];
        let count = std::fs::File::open(&path)?.read(&mut bytes)?;
        // A prefix can end partway through a UTF-8 character.
        let text = match std::str::from_utf8(&bytes[..count]) {
            Ok(_) => true,
            Err(error) => error.error_len().is_none() && entry.size > count as u64,
        };
        if !bytes[..count].contains(&0) && text {
            entry.kind = Kind::Text;
        }
    }
    Ok(Reply::Resolved {
        path: path.to_str().context("not UTF-8")?.to_owned(),
        entry,
    })
}

fn open_read(
    verified: &mut Verification,
    host: &Host,
    path: &Path,
    size: u64,
    preview: bool,
) -> anyhow::Result<std::fs::File> {
    let (folder, name) = split(path)?;
    let parent = if preview {
        ensure!(
            Kind::of(name).preview() && path.is_absolute(),
            "not previewable"
        );
        validate_name(name)?;
        Dir::open_ambient_dir(folder, cap_std::ambient_authority())?
    } else {
        verified.checked(host, folder, name)?
    };
    ensure!(
        parent.symlink_metadata(name)?.is_file(),
        "expected a regular file"
    );
    let file = parent
        .open_with(
            name,
            OpenOptions::new().read(true).follow(FollowSymlinks::No),
        )?
        .into_std();
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.len() == size, "source changed size");
    Ok(file)
}

impl FileStream {
    pub(crate) fn run(&mut self, host: &Host, action: FileCommand) -> anyhow::Result<Reply> {
        use FileCommand as F;
        // Exclude checkout changes and CLI sync while applying a mutation,
        // never while waiting for another chunk from the peer.
        let _guard = if matches!(
            &action,
            F::Create { .. }
                | F::Rename { .. }
                | F::Delete { .. }
                | F::Write { .. }
                | F::Append(_)
                | F::Finish
        ) {
            Some(
                host.work
                    .transfers
                    .try_read()
                    .map_err(|_| anyhow::anyhow!("registration or sync in progress"))?,
            )
        } else {
            None
        };
        match action {
            F::Preview { directory, path } => return host.preview(&directory, &path),
            F::Follow { surface, path } => return host.follow_document(surface, &path),
            F::PreviewEditor(id) => {
                let editor = host.surface(id)?;
                let buffer = editor
                    .program
                    .buffers()
                    .into_iter()
                    .find(|b| b.active)
                    .context("no active named buffer")?;
                return host.preview(&editor.program.info().directory, &buffer.path);
            }
            F::Document { surface, known } => return host.document(surface, known.as_deref()),
            F::Asset { surface, path } => return host.asset(surface, &path),
            F::Search(query) => {
                if let Some(query) = query {
                    let checkout = host.work.checkout(&query.project)?;
                    self.search = Some(Box::new(super::source::Search::new(
                        Path::new(&checkout.path),
                        &query,
                    )?));
                }
                let page = self.search.as_mut().context("no active search")?.page()?;
                if !page.more {
                    self.search = None;
                }
                return Ok(Reply::Matches(page));
            }
            F::Navigate(id, action) => {
                host.surface(id)?
                    .program
                    .files()
                    .context("not a Files tab")?
                    .navigate(host, &action)?;
            }
            F::Resolve { directory, path } => return resolve(&directory, &path),
            F::Browse { path, terminal } => {
                let kind = if terminal {
                    SurfaceKind::Terminal {
                        program: None,
                        arguments: Vec::new(),
                    }
                } else {
                    SurfaceKind::Files
                };
                return Ok(Reply::Opened(
                    host.open(&kind, crate::files::directory(Path::new(&path))?)?,
                ));
            }
            F::Edit { path, line, column } => {
                let path = dunce::canonicalize(path)?;
                ensure!(path.is_file(), "not a file");
                let (directory, _) = split(&path)?;
                let existing = host
                    .lock_surfaces()
                    .iter()
                    .filter_map(|(id, surface)| {
                        surface
                            .program
                            .buffers()
                            .iter()
                            .find(|b| Path::new(&b.path) == path)
                            .map(|b| (b.lines.is_some(), *id))
                    })
                    .max()
                    .map(|(_, id)| id);
                let id = match existing {
                    Some(id) => id,
                    None => host.open(&SurfaceKind::Neovim, directory.to_owned())?,
                };
                host.surface(id)?.program.edit(
                    path.to_str().context("not UTF-8")?,
                    line,
                    column,
                )?;
                return Ok(Reply::Opened(id));
            }
            F::List(path) => {
                let path = Path::new(&path);
                let (directory, name) = split(path)?;
                ensure!(
                    self.verified
                        .checked(host, directory, name)?
                        .symlink_metadata(name)?
                        .is_dir(),
                    "not a directory"
                );
                return Ok(Reply::Entries(files::entries(path)?));
            }
            F::Create {
                directory,
                name,
                folder,
            } => {
                let parent = self.verified.checked(host, &directory, &name)?;
                if folder {
                    parent.create_dir(name)?;
                } else {
                    parent.open_with(name, OpenOptions::new().create_new(true).write(true))?;
                }
            }
            F::Rename {
                directory,
                name,
                new_name,
            } => {
                validate_name(&new_name)?;
                let parent = self.verified.checked(host, &directory, &name)?;
                ensure!(
                    !parent.symlink_metadata(&name)?.is_symlink(),
                    "cannot rename a link"
                );
                platform::rename_new(&parent, &name, &new_name)?;
            }
            F::Delete { directory, name } => {
                let parent = self.verified.checked(host, &directory, &name)?;
                let meta = parent.symlink_metadata(&name)?;
                if meta.is_dir() {
                    parent.remove_dir(name)?;
                } else {
                    ensure!(meta.is_file(), "cannot delete a link");
                    parent.remove_file(name)?;
                }
            }
            F::Read {
                path,
                size,
                preview,
            } => {
                self.active = Active::Reading(
                    open_read(&mut self.verified, host, Path::new(&path), size, preview)?,
                    size,
                );
            }
            F::Next => {
                let Active::Reading(file, remaining) = &mut self.active else {
                    bail!("no download")
                };
                let mut bytes =
                    vec![0; usize::try_from(*remaining).unwrap_or(usize::MAX).min(CHUNK)];
                file.read_exact(&mut bytes)?;
                *remaining -= bytes.len() as u64;
                if *remaining == 0 {
                    ensure!(file.read(&mut [0])? == 0, "source grew while reading");
                    self.active = Active::Idle;
                }
                return Ok(Reply::Chunk(bytes));
            }
            F::Write {
                directory,
                name,
                size,
            } => {
                let (checkout, relative) = self.verified.project_path(host, &directory, &name)?;
                let parent = parent(&checkout, &relative)?;
                ensure!(
                    matches!(parent.symlink_metadata(&name),Err(error) if error.kind()==std::io::ErrorKind::NotFound),
                    "destination already exists or is inaccessible: {name}"
                );
                let temporary = format!(".deck-part-{}", uuid::Uuid::new_v4());
                let file = parent
                    .open_with(&temporary, OpenOptions::new().create_new(true).write(true))?;
                self.active = Active::Writing(Box::new(Upload {
                    checkout,
                    relative,
                    parent,
                    temporary,
                    name,
                    file,
                    remaining: size,
                }));
            }
            F::Append(bytes) => {
                let Active::Writing(mut upload) = std::mem::take(&mut self.active) else {
                    bail!("no upload")
                };
                ensure!(
                    !bytes.is_empty()
                        && bytes.len() <= CHUNK
                        && bytes.len() as u64 <= upload.remaining,
                    "invalid upload chunk"
                );
                upload.check_destination(host)?;
                upload.file.write_all(&bytes)?;
                upload.remaining -= bytes.len() as u64;
                self.active = Active::Writing(upload);
            }
            F::Finish => {
                let Active::Writing(upload) = std::mem::take(&mut self.active) else {
                    bail!("no upload")
                };
                ensure!(upload.remaining == 0, "incomplete copy");
                upload.file.sync_all()?;
                self.verified.verify(&upload.checkout)?;
                upload.check_destination(host)?;
                platform::rename_new(&upload.parent, &upload.temporary, &upload.name)?;
            }
        }
        Ok(Reply::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_origin_invalidates_verification_between_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let origin = "https://example.com/owner/repo.git";
        projects::git(path, &["init", "--quiet"]).unwrap();
        projects::git(path, &["remote", "add", "origin", origin]).unwrap();
        let project = Checkout {
            path: projects::folder(path).unwrap(),
            project: deck_protocol::control::Project {
                id: "test".into(),
                name: "repo".into(),
                worktree: "main".into(),
                remote: Some(origin.into()),
            },
        };
        let mut verification = Verification::default();
        verification.verify(&project).unwrap();
        assert!(verification.0.is_some());
        for _ in 0..20 {
            verification.verify(&project).unwrap();
        }
        projects::git(
            path,
            &[
                "remote",
                "set-url",
                "origin",
                "https://example.com/other/repo.git",
            ],
        )
        .unwrap();
        assert!(verification.verify(&project).is_err());
    }

    #[test]
    fn text_sample_may_end_in_a_multibyte_character() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().to_str().unwrap();
        for (tail, expected) in [
            ("界".as_bytes(), Kind::Text),
            (&[0xff][..], Kind::Other),
            (&[0xef][..], Kind::Other),
        ] {
            let mut bytes = vec![b'x'; 4095];
            bytes.extend_from_slice(tail);
            std::fs::write(root.path().join("note"), bytes).unwrap();
            let Reply::Resolved { entry, .. } = resolve(directory, "note").unwrap() else {
                panic!("missing file");
            };
            assert_eq!(entry.kind, expected);
        }
    }
}

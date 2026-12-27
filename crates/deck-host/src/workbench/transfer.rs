//! The receiver computes its own preconditions at planning AND application.
//! Names are relative to a registered directory handle. No unlink of a
//! directory, recursive delete, following links, or writing through a hard link.
use super::{
    Host, jobs,
    projects::{git, git_command, text},
    read, save,
};
use anyhow::{Context as _, bail, ensure};
use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, OpenOptions};
use deck_protocol::{
    MAX_FILE_BYTES,
    control::{self, Change, Checkout, Command, Manifest, Reply},
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::path::Path;

/// Bounds the memory one batch takes. A single larger file goes alone.
const BATCH: usize = 32 * 1024 * 1024;
const MAX_FILES: usize = 4096;
type Recorded = BTreeMap<String, Option<String>>;

pub(super) fn validate(path: &str) -> anyhow::Result<()> {
    validate_path(path, false)
}

fn validate_path(path: &str, local_copy: bool) -> anyhow::Result<()> {
    ensure!(
        path.len() <= 2048
            && path.split('/').count() <= 80
            && !path.contains(['\\', ':'])
            && !path.chars().any(char::is_control),
        "invalid relative path {path:?}"
    );
    for name in path.split('/') {
        let name = name.to_ascii_lowercase();
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches(' ');
        let device = stem
            .strip_prefix("com")
            .or_else(|| stem.strip_prefix("lpt"));
        ensure!(
            !name.is_empty()
                && !crate::files::staging(Path::new(&name))
                && !name.ends_with(['.', ' '])
                && !matches!(
                    name.as_str(),
                    ".git"
                        | ".ssh"
                        | ".aws"
                        | ".gnupg"
                        | ".codex"
                        | ".claude.json"
                        | ".npmrc"
                        | ".netrc"
                        | "identity.key"
                        | "credentials"
                        | "credentials.json"
                        | "id_rsa"
                        | "id_ed25519"
                )
                && (local_copy
                    || (!name.starts_with(".env")
                        && !matches!(name.rsplit_once('.'), Some((_, "pem" | "key")))))
                && !name.starts_with("git~")
                && !matches!(stem, "con" | "prn" | "nul" | "aux")
                && !device.is_some_and(|suffix| matches!(suffix.as_bytes(), [b'0'..=b'9'])
                    || matches!(suffix, "\u{b9}" | "\u{b2}" | "\u{b3}")),
            "refusing protected or invalid path {path:?}"
        );
    }
    Ok(())
}

pub(super) fn temporary_folder() -> anyhow::Result<std::path::PathBuf> {
    #[cfg(unix)]
    let temp = Path::new("/tmp");
    #[cfg(windows)]
    let temp = std::env::temp_dir();
    Ok(dunce::canonicalize(temp)?)
}

pub(super) fn root(item: &Checkout) -> anyhow::Result<Dir> {
    if item.project.id == control::DOWNLOADS {
        return Ok(
            Dir::open_ambient_dir(&item.path, cap_std::ambient_authority())?
                .open_dir_nofollow("Downloads")?,
        );
    }
    Ok(Dir::open_ambient_dir(
        &item.path,
        cap_std::ambient_authority(),
    )?)
}

pub(super) fn parent(root: &Dir, path: &str, create: bool) -> anyhow::Result<Option<Dir>> {
    validate(path)?;
    open_parent(root, path, create)
}

/// Only for the machine-local worktree allowlist. Transfers must always
/// use `parent()`, which also rejects environment files and private keys.
pub(super) fn provision_parent(
    root: &Dir,
    path: &str,
    create: bool,
) -> anyhow::Result<Option<Dir>> {
    validate_path(path, true)?;
    open_parent(root, path, create)
}

fn open_parent(root: &Dir, path: &str, create: bool) -> anyhow::Result<Option<Dir>> {
    let mut directory = root.try_clone()?;
    if let Some((parents, _)) = path.rsplit_once('/') {
        for part in parents.split('/') {
            directory = match directory.open_dir_nofollow(part) {
                Ok(child) => child,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    directory.create_dir(part)?;
                    directory.open_dir_nofollow(part)?
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("opening directory {part} without following links")
                    });
                }
            };
        }
    }
    Ok(Some(directory))
}
pub(super) fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}
pub(super) fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(super) fn contents(root: &Dir, path: &str) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
    bounded_contents(root, path, MAX_FILE_BYTES)
}

pub(super) fn bounded_contents(
    root: &Dir,
    path: &str,
    limit: usize,
) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
    let Some(directory) = parent(root, path, false)? else {
        return Ok(None);
    };
    read_leaf(&directory, path, limit)
}

pub(super) fn read_leaf(
    directory: &Dir,
    path: &str,
    limit: usize,
) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
    let name = leaf(path);
    match directory.symlink_metadata(name) {
        Ok(metadata) => ensure!(metadata.is_file(), "expected a regular file at {path}"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let file = directory.open_with(
        name,
        OpenOptions::new().read(true).follow(FollowSymlinks::No),
    )?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= limit as u64,
        "expected a regular file up to {limit} bytes: {path}"
    );
    #[cfg(unix)]
    let executable = {
        use cap_std::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "file exceeds {limit} bytes");
    Ok(Some((bytes, executable)))
}

pub(super) fn names(bytes: &[u8]) -> anyhow::Result<BTreeSet<String>> {
    Ok(std::str::from_utf8(bytes)?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
}
pub(super) fn revision(path: &Path) -> anyhow::Result<String> {
    ensure!(
        Path::new(&text(path, &["rev-parse", "--show-toplevel"])?).canonicalize()? == path,
        "sync requires a repository root"
    );
    text(path, &["rev-parse", "--verify", "HEAD"])
}

pub(super) fn collect_files(
    directory: &Dir,
    prefix: &str,
    limit: usize,
) -> anyhow::Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    let mut remaining = deck_protocol::files::COPY_PATH_BYTES;
    collect(directory, prefix, &mut files, limit, &mut remaining)?;
    Ok(files)
}

fn collect(
    directory: &Dir,
    prefix: &str,
    files: &mut BTreeSet<String>,
    limit: usize,
    remaining: &mut usize,
) -> anyhow::Result<()> {
    for entry in directory.entries()? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF8 path"))?;
        if name.eq_ignore_ascii_case(".git") || crate::files::staging(Path::new(&name)) {
            continue;
        }
        let path = format!("{prefix}/{name}");
        validate(&path)?;
        *remaining = remaining
            .checked_sub(path.len())
            .context("copy manifest too large")?;
        if entry.file_type()?.is_dir() {
            collect(
                &directory.open_dir_nofollow(name)?,
                &path,
                files,
                limit,
                remaining,
            )?;
        } else {
            files.insert(path);
            ensure!(files.len() <= limit, "too many files");
        }
    }
    Ok(())
}
pub(super) fn validate_scope(scope: &[String]) -> anyhow::Result<()> {
    ensure!(
        scope.len() <= 256 && scope.iter().map(String::len).sum::<usize>() <= 16 * 1024,
        "scope too large"
    );
    for path in scope {
        validate(path)?;
    }
    Ok(())
}

pub(super) fn selected(scope: &[String], path: &str) -> bool {
    scope.is_empty()
        || scope.iter().any(|prefix| {
            path == prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        })
}

// Limit Git's output before the capture size limit and UTF-8 decoding.
// Scope entries are names, including any wildcard characters.
fn scoped_git(repo: &Path, args: &[&str], scope: &[String]) -> anyhow::Result<Vec<u8>> {
    let mut command = vec!["--literal-pathspecs"];
    command.extend_from_slice(args);
    command.push("--");
    if !scope.is_empty() && args.first() == Some(&"ls-files") {
        // Force ls-files to start at the root. Given a common prefix,
        // it can reuse the caller's spelling on a case-insensitive disk
        // and report tracked files as untracked under a different case.
        command.push(".git");
    }
    command.extend(scope.iter().map(String::as_str));
    git(repo, &command)
}

pub(super) fn changed_paths(repo: &Path, scope: &[String]) -> anyhow::Result<BTreeSet<String>> {
    validate_scope(scope)?;
    let mut files = names(&scoped_git(
        repo,
        &[
            "diff",
            "--no-ext-diff",
            "--no-renames",
            "--name-only",
            "-z",
            "HEAD",
        ],
        scope,
    )?)?;
    files.extend(
        names(&scoped_git(
            repo,
            &["ls-files", "-z", "--others", "--exclude-standard"],
            scope,
        )?)?
        .into_iter()
        .filter(|path| !crate::files::staging(Path::new(path))),
    );
    files.retain(|path| selected(scope, path));
    Ok(files)
}

#[cfg(test)]
fn export(item: Checkout, path: Option<&str>) -> anyhow::Result<Manifest> {
    export_scoped(item, path, vec![])
}

fn export_scoped(
    item: Checkout,
    path: Option<&str>,
    scope: Vec<String>,
) -> anyhow::Result<Manifest> {
    ensure!(
        path.is_none() || scope.is_empty(),
        "copy cannot specify a sync scope"
    );
    let directory = root(&item)?;
    let repo = Path::new(&item.path);
    let mut files = BTreeSet::new();
    let revision = if let Some(path) = path {
        let dir = parent(&directory, path, false)?.context("missing folder")?;
        if dir.symlink_metadata(leaf(path))?.is_dir() {
            files = collect_files(&dir.open_dir_nofollow(leaf(path))?, path, MAX_FILES)?;
        } else {
            files.insert(path.to_owned());
        }
        None
    } else {
        let head = revision(repo)?;
        files = changed_paths(repo, &scope)?;
        Some(head)
    };
    ensure!(files.len() <= MAX_FILES, "too many files");
    let mut changes = Vec::new();
    for path in files {
        let (digest, executable) = match contents(&directory, &path)? {
            Some((bytes, executable)) => (Some(digest(&bytes)), executable),
            None if revision.is_some() => (None, false),
            None => bail!("source disappeared: {path}"),
        };
        changes.push(Change {
            path,
            digest,
            executable,
            restore: false,
        });
    }
    Ok(Manifest {
        project: item.project,
        scope,
        revision,
        precondition: None,
        changes,
    })
}

/// The contents of as many of the first `changes` as one batch holds, always
/// at least one.
fn read_batch(
    item: &Checkout,
    changes: &[Change],
    scope: &[String],
) -> anyhow::Result<Vec<Vec<u8>>> {
    let directory = root(item)?;
    let mut total = 0;
    let mut batch = Vec::new();
    ensure!(changes.len() <= MAX_FILES, "too many files");
    let tracked = if changes.iter().any(|c| c.restore) {
        tracked_files(Path::new(&item.path), scope)?
    } else {
        BTreeMap::new()
    };
    for change in changes {
        ensure!(
            !change.restore || tracked.contains_key(&change.path),
            "restore must reference a tracked file"
        );
        let Some(hash) = &change.digest else {
            ensure!(
                contents(&directory, &change.path)?.is_none(),
                "source reappeared: {}",
                change.path
            );
            batch.push(Vec::new());
            continue;
        };
        let (bytes, _) = contents(&directory, &change.path)?.context("file disappeared")?;
        ensure!(digest(&bytes) == *hash, "source changed: {}", change.path);
        total += bytes.len();
        if total > BATCH && !batch.is_empty() {
            break;
        }
        batch.push(bytes);
    }
    Ok(batch)
}

#[derive(Debug)]
struct Plan {
    changes: Vec<Change>,
    before: Recorded,
}

// Compare bytes directly to the Git blob. A status check alone can miss
// edits hidden by index flags, clean filters or timestamp granularity.
struct Blob {
    id: String,
    executable: bool,
}
fn tracked_files(repo: &Path, scope: &[String]) -> anyhow::Result<BTreeMap<String, Blob>> {
    let tree = scoped_git(repo, &["ls-tree", "-r", "-z", "HEAD"], scope)?;
    let mut files = BTreeMap::new();
    for line in std::str::from_utf8(&tree)?.split_terminator('\0') {
        let (metadata, name) = line.split_once('\t').context("invalid Git tree")?;
        let mut parts = metadata.split_whitespace();
        let mode = parts.next().context("missing mode")?;
        if !matches!(mode, "100644" | "100755") {
            continue;
        }
        let id = parts.nth(1).context("missing blob id")?;
        files.insert(
            name.to_owned(),
            Blob {
                id: id.to_owned(),
                executable: mode == "100755",
            },
        );
    }
    Ok(files)
}
fn blob_bytes(repo: &Path, id: &str) -> anyhow::Result<Vec<u8>> {
    jobs::capture_up_to(
        git_command(repo).args(["cat-file", "blob", id]),
        60,
        &std::sync::atomic::AtomicBool::new(false),
        std::process::Stdio::null(),
        MAX_FILE_BYTES,
    )
}
fn unchanged(repo: &Path, tracked: Option<&Blob>, bytes: Option<&[u8]>) -> anyhow::Result<bool> {
    match (tracked, bytes) {
        (Some(blob), Some(bytes)) if blob.id.len() == 40 => {
            let mut sha = sha1_smol::Sha1::new();
            sha.update(format!("blob {}\0", bytes.len()).as_bytes());
            sha.update(bytes);
            Ok(sha.digest().to_string() == blob.id)
        }
        (Some(blob), Some(bytes)) => Ok(blob_bytes(repo, &blob.id)? == bytes),
        (None, None) => Ok(true),
        _ => Ok(false),
    }
}
fn plan(
    item: &Checkout,
    root: &Dir,
    manifest: &Manifest,
    previous: &Recorded,
) -> anyhow::Result<Plan> {
    ensure!(
        item.project.id == manifest.project.id
            && item.project.worktree == manifest.project.worktree,
        "different project or worktree"
    );
    ensure!(manifest.changes.len() <= MAX_FILES, "too many files");
    validate_scope(&manifest.scope)?;
    let repo = Path::new(&item.path);
    let mut tracked = BTreeMap::new();
    let mut staged = BTreeSet::new();
    if let Some(head) = &manifest.revision {
        ensure!(
            *head == revision(repo)?,
            "different base commits, bring both checkouts to the same revision first"
        );
        tracked = tracked_files(repo, &manifest.scope)?;
        staged = names(&scoped_git(
            repo,
            &[
                "diff",
                "--cached",
                "--no-renames",
                "--name-only",
                "-z",
                "HEAD",
            ],
            &manifest.scope,
        )?)?;
    }
    let mut seen = BTreeSet::new();
    let mut changes = Vec::new();
    let mut before = Recorded::new();
    let mut requested = manifest.changes.clone();
    if manifest.precondition.is_none() && manifest.revision.is_some() {
        let named: BTreeSet<_> = manifest.changes.iter().map(|change| &change.path).collect();
        for path in previous
            .keys()
            .filter(|p| selected(&manifest.scope, p) && !named.contains(*p))
        {
            // A reverted tracked file is absent from the new diff. The
            // source must still supply and verify the baseline bytes.
            let Some(blob) = tracked.get(path) else {
                continue;
            };
            validate(path)?;
            let baseline = blob_bytes(repo, &blob.id)?;
            requested.push(Change {
                path: path.clone(),
                digest: Some(digest(&baseline)),
                executable: blob.executable,
                restore: true,
            });
        }
    }
    ensure!(requested.len() <= MAX_FILES, "too many files");
    for change in &requested {
        let path = &change.path;
        ensure!(
            selected(&manifest.scope, path),
            "outside sync scope: {path}"
        );
        validate(path)?;
        ensure!(
            seen.insert(path.to_lowercase()),
            "duplicate or case-conflicting path {path}"
        );
        ensure!(
            change.digest.is_some() || tracked.contains_key(path),
            "deletion requires a tracked baseline: {path}"
        );
        let existing = contents(root, path)?;
        let current = existing.as_ref().map(|(bytes, _)| digest(bytes));
        if current == change.digest {
            continue;
        }
        ensure!(
            !staged.contains(path),
            "destination has staged changes to {path}"
        );
        if manifest.revision.is_none() {
            ensure!(current.is_none(), "copy won't overwrite {path}");
        } else if previous.get(path) != Some(&current) {
            ensure!(
                unchanged(
                    repo,
                    tracked.get(path),
                    existing.as_ref().map(|(bytes, _)| bytes.as_slice())
                )?,
                "conflict: destination independently changed {path}"
            );
        }
        before.insert(path.clone(), current);
        changes.push(change.clone());
    }
    ensure!(
        changes
            .iter()
            .filter(|change| change.digest.is_none())
            .count()
            <= 32,
        "refusing more than 32 deletions in one sync"
    );
    Ok(Plan { changes, before })
}

fn replace(
    root: &Dir,
    change: &Change,
    bytes: &[u8],
    before: Option<&String>,
) -> anyhow::Result<()> {
    write_file(root, change, bytes, before, false)
}

pub(super) fn write_file(
    root: &Dir,
    change: &Change,
    bytes: &[u8],
    before: Option<&String>,
    patch_mode: bool,
) -> anyhow::Result<()> {
    // Windows stores no executable bit in a working tree.
    #[cfg(windows)]
    let _ = patch_mode;
    let path = &change.path;
    let dir = parent(root, path, true)?.context("missing destination")?;
    let name = leaf(path);
    let current = || -> anyhow::Result<Option<String>> {
        Ok(contents(&dir, name)?.map(|(bytes, _)| digest(&bytes)))
    };
    if change.digest.is_none() {
        ensure!(
            before.is_some() && current()?.as_ref() == before,
            "destination changed: {path}"
        );
        dir.remove_file(name)?;
        return Ok(());
    }
    let temporary = crate::files::staging_name();
    let mut file = dir.open_with(&temporary, OpenOptions::new().write(true).create_new(true))?;
    let result = (|| -> anyhow::Result<()> {
        file.write_all(bytes)?;
        #[cfg(unix)]
        {
            use cap_std::fs::{Permissions, PermissionsExt as _};
            let mode = if before.is_some() {
                let current = dir.symlink_metadata(name)?.permissions().mode() & 0o777;
                if !patch_mode || change.executable == (current & 0o111 != 0) {
                    current
                } else if change.executable {
                    current | ((current & 0o444) >> 2) | 0o100
                } else {
                    current & !0o111
                }
            } else if change.executable {
                0o755
            } else {
                0o644
            };
            file.set_permissions(Permissions::from_mode(mode))?;
        }
        file.sync_all()?;
        drop(file);
        ensure!(current()?.as_ref() == before, "destination changed: {path}");
        if before.is_none() {
            dir.hard_link(&temporary, &dir, name)?;
            dir.remove_file(&temporary)?;
        } else {
            dir.rename(&temporary, &dir, name)?;
        }
        Ok(())
    })();
    if result.is_err()
        && let Err(error) = dir.remove_file(&temporary)
    {
        tracing::warn!(%error,"removing incomplete transfer");
    }
    result
}

impl Host {
    pub(super) fn files(&self, source: &str, command: Command) -> anyhow::Result<Reply> {
        let _guard = self
            .work
            .transfers
            .try_write()
            .map_err(|_| anyhow::anyhow!("another file transfer is in progress"))?;
        let checkout = |id: &str, copy: bool| {
            let Some(project) = control::copy_folder(id) else {
                return self.work.checkout(id);
            };
            ensure!(copy, "Sync requires a registered project");
            let path = if id == control::DOWNLOADS {
                dunce::canonicalize(crate::home_folder()?)?
            } else {
                temporary_folder()?
            };
            Ok(Checkout {
                project,
                path: path.to_str().context("Invalid transfer folder")?.to_owned(),
            })
        };
        let (manifest, batch) = match command {
            Command::Export {
                project,
                path,
                scope,
            } => {
                return Ok(Reply::Manifest(export_scoped(
                    checkout(&project, path.is_some())?,
                    path.as_deref(),
                    scope,
                )?));
            }
            Command::Read {
                project,
                changes,
                scope,
                revision: head,
            } => {
                validate_scope(&scope)?;
                ensure!(
                    changes.len() <= MAX_FILES
                        && changes.iter().all(|change| selected(&scope, &change.path)),
                    "invalid or out-of-scope reads"
                );
                let item = checkout(
                    &project,
                    head.is_none() && changes.iter().all(|c| !c.restore && c.digest.is_some()),
                )?;
                if let Some(expected) = head {
                    ensure!(
                        revision(Path::new(&item.path))? == expected,
                        "source HEAD changed"
                    );
                }
                return Ok(Reply::Contents(read_batch(&item, &changes, &scope)?));
            }
            Command::Plan(manifest) => (manifest, None),
            Command::Apply { manifest, contents } => (manifest, Some(contents)),
            _ => bail!("expected a file operation"),
        };
        let item = checkout(&manifest.project.id, manifest.revision.is_none())?;
        let directory = root(&item)?;
        let key = digest(
            format!(
                "{source}:{}:{}:{:?}",
                item.project.id, item.path, manifest.revision
            )
            .as_bytes(),
        );
        let path = self.folder.join(format!("sync-{key}.json"));
        let mut recorded: Recorded = read(&path)?;
        let plan = plan(&item, &directory, &manifest, &recorded)?;
        let stamp = digest(&serde_json::to_vec(&(
            &item,
            &manifest.scope,
            &plan.before,
        ))?);
        let Some(batch) = batch else {
            return Ok(Reply::Manifest(Manifest {
                changes: plan.changes,
                precondition: Some(stamp),
                ..manifest
            }));
        };
        ensure!(
            manifest.precondition == Some(stamp)
                && manifest.changes == plan.changes
                && batch.len() == plan.changes.len(),
            "destination changed, re-run the plan"
        );
        ensure!(
            batch.len() == 1 || batch.iter().map(Vec::len).sum::<usize>() <= BATCH,
            "batch exceeds 32 MiB"
        );
        for (change, bytes) in plan.changes.iter().zip(&batch) {
            ensure!(
                change
                    .digest
                    .as_ref()
                    .map_or_else(|| bytes.is_empty(), |hash| digest(bytes) == *hash),
                "invalid contents for {}",
                change.path
            );
        }
        for (change, bytes) in plan.changes.iter().zip(&batch) {
            replace(
                &directory,
                change,
                bytes,
                plan.before.get(&change.path).and_then(Option::as_ref),
            )
            .with_context(|| {
                format!(
                    "applying {}, earlier files may have changed, rerun with --dry-run",
                    change.path
                )
            })?;
            if manifest.revision.is_some() {
                if change.restore {
                    recorded.remove(&change.path);
                } else {
                    recorded.insert(change.path.clone(), change.digest.clone());
                }
                save(&path, &recorded)?;
            }
        }
        Ok(Reply::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::control::Project;
    use std::fs;

    fn checkout(directory: &Path) -> Checkout {
        Checkout {
            project: Project {
                id: uuid::Uuid::new_v4().to_string(),
                worktree: uuid::Uuid::new_v4().to_string(),
                remote: None,
                name: "example".to_owned(),
            },
            path: directory.canonicalize().unwrap().display().to_string(),
        }
    }
    #[test]
    fn rejects_traversal_reserved_names_private_files_and_untracked_deletions() {
        for path in [
            "",
            "/root",
            "a//b",
            ".",
            "a/..",
            "../f",
            "a/./f",
            "a\\b",
            "C:drive",
            "file:stream",
            "here/.Git/config",
            ".env.local",
            "dev/.ssh/config",
            "NUL.txt",
            "NUL .txt",
            "x/COM1",
            "LPT\u{b2}.txt",
            "walk. ",
            "git~1/index",
            "key.pem",
        ] {
            assert!(validate(path).is_err(), "{path}");
        }
        for path in ["comp/src.rs", "common", "lptx.md"] {
            validate(path).unwrap();
        }
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("keep"), "only copy").unwrap();
        let item = checkout(temp.path());
        let dir = root(&item).unwrap();
        let mut manifest = export(item.clone(), Some("keep")).unwrap();
        manifest.changes[0].digest = None;
        assert!(plan(&item, &dir, &manifest, &Recorded::new()).is_err());
        assert_eq!(fs::read(temp.path().join("keep")).unwrap(), b"only copy");
    }
    #[test]
    fn copy_includes_nested_build_outputs_but_protects_private_files() {
        let temp = tempfile::tempdir().unwrap();
        let item = checkout(temp.path());
        let folder = temp.path().join("reports/build/dist");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("result.txt"), "result").unwrap();
        let manifest = export(item.clone(), Some("reports")).unwrap();
        assert_eq!(manifest.changes.len(), 1);
        assert_eq!(manifest.changes[0].path, "reports/build/dist/result.txt");
        fs::write(folder.join(".env"), "keep").unwrap();
        assert!(export(item, Some("reports")).is_err());
    }

    #[test]
    fn streamed_copy_rejects_a_replacement_checkout_at_the_same_path() {
        use super::super::FileStream;
        use deck_protocol::files::FileCommand as F;

        let state = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let path = project.path().join("checkout");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("file"), "original").unwrap();
        let item = checkout(&path);
        let (host, _events) = crate::tests::test_host(state.path(), crate::starter::ProgramStarter);
        super::super::lock(&host.work.registry)
            .projects
            .push(item.clone());
        let mut stream = FileStream::default();
        stream
            .run(
                &host,
                F::CopyStart {
                    project: item.project,
                    source: Some("file".into()),
                },
            )
            .unwrap();
        fs::rename(&path, project.path().join("previous")).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("file"), "replacement").unwrap();
        assert!(
            stream
                .run(&host, F::CopyPage)
                .unwrap_err()
                .to_string()
                .contains("copy root changed")
        );
    }

    #[test]
    fn vocabulary_reads_only_bounded_utf8_from_the_registered_checkout() {
        let folder = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let item = checkout(project.path());
        let (host, _events) =
            crate::tests::test_host(folder.path(), crate::starter::ProgramStarter);
        let command = Command::Vocabulary {
            project: item.project.id.clone(),
        };
        let read = || host.command(Some("paired"), command.clone());
        assert!(read().is_err());
        super::super::lock(&host.work.registry).projects.push(item);
        assert!(matches!(read(), Ok(Reply::Text(text)) if text.is_empty()));
        let directory = project.path().join(".deck");
        fs::write(&directory, "version = 1").unwrap();
        assert!(matches!(read(), Ok(Reply::Text(text)) if text.is_empty()));
        fs::remove_file(&directory).unwrap();
        fs::create_dir(&directory).unwrap();
        let path = directory.join("dictionary.txt");
        fs::write(&path, "Deck <- dek").unwrap();
        assert!(matches!(read(), Ok(Reply::Text(text)) if text == "Deck <- dek"));
        let guard = host.work.transfers.write().unwrap();
        assert!(read().is_err());
        drop(guard);
        fs::write(&path, [0xff]).unwrap();
        assert!(read().is_err());
        fs::write(&path, vec![b'x'; 16385]).unwrap();
        assert!(read().is_err());
    }

    #[test]
    fn receiver_rejects_an_oversized_batch_before_writing_any_file() {
        let folder = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let item = checkout(project.path());
        let (host, _events) =
            crate::tests::test_host(folder.path(), crate::starter::ProgramStarter);
        super::super::lock(&host.work.registry)
            .projects
            .push(item.clone());
        let contents = vec![vec![1], vec![0; BATCH]];
        let manifest = Manifest {
            project: item.project,
            scope: vec![],
            revision: None,
            precondition: None,
            changes: contents
                .iter()
                .enumerate()
                .map(|(index, bytes)| Change {
                    path: index.to_string(),
                    digest: Some(digest(bytes)),
                    executable: false,
                    restore: false,
                })
                .collect(),
        };
        let Reply::Manifest(manifest) = host.command(None, Command::Plan(manifest)).unwrap() else {
            panic!("expected plan");
        };
        let error = host
            .command(None, Command::Apply { manifest, contents })
            .unwrap_err();
        assert!(error.to_string().contains("batch exceeds"));
        assert!(project.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn copy_preserves_existing_files_and_rechecks_both_sides_after_planning() {
        let temp = tempfile::tempdir().unwrap();
        let item = checkout(temp.path());
        let dir = root(&item).unwrap();
        fs::write(temp.path().join("evidence"), "first").unwrap();
        let mut manifest = export(item.clone(), Some("evidence")).unwrap();
        let batch = read_batch(&item, &manifest.changes, &manifest.scope).unwrap();
        fs::write(temp.path().join("evidence"), "changed").unwrap();
        assert!(read_batch(&item, &manifest.changes, &manifest.scope).is_err());
        assert!(plan(&item, &dir, &manifest, &Recorded::new()).is_err());
        "logs/first".clone_into(&mut manifest.changes[0].path);
        let pending = plan(&item, &dir, &manifest, &Recorded::new()).unwrap();
        assert_eq!(pending.changes.len(), 1);
        assert!(!temp.path().join("logs").exists());
        fs::create_dir(temp.path().join("logs")).unwrap();
        fs::write(temp.path().join("logs/first"), "race").unwrap();
        assert!(replace(&dir, &pending.changes[0], &batch[0], None).is_err());
        assert_eq!(fs::read(temp.path().join("logs/first")).unwrap(), b"race");
    }

    #[test]
    fn git_sync_checks_baseline_and_retries_interrupted_changes_without_overwriting_edits() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let dest = temp.path().join("dest");
        fs::create_dir(&source).unwrap();
        git(&source, &["init", "-q"]).unwrap();
        git(&source, &["config", "core.autocrlf", "false"]).unwrap();
        fs::write(source.join("first"), "base").unwrap();
        fs::write(source.join("second"), "base").unwrap();
        fs::create_dir(source.join("build")).unwrap();
        fs::write(source.join("build/config"), "base").unwrap();
        git(&source, &["add", "-f", "build/config"]).unwrap();
        git(&source, &["add", "."]).unwrap();
        git(
            &source,
            &[
                "-c",
                "user.name=Deck",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "baseline",
            ],
        )
        .unwrap();
        git(temp.path(), &["clone", "-q", "source", "dest"]).unwrap();
        fs::write(source.join("build/config"), "changed").unwrap();
        let partial = crate::files::staging_name();
        fs::write(source.join(&partial), "partial").unwrap();
        assert!(export(checkout(&source), Some(&partial)).is_err());
        let edits = export(checkout(&source), None).unwrap();
        assert_eq!(edits.changes.len(), 1);
        assert!(
            edits
                .changes
                .iter()
                .any(|change| change.path == "build/config")
        );
        fs::write(source.join("build/config"), "base").unwrap();
        fs::write(source.join("first"), "update").unwrap();
        fs::remove_file(source.join("second")).unwrap();
        fs::write(source.join("third"), "new").unwrap();
        fs::write(dest.join("unrelated"), "keep").unwrap();
        let a = checkout(&source);
        let b = Checkout {
            project: a.project.clone(),
            ..checkout(&dest)
        };
        let mut manifest = export(a.clone(), None).unwrap();
        let dir = root(&b).unwrap();
        let mut recorded = Recorded::new();
        let pending = plan(&b, &dir, &manifest, &recorded).unwrap();
        assert_eq!(pending.changes.len(), 3);
        let batch = read_batch(&a, &pending.changes, &manifest.scope).unwrap();
        for (index, change) in pending.changes.iter().enumerate() {
            let before = pending.before.get(&change.path).unwrap().as_ref();
            replace(&dir, change, &batch[index], before).unwrap();
            recorded.insert(change.path.clone(), change.digest.clone());
            assert_eq!(
                plan(&b, &dir, &manifest, &recorded).unwrap().changes.len(),
                2 - index
            );
        }
        assert_eq!(fs::read(dest.join("unrelated")).unwrap(), b"keep");
        assert!(!dest.join("second").exists());
        fs::write(source.join("first"), "base").unwrap();
        let reverted = export(a.clone(), None).unwrap();
        let mut scoped = export_scoped(a.clone(), None, vec!["second".into()]).unwrap();
        assert_eq!(scoped.changes.len(), 1);
        assert_eq!(scoped.changes[0].path, "second");
        assert_eq!(plan(&b, &dir, &scoped, &recorded).unwrap().changes, vec![]);
        scoped.changes.push(
            manifest
                .changes
                .iter()
                .find(|c| c.path == "first")
                .unwrap()
                .clone(),
        );
        assert!(plan(&b, &dir, &scoped, &recorded).is_err());
        assert!(!selected(&["src".into()], "src2/file"));
        assert!(selected(&["src".into()], "src/file"));
        assert!(validate_scope(&["../src".into()]).is_err());
        let pending = plan(&b, &dir, &reverted, &recorded).unwrap();
        assert_eq!(pending.changes.len(), 1);
        assert!(pending.changes[0].restore);
        assert_eq!(
            read_batch(&a, &pending.changes, &reverted.scope).unwrap(),
            vec![b"base".to_vec()]
        );
        fs::write(source.join("first"), "another edit").unwrap();
        manifest = export(a, None).unwrap();
        assert_eq!(
            plan(&b, &dir, &manifest, &recorded).unwrap().changes.len(),
            1
        );
        fs::write(dest.join("first"), "independent").unwrap();
        assert!(plan(&b, &dir, &manifest, &recorded).is_err());
        fs::write(dest.join("first"), "update").unwrap();
        git(&dest, &["add", "first"]).unwrap();
        assert!(plan(&b, &dir, &manifest, &recorded).is_err());
        manifest.revision = Some("different".to_owned());
        assert!(
            plan(&b, &dir, &manifest, &recorded)
                .err()
                .unwrap()
                .to_string()
                .contains("base commits")
        );
        // Unrelated names must stay out of Git's output, before decoding.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt as _;
            fs::write(
                source.join(std::ffi::OsStr::from_bytes(b"other-\xff")),
                "keep",
            )
            .unwrap();
        }
        fs::write(source.join("[new]"), "literal").unwrap();
        assert!(
            changed_paths(&source, &["BUILD".into()])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            changed_paths(&source, &["second".into(), "[new]".into()]).unwrap(),
            BTreeSet::from(["[new]".into(), "second".into()])
        );
    }
    #[test]
    fn refuses_to_read_or_write_through_a_link_out_of_the_checkout() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("project");
        fs::create_dir(&folder).unwrap();
        fs::write(temp.path().join("secret"), "keep").unwrap();
        let link = folder.join("escape");
        #[cfg(unix)]
        std::os::unix::fs::symlink(temp.path(), &link).unwrap();
        #[cfg(windows)]
        super::super::jobs::capture(
            std::process::Command::new("cmd")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&link)
                .arg(temp.path()),
            5,
        )
        .unwrap();
        let dir = root(&checkout(&folder)).unwrap();
        assert!(contents(&dir, "escape/secret").is_err());
        assert!(parent(&dir, "escape/child", true).is_err());
        assert!(!temp.path().join("child").exists());
    }
}

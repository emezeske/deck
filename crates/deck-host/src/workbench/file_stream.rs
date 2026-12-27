//! A control connection owns at most one open file and one Git pack. Disconnecting or
//! cancelling drops the staging file. Only Finish makes a copy visible.
mod copy;
use super::{Host, lock, projects, transfer};
use crate::{files, platform};
use anyhow::{Context as _, bail, ensure};
use cap_fs_ext::{DirExt as _, FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, File, OpenOptions};
use deck_protocol::{
    SurfaceKind,
    control::{Checkout, Reply},
    files::{CHUNK, FileCommand, INLINE_IMAGE_EDGE, Kind},
    live::THUMBNAIL_EDGE,
};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(crate) struct FileStream {
    active: Active,
    copy: Option<copy::Scope>,
    pub(super) pack: Option<super::worktree::pack::Staged>,
    search: Option<Box<super::source::Search>>,
    verified: Verification,
    temporary: Option<tempfile::TempDir>,
    conflicts: std::collections::BTreeMap<PathBuf, Stamp>,
}

impl Drop for FileStream {
    fn drop(&mut self) {
        drop(std::mem::take(&mut self.active));
        if let Some(folder) = self.temporary.take()
            && let Err(error) = folder.close()
        {
            tracing::warn!(%error,"removing incomplete temporary drop");
        }
    }
}

#[derive(Default)]
enum Active {
    #[default]
    Idle,
    Reading {
        file: std::fs::File,
        remaining: u64,
        modified: std::time::SystemTime,
    },
    Writing(Box<Upload>),
}

// A confirmation covers the observed file, never a new file saved at
// the same path while the dialog is open or the upload is in progress.
#[derive(PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    modified: std::time::SystemTime,
    size: u64,
}

impl Stamp {
    fn read(parent: &Dir, name: &str) -> anyhow::Result<Option<Self>> {
        let meta = match parent.symlink_metadata(name) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(meta.is_file(), "Cannot replace a folder or link: {name}");
        Ok(Some(Self {
            device: meta.dev(),
            inode: meta.ino(),
            modified: meta.modified()?.into_std(),
            size: meta.len(),
        }))
    }
}

struct Upload {
    replace: Option<Stamp>,
    integrity: Option<([u8; 32], Box<blake3::Hasher>)>,
    root: Root,
    relative: String,
    parent: Dir,
    temporary: String,
    name: String,
    file: File,
    remaining: u64,
}

impl Upload {
    fn new(
        root: Root,
        relative: String,
        parent: Dir,
        name: String,
        size: u64,
        replace: Option<Stamp>,
    ) -> anyhow::Result<Self> {
        ensure!(
            Stamp::read(&parent, &name)? == replace,
            "Destination changed or already exists: {name}"
        );
        let temporary = crate::files::staging_name();
        let file = parent.open_with(&temporary, OpenOptions::new().create_new(true).write(true))?;
        Ok(Self {
            integrity: None,
            replace,
            root,
            relative,
            parent,
            temporary,
            name,
            file,
            remaining: size,
        })
    }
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
        if let Root::Project(checkout) = &self.root {
            ensure!(
                lock(&host.work.registry).projects.contains(checkout),
                "project registration changed"
            );
            ensure!(
                projects::folder(Path::new(&checkout.path))? == checkout.path,
                "project moved"
            );
        }
        let current = self.root.parent(&self.relative)?.dir_metadata()?;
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

// A multi-gigabyte copy takes a fresh read lock for every chunk. Brief
// registry changes and sync requests must not abort it halfway through.
// Stay within the control connection's five second query deadline.
fn chunk_guard(
    transfers: &std::sync::RwLock<()>,
) -> anyhow::Result<std::sync::RwLockReadGuard<'_, ()>> {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    loop {
        match transfers.try_read() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::WouldBlock)
                if start.elapsed() < Duration::from_secs(2) =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => bail!("timed out or failed waiting for registration or sync: {error}"),
        }
    }
}

// The transfer lock permits concurrent uploads. Serialize only the final
// name changes so two links cannot both check the same old file, then
// replace it in turn. Never hold this over a network, Git or sync_all wait.
fn publication(host: &Host) -> anyhow::Result<std::sync::MutexGuard<'_, ()>> {
    use std::sync::TryLockError;
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match host.work.publication.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => bail!("Cannot publish file: {error}"),
        }
    }
}

// A recursive copy uses a fresh control connection per endpoint. Running
// two Git processes per file would dominate even a local copy. Reuse the
// origin check briefly on that link only, while the repository identity
// and config are unchanged. Every access still validates the registered
// path and descends from an open checkout handle without following links.
#[derive(Default)]
struct Verification {
    project: Option<(Checkout, blake3::Hash, std::time::Instant)>,
    files: Option<PathBuf>,
    source_only: bool,
    desktop: std::collections::BTreeSet<PathBuf>,
}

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
        if let Some((previous, hash, time)) = &self.project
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
        self.project = stamp.map(|hash| (project.clone(), hash, std::time::Instant::now()));
        Ok(())
    }

    fn resolve(
        &mut self,
        host: &Host,
        directory: &str,
        name: &str,
        access: Access,
    ) -> anyhow::Result<(Root, String)> {
        validate_name(name)?;
        let path = Path::new(directory);
        ensure!(path.is_absolute(), "expected an absolute path");
        if let Some(shown) = &self.files {
            ensure!(path.starts_with(shown), "The Files tab changed folders");
        }
        if !self.desktop.is_empty() {
            let file = path.join(name);
            ensure!(
                file.ancestors()
                    .any(|ancestor| self.desktop.contains(ancestor)),
                "File is outside the dropped selection"
            );
        }
        let project = lock(&host.work.registry)
            .projects
            .iter()
            .filter_map(|project| {
                let root = dunce::simplified(Path::new(&project.path));
                Some((project, path.strip_prefix(root).ok()?))
            })
            .max_by_key(|(item, _)| item.path.len())
            .map(|(item, path)| (item.clone(), path.to_owned()));
        let (root, relative) = if let Some((project, relative)) = project {
            self.verify(&project)?;
            (Root::Project(project), relative)
        } else {
            let home = dunce::canonicalize(crate::home_folder()?)?;
            let interactive = self.files.is_some() || !self.desktop.is_empty();
            ensure!(
                interactive || matches!(access, Access::Copy),
                "Changes require a Files tab or registered project"
            );
            let downloads = home.join("Downloads");
            if let Ok(relative) = path.strip_prefix(&downloads) {
                (Root::Downloads(home), relative.to_owned())
            } else if interactive && path.starts_with(&home) {
                let relative = path.strip_prefix(&home)?.to_owned();
                (Root::Folder(home), relative)
            } else {
                let temp = transfer::temporary_folder()?;
                let relative = path.strip_prefix(&temp).ok()
                    .filter(|_| !path.starts_with(&home) || temp.starts_with(&home))
                    .context("Choose a registered project, Downloads, temp or a folder in your home directory")?;
                (Root::Folder(temp), relative.to_owned())
            }
        };
        let path = relative.join(name);
        let mut path = path.to_str().context("invalid project path")?.to_owned();
        if cfg!(windows) {
            path = path.replace('\\', "/");
        }
        Ok((root, path))
    }

    fn checked(
        &mut self,
        host: &Host,
        directory: &str,
        name: &str,
        access: Access,
    ) -> anyhow::Result<Dir> {
        let (root, path) = self.resolve(host, directory, name, access)?;
        root.parent(&path)
    }
}

#[derive(Clone, Copy)]
enum Access {
    Copy,
    Modify,
}

#[derive(Clone)]
enum Root {
    Project(Checkout),
    Downloads(PathBuf),
    Folder(PathBuf),
}

impl Root {
    fn open(&self) -> anyhow::Result<Dir> {
        Ok(match self {
            Self::Project(project) => transfer::root(project)?,
            Self::Folder(path) => Dir::open_ambient_dir(path, cap_std::ambient_authority())?,
            Self::Downloads(home) => Dir::open_ambient_dir(home, cap_std::ambient_authority())?
                .open_dir_nofollow("Downloads")?,
        })
    }
    fn parent(&self, path: &str) -> anyhow::Result<Dir> {
        transfer::parent(&self.open()?, path, false)?.context("parent directory is gone")
    }
}

/// Pin a standalone viewer to the document's own directory, with
/// the same no-link traversal and allowed roots as a Files selection.
pub(super) fn document_parent(host: &Host, directory: &str, name: &str) -> anyhow::Result<Dir> {
    ensure!(
        host.work.session_project(directory).is_none(),
        "Document now belongs to a project"
    );
    let mut verified = Verification {
        files: Some(PathBuf::from(directory)),
        source_only: true,
        ..Verification::default()
    };
    verified.checked(host, directory, name, Access::Copy)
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

fn absolute_path(directory: &str, path: &str) -> anyhow::Result<PathBuf> {
    let base = if path.starts_with("~/") || path.starts_with("~\\") {
        PathBuf::from(crate::home_folder()?).join(&path[2..])
    } else {
        Path::new(directory).join(path)
    };
    ensure!(base.is_absolute(), "expected an absolute base folder");
    Ok(base)
}

fn resolve(directory: &str, path: &str) -> anyhow::Result<Reply> {
    let base = absolute_path(directory, path)?;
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
) -> anyhow::Result<Active> {
    let (folder, name) = split(path)?;
    let parent = if preview {
        ensure!(
            Kind::can_download_preview(name) && path.is_absolute(),
            "not previewable"
        );
        validate_name(name)?;
        Dir::open_ambient_dir(folder, cap_std::ambient_authority())?
    } else {
        verified.checked(host, folder, name, Access::Copy)?
    };
    read_file(&parent, name, size)
}
fn read_file(parent: &Dir, name: &str, size: u64) -> anyhow::Result<Active> {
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
    Ok(Active::Reading {
        file,
        remaining: size,
        modified: meta.modified()?,
    })
}

// A transcript is untrusted. Use a fresh copy scope even if the link
// also holds permission to read a user-selected Files directory.
fn image_preview(
    host: &Host,
    directory: &str,
    path: &str,
    expanded: bool,
) -> anyhow::Result<Reply> {
    use image::ImageDecoder as _;

    let path = absolute_path(directory, path)?;
    // macOS resolves the system /tmp alias to /private/tmp. Never
    // canonicalize the transcript path itself, which could follow links.
    let path = if cfg!(target_os = "macos")
        && let Ok(relative) = path.strip_prefix("/tmp")
    {
        transfer::temporary_folder()?.join(relative)
    } else {
        path
    };
    let (folder, name) = split(dunce::simplified(&path))?;
    ensure!(Kind::of(name) == Kind::Image, "Expected an image");
    let parent = Verification::default().checked(host, folder, name, Access::Copy)?;
    let (data, _) = transfer::bounded_contents(&parent, name, 20 * 1024 * 1024)?
        .context("Image file missing")?;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(192 * 1024 * 1024);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    ensure!(
        (1..=32_000_000).contains(&(u64::from(width) * u64::from(height))),
        "Image exceeds 32 megapixels"
    );
    // Using one decoder for inspection and reading means reserving the
    // output buffer ourselves, just as ImageReader::decode would.
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let mut picture = image::DynamicImage::from_decoder(decoder)?;
    // The thumbnail filter sums 16-bit channels in u32, which can
    // overflow for panoramas. Keep ordinary 8-bit images in place.
    if picture.color().bytes_per_pixel() > picture.color().channel_count() {
        picture = image::DynamicImage::ImageRgba8(picture.into_rgba8());
    }
    let edge = if expanded {
        INLINE_IMAGE_EDGE
    } else {
        THUMBNAIL_EDGE
    };
    if width.max(height) > edge {
        picture = picture.thumbnail(edge, edge);
    }
    let mut png = std::io::Cursor::new(Vec::new());
    picture.write_to(&mut png, image::ImageFormat::Png)?;
    Ok(Reply::Chunk(png.into_inner()))
}

impl FileStream {
    pub(crate) fn run(&mut self, host: &Host, action: FileCommand) -> anyhow::Result<Reply> {
        use FileCommand as F;
        if self.copy.is_some() {
            ensure!(
                matches!(
                    action,
                    F::CopyPage
                        | F::CopyPlan(_)
                        | F::CopyRead(_)
                        | F::CopyWrite(_)
                        | F::Next
                        | F::Append(_)
                        | F::Finish
                ),
                "copy link already bound"
            );
        }
        if self.verified.source_only {
            ensure!(
                matches!(
                    action,
                    F::List(_) | F::Read { preview: false, .. } | F::Next
                ),
                "A copy source is read-only"
            );
        }
        // Next, Append and Finish use the current handle without resolving
        // its path again. Never carry one across a change of scope.
        if matches!(
            action,
            F::CopyStart { .. }
                | F::NativeSource(_)
                | F::Temporary
                | F::FromFiles(_)
                | F::CopySource { .. }
        ) {
            ensure!(matches!(self.active, Active::Idle), "Incomplete file");
            ensure!(
                self.verified.files.is_none(),
                "Already bound to a directory"
            );
        }
        // Exclude checkout changes and CLI sync while applying a mutation,
        // never while waiting for another chunk from the peer.
        let _guard = if matches!(
            &action,
            F::CopyStart { .. }
                | F::CopyWrite(_)
                | F::Create { .. }
                | F::Rename { .. }
                | F::Delete { .. }
                | F::Write { .. }
                | F::Replace { .. }
                | F::Append(_)
                | F::Finish
        ) {
            Some(chunk_guard(&host.work.transfers)?)
        } else {
            None
        };
        let replacing = matches!(action, F::Replace { .. });
        match action {
            F::CopyStart { project, source } => {
                self.start_copy(host, &project, source.as_deref())?;
            }
            F::CopyPage => return self.copy_page(host),
            F::CopyPlan(entries) => return self.copy_plan(host, entries),
            F::CopyRead(entry) => self.copy_file(host, &entry, true)?,
            F::CopyWrite(entry) => self.copy_file(host, &entry, false)?,
            F::NativeSource(paths) => {
                ensure!(
                    !paths.is_empty() && paths.len() <= 10_000,
                    "Invalid selection size"
                );
                let mut entries = Vec::with_capacity(paths.len());
                let mut desktop = std::collections::BTreeSet::new();
                for file in paths {
                    let path = PathBuf::from(file);
                    ensure!(path.is_absolute(), "Expected absolute desktop paths");
                    let entry = files::entry(&path)?;
                    validate_name(&entry.name)?;
                    ensure!(entry.kind != Kind::Link, "Cannot copy a link");
                    desktop.insert(path);
                    entries.push(entry);
                }
                self.verified.desktop = desktop;
                self.verified.source_only = true;
                return Ok(Reply::Entries(entries));
            }
            F::Temporary => {
                let mut builder = tempfile::Builder::new();
                builder.prefix("deck-drop-");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    builder.permissions(std::fs::Permissions::from_mode(0o700));
                }
                let folder = builder.tempdir_in(transfer::temporary_folder()?)?;
                let path = folder
                    .path()
                    .to_str()
                    .context("Invalid temporary path")?
                    .to_owned();
                self.verified.files = Some(folder.path().to_owned());
                self.temporary = Some(folder);
                return Ok(Reply::Text(path));
            }
            F::KeepTemporary => {
                ensure!(matches!(self.active, Active::Idle), "Incomplete file");
                let directory = self.temporary.take().context("No temporary copy")?;
                // Other programs may keep the pasted path open beyond
                // this host's lifetime. Leave completed copies to OS temp cleanup.
                let _published = directory.keep();
            }
            F::Counterparts {
                project,
                worktree,
                paths,
            } => {
                ensure!(paths.len() <= 10_000, "Too many paths");
                let Some(item) = lock(&host.work.registry)
                    .projects
                    .iter()
                    .find(|item| item.project.id == project && item.project.worktree == worktree)
                    .cloned()
                else {
                    return Ok(Reply::Counterparts(Vec::new()));
                };
                self.verified.verify(&item)?;
                let root = transfer::root(&item)?;
                let mut matches = Vec::new();
                for relative in paths {
                    let Some(parent) = transfer::parent(&root, &relative, false)? else {
                        return Ok(Reply::Counterparts(Vec::new()));
                    };
                    let name = relative.rsplit('/').next().context("Invalid path")?;
                    if !parent
                        .symlink_metadata(name)
                        .is_ok_and(|file| file.is_file() || file.is_dir())
                    {
                        return Ok(Reply::Counterparts(Vec::new()));
                    }
                    let path = dunce::simplified(Path::new(&item.path))
                        .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
                    matches.push(path.display().to_string());
                }
                return Ok(Reply::Counterparts(matches));
            }
            F::FromFiles(id) => {
                let surface = host.surface(id)?;
                ensure!(surface.program.files().is_some(), "Expected a Files tab");
                self.verified.files = Some(PathBuf::from(surface.program.info().directory));
            }
            F::CopySource { surface, directory } => {
                let tab = host.surface(surface)?;
                let files = tab.program.files().context("Expected a Files tab")?;
                ensure!(files.has_shown(&directory), "Select the source files again");
                self.verified.files = Some(PathBuf::from(directory));
                self.verified.source_only = true;
            }
            F::CheckTargets { directory, names } => {
                // A failed check must leave neither a partial list nor
                // confirmations from an earlier request on this link.
                self.conflicts.clear();
                ensure!(names.len() <= 10_000, "Too many copy targets");
                ensure!(
                    self.verified
                        .files
                        .as_ref()
                        .is_some_and(|shown| Path::new(&directory).starts_with(shown)),
                    "The destination tab changed folders"
                );
                let mut checked = std::collections::BTreeMap::new();
                let mut conflicts = Vec::new();
                if let Some(first) = names.first() {
                    let parent = self
                        .verified
                        .checked(host, &directory, first, Access::Copy)?;
                    for name in names {
                        validate_name(&name)?;
                        if let Some(stamp) = Stamp::read(&parent, &name)? {
                            checked.insert(Path::new(&directory).join(&name), stamp);
                            conflicts.push(name);
                        }
                    }
                }
                self.conflicts = checked;
                return Ok(Reply::Conflicts(conflicts));
            }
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
            F::ImagePreview {
                directory,
                path,
                expanded,
            } => return image_preview(host, &directory, &path, expanded),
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
                        .checked(host, directory, name, Access::Copy)?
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
                let parent = self.verified.checked(
                    host,
                    &directory,
                    &name,
                    if folder { Access::Copy } else { Access::Modify },
                )?;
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
                let parent = self
                    .verified
                    .checked(host, &directory, &name, Access::Modify)?;
                let _publication = publication(host)?;
                ensure!(
                    !parent.symlink_metadata(&name)?.is_symlink(),
                    "cannot rename a link"
                );
                platform::rename_new(&parent, &name, &new_name)?;
            }
            F::Delete { directory, name } => {
                let parent = self
                    .verified
                    .checked(host, &directory, &name, Access::Modify)?;
                let _publication = publication(host)?;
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
                self.active = open_read(&mut self.verified, host, Path::new(&path), size, preview)?;
            }
            F::Next => {
                let Active::Reading {
                    mut file,
                    remaining,
                    modified,
                } = std::mem::take(&mut self.active)
                else {
                    bail!("no download")
                };
                let mut bytes =
                    vec![0; usize::try_from(remaining).unwrap_or(usize::MAX).min(CHUNK)];
                file.read_exact(&mut bytes)?;
                let remaining = remaining - bytes.len() as u64;
                if remaining == 0 {
                    ensure!(file.read(&mut [0])? == 0, "source grew while reading");
                    ensure!(
                        file.metadata()?.modified()? == modified,
                        "source changed while reading"
                    );
                } else {
                    self.active = Active::Reading {
                        file,
                        remaining,
                        modified,
                    };
                }
                return Ok(Reply::Chunk(bytes));
            }
            F::Replace {
                directory,
                name,
                size,
            }
            | F::Write {
                directory,
                name,
                size,
            } => {
                let (root, relative) =
                    self.verified
                        .resolve(host, &directory, &name, Access::Copy)?;
                let parent = root.parent(&relative)?;
                let replace = if replacing {
                    Some(
                        self.conflicts
                            .remove(&Path::new(&directory).join(&name))
                            .context("No confirmation for this file")?,
                    )
                } else {
                    None
                };
                self.active = Active::Writing(Box::new(Upload::new(
                    root, relative, parent, name, size, replace,
                )?));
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
                if let Some((_, hash)) = &mut upload.integrity {
                    hash.update(&bytes);
                }
                upload.remaining -= bytes.len() as u64;
                self.active = Active::Writing(upload);
            }
            F::Finish => {
                let Active::Writing(upload) = std::mem::take(&mut self.active) else {
                    bail!("no upload")
                };
                ensure!(upload.remaining == 0, "incomplete copy");
                if let Some((expected, hash)) = &upload.integrity {
                    ensure!(
                        hash.finalize().as_bytes() == expected,
                        "digest mismatch copying {}",
                        upload.relative
                    );
                }
                upload.file.sync_all()?;
                if let Root::Project(checkout) = &upload.root {
                    self.verified.verify(checkout)?;
                }
                let _publication = publication(host)?;
                upload.check_destination(host)?;
                if let Some(expected) = &upload.replace {
                    ensure!(
                        Stamp::read(&upload.parent, &upload.name)?.as_ref() == Some(expected),
                        "Destination changed during transfer: {}",
                        upload.name
                    );
                    upload
                        .parent
                        .rename(&upload.temporary, &upload.parent, &upload.name)?;
                } else {
                    platform::rename_new(&upload.parent, &upload.temporary, &upload.name)?;
                }
            }
        }
        Ok(Reply::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_accepts_html_documents_and_rejects_scripts_and_executables() {
        let state = tempfile::tempdir().unwrap();
        let (host, _events) = crate::tests::test_host(state.path(), crate::starter::ProgramStarter);
        let root = tempfile::tempdir().unwrap();
        for name in [
            "Listen now.HTML",
            "report.htm",
            "report.html.exe",
            "script.js",
        ] {
            let path = root.path().join(name);
            std::fs::write(&path, b"<audio>").unwrap();
            let result = open_read(&mut Verification::default(), &host, &path, 7, true);
            assert_eq!(
                result.is_ok(),
                matches!(name, "Listen now.HTML" | "report.htm"),
                "{name}"
            );
        }
    }

    #[test]
    fn copy_chunk_waits_for_a_concurrent_registration() {
        let lock = std::sync::RwLock::new(());
        std::thread::scope(|scope| {
            let write = lock.write().unwrap();
            let handle = std::thread::Builder::new()
                .name("waiting copy".into())
                .spawn_scoped(scope, || {
                    drop(super::chunk_guard(&lock).unwrap());
                })
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(25));
            drop(write);
            handle.join().unwrap();
        });
    }

    #[test]
    fn image_previews_scale_both_sizes_and_preserve_small_images() {
        let state = tempfile::tempdir().unwrap();
        let (host, _events) = crate::tests::test_host(state.path(), crate::starter::ProgramStarter);
        let root = tempfile::tempdir_in(transfer::temporary_folder().unwrap()).unwrap();
        let directory = root.path().to_str().unwrap();
        let file = root.path().join("wide image.png");
        let pixel = image::Rgba([50, 90, 120, 200]);
        image::RgbaImage::from_pixel(2048, 128, pixel)
            .save(&file)
            .unwrap();
        let preview = |path: &Path, expanded| {
            let command = FileCommand::ImagePreview {
                directory: directory.into(),
                path: path.to_str().unwrap().into(),
                expanded,
            };
            let Reply::Chunk(bytes) = FileStream::default().run(&host, command).unwrap() else {
                panic!("missing image");
            };
            image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
                .unwrap()
                .into_rgba8()
        };
        let thumbnail = preview(Path::new("wide image.png"), false);
        assert_eq!(thumbnail.dimensions(), (THUMBNAIL_EDGE, 5));
        assert_eq!(*thumbnail.get_pixel(0, 0), pixel);
        let large = preview(&file, true);
        assert_eq!(large.dimensions(), (INLINE_IMAGE_EDGE, 64));
        assert_eq!(*large.get_pixel(0, 0), pixel);
        let tiny = image::RgbaImage::from_pixel(3, 7, pixel);
        tiny.save(&file).unwrap();
        assert_eq!(preview(&file, true), tiny);
        assert_eq!(preview(&file, false), tiny);
        #[cfg(target_os = "macos")]
        {
            let relative = file
                .strip_prefix(transfer::temporary_folder().unwrap())
                .unwrap();
            assert_eq!(preview(&Path::new("/tmp").join(relative), false), tiny);
        }
    }

    #[test]
    fn image_previews_reject_protected_paths_and_invalid_files() {
        let state = tempfile::tempdir().unwrap();
        let (host, _events) = crate::tests::test_host(state.path(), crate::starter::ProgramStarter);
        let root = tempfile::tempdir_in(transfer::temporary_folder().unwrap()).unwrap();
        let directory = root.path().to_str().unwrap();
        let preview = |name| image_preview(&host, directory, name, false);
        let file = root.path().join("test.png");
        image::GrayImage::new(4, 4).save(&file).unwrap();
        assert!(preview("test.png").is_ok());
        assert!(preview("../test.png").is_err());
        let outside = transfer::temporary_folder()
            .unwrap()
            .parent()
            .unwrap()
            .join("outside.png");
        assert!(
            preview(outside.to_str().unwrap())
                .unwrap_err()
                .to_string()
                .contains("registered project")
        );
        std::fs::create_dir(root.path().join(".git")).unwrap();
        for name in [".git/test.png", ".env.png", "note.txt"] {
            std::fs::copy(&file, root.path().join(name)).unwrap();
            assert!(preview(name).is_err(), "{name}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&file, root.path().join("link.png")).unwrap();
            assert!(preview("link.png").is_err());
        }
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(20 * 1024 * 1024 + 1)
            .unwrap();
        assert!(preview("test.png").is_err());
        std::fs::write(&file, b"not an image").unwrap();
        assert!(preview("test.png").is_err());
        // A valid header suffices to reject the image before allocating pixels.
        let mut bytes = Vec::new();
        png::Encoder::new(&mut bytes, 8000, 4001)
            .write_header()
            .unwrap()
            .write_chunk(png::chunk::IDAT, &[])
            .unwrap();
        std::fs::write(&file, bytes).unwrap();
        assert!(
            preview("test.png")
                .unwrap_err()
                .to_string()
                .contains("32 megapixels")
        );
    }

    #[test]
    fn a_copy_rejects_an_in_place_edit_between_chunks() {
        let state = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let (host, _events) = crate::tests::test_host(state.path(), crate::starter::ProgramStarter);
        let file = source.path().join("image.png");
        std::fs::write(&file, vec![1; CHUNK + 1]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        let mut stream = FileStream::default();
        stream
            .run(
                &host,
                FileCommand::Read {
                    path: file.display().to_string(),
                    size: CHUNK as u64 + 1,
                    preview: true,
                },
            )
            .unwrap();
        assert!(matches!(
            stream.run(&host, FileCommand::Next).unwrap(),
            Reply::Chunk(bytes) if bytes == vec![1; CHUNK]
        ));
        std::fs::write(&file, vec![2; CHUNK + 1]).unwrap();
        assert!(stream.run(&host, FileCommand::Next).is_err());
        assert!(stream.run(&host, FileCommand::Next).is_err());
    }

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
        assert!(verification.project.is_some());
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

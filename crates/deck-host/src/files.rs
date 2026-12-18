//! Files sessions publish structured directory snapshots over the same
//! attachment and coalescing machinery as terminal frames.
use crate::surface::{Notifier, Surface};
use anyhow::{Context as _, ensure};
use deck_protocol::{
    Grid, Key, SurfaceInfo,
    files::{Entry, Kind, Listing, Navigation},
    palette,
};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

pub(crate) fn directory(path: &Path) -> anyhow::Result<String> {
    ensure!(
        path.is_absolute() && path.is_dir(),
        "not an absolute directory: {}",
        path.display()
    );
    Ok(dunce::canonicalize(path)?
        .to_str()
        .context("directory is not UTF-8")?
        .to_owned())
}

fn label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub(crate) fn entry(path: &Path) -> anyhow::Result<Entry> {
    let metadata = path.symlink_metadata()?;
    let name = label(path);
    let kind = if metadata.is_dir() {
        Kind::Folder
    } else if metadata.is_file() {
        Kind::of(&name)
    } else {
        Kind::Link
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|time| i64::try_from(time.as_secs()).ok());
    Ok(Entry {
        name,
        kind,
        size: metadata.len(),
        modified,
    })
}

pub(crate) fn entries(path: &Path) -> anyhow::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut bytes = 0;
    for item in path.read_dir()? {
        let item = item?;
        if staging(&item.path()) {
            continue;
        }
        ensure!(
            item.file_name().to_str().is_some(),
            "a filename is not UTF-8"
        );
        let item = match entry(&item.path()) {
            Ok(item) => item,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        bytes += item.name.len() + 48;
        ensure!(
            bytes < 8 * 1024 * 1024 && entries.len() < 100_000,
            "directory too large to list"
        );
        entries.push(item);
    }
    Ok(entries)
}

pub(crate) struct Files {
    state: Mutex<State>,
    navigation: Mutex<()>,
    notifier: Notifier,
}
struct State {
    info: SurfaceInfo,
    back: Vec<String>,
    forward: Vec<String>,
    // Back followed by entering a sibling clears Forward. A selection
    // copied before Back still needs a read-only source when pasted.
    copy_sources: std::collections::VecDeque<String>,
    watcher: Result<RecommendedWatcher, String>,
}

const HISTORY_LIMIT: usize = 100;

pub(crate) fn staging_name() -> String {
    format!(".deck-part-{}", uuid::Uuid::new_v4())
}

pub(crate) fn staging(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(".deck-part-"))
        .is_some_and(|name| uuid::Uuid::parse_str(name).is_ok())
}

fn watch(path: &str, notifier: Notifier) -> Result<RecommendedWatcher, String> {
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        match event {
            Ok(event)
                if matches!(event.kind, EventKind::Access(_))
                    || (!event.paths.is_empty() && event.paths.iter().all(|p| staging(p))) =>
            {
                return;
            }
            Err(error) => tracing::warn!(%error,"directory watch failed"),
            _ => {}
        }
        notifier.changed();
    })
    .map_err(|e| e.to_string())?;
    watcher
        .watch(Path::new(path), RecursiveMode::NonRecursive)
        .map_err(|e| e.to_string())?;
    Ok(watcher)
}

impl Files {
    pub(crate) fn new(mut info: SurfaceInfo, notifier: Notifier) -> Self {
        info.title = label(Path::new(&info.directory));
        let watcher = watch(&info.directory, notifier.clone());
        Self {
            state: Mutex::new(State {
                info,
                watcher,
                back: Vec::new(),
                forward: Vec::new(),
                copy_sources: std::collections::VecDeque::new(),
            }),
            navigation: Mutex::new(()),
            notifier,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn has_shown(&self, directory: &str) -> bool {
        let state = self.state();
        state.info.directory == directory || state.copy_sources.iter().any(|path| path == directory)
    }

    pub(crate) fn listing(&self) -> Listing {
        let state = self.state();
        let path = state.info.directory.clone();
        let mut listing = Listing {
            breadcrumbs: Path::new(&path)
                .ancestors()
                .map(|p| (label(p), p.display().to_string()))
                .collect(),
            path,
            back: !state.back.is_empty(),
            forward: !state.forward.is_empty(),
            entries: Vec::new(),
            error: state
                .watcher
                .as_ref()
                .err()
                .map(|e| format!("Auto-refresh unavailable: {e}")),
        };
        drop(state);
        listing.breadcrumbs.reverse();
        match entries(Path::new(&listing.path)) {
            Ok(entries) => listing.entries = entries,
            Err(error) => listing.error = Some(format!("{error:#}")),
        }
        listing
    }

    pub(crate) fn navigate(&self, host: &crate::Host, action: &Navigation) -> anyhow::Result<()> {
        // Serialize simultaneous Back requests through persistence, without
        // holding the state lock needed by Welcome across filesystem I/O.
        let _navigation = self
            .navigation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let target = {
            let state = self.state();
            match action {
                Navigation::To(path) => path,
                Navigation::Back => state.back.last().context("no earlier folder")?,
                Navigation::Forward => state.forward.last().context("no later folder")?,
                Navigation::Refresh => &state.info.directory,
            }
            .clone()
        };
        let path = directory(Path::new(&target))?;
        std::fs::read_dir(&path)?;
        let watcher = watch(&path, self.notifier.clone());
        let mut state = self.state();
        let old = std::mem::replace(&mut state.info.directory, path.clone());
        let previous = std::mem::replace(&mut state.watcher, watcher);
        state.info.title = label(Path::new(&path));
        if old != path {
            state.copy_sources.push_front(old.clone());
            state.copy_sources.truncate(HISTORY_LIMIT);
            match action {
                Navigation::Back => {
                    state.back.pop();
                    state.forward.push(old);
                }
                Navigation::Forward => {
                    state.forward.pop();
                    state.back.push(old);
                }
                _ => {
                    state.forward.clear();
                    state.back.push(old);
                    if state.back.len() > HISTORY_LIMIT {
                        state.back.remove(0);
                    }
                }
            }
        }
        drop(state);
        drop(previous);
        let mut saved = host.lock_saved();
        let record = saved
            .surfaces
            .iter_mut()
            .find(|s| s.id == self.notifier.surface)
            .context("Files tab closed")?;
        if record.directory != path {
            record.directory = path;
            host.persist(&saved);
        }
        self.notifier.changed();
        Ok(())
    }
}

impl Surface for Files {
    fn files(&self) -> Option<&Self> {
        Some(self)
    }
    fn info(&self) -> SurfaceInfo {
        self.state().info.clone()
    }
    fn snapshot(&self) -> Grid {
        Grid::blank(1, 2, palette::FOREGROUND, palette::BACKGROUND)
    }
    fn screen_text(&self) -> anyhow::Result<String> {
        let directory = self.state().info.directory.clone();
        let mut items = entries(Path::new(&directory))?;
        items.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let mut text = String::new();
        for line in std::iter::once(directory).chain(items.into_iter().map(|entry| entry.name)) {
            if !text.is_empty() {
                text.push('\n');
            }
            // File names can contain terminal controls and line breaks.
            for c in line.chars() {
                if c.is_control() {
                    text.extend(c.escape_default());
                } else {
                    text.push(c);
                }
            }
        }
        Ok(text)
    }
    fn key(&self, _: &Key) -> anyhow::Result<()> {
        anyhow::bail!("Files has no terminal input")
    }
    fn paste(&self, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("Files accepts files only")
    }
    fn resize(&self, _: u16, _: u16) -> anyhow::Result<()> {
        Ok(())
    }
    fn close(&self) {}
}

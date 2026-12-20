//! What the host owns and serves: programs with grids and Files tabs.

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use deck_protocol::{Grid, Key, SurfaceId, SurfaceInfo};

/// Collect a killed program with no waiter thread, including one whose
/// surface failed to start. Dropping Child alone leaves a zombie on Unix.
pub(crate) fn reap(child: &mut dyn portable_pty::Child) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                tracing::error!(pid = ?child.process_id(), "program did not exit within 2 s of being killed");
                return;
            }
            Err(error) => {
                tracing::warn!(%error, pid = ?child.process_id(), "could not reap program");
                return;
            }
        }
    }
}

/// A host-owned tab whose contents are fetched as bounded documents.
pub(crate) struct Document {
    info: SurfaceInfo,
    notifier: Notifier,
    watch: std::sync::Mutex<Option<(std::path::PathBuf, notify::RecommendedWatcher)>>,
}
impl Document {
    pub(crate) fn new(info: SurfaceInfo, notifier: Notifier) -> Self {
        Self {
            info,
            notifier,
            watch: std::sync::Mutex::default(),
        }
    }
}
impl Surface for Document {
    fn info(&self) -> SurfaceInfo {
        self.info.clone()
    }
    fn watch_document(
        &self,
        root: &std::path::Path,
        git_dir: Option<&std::path::Path>,
    ) -> anyhow::Result<()> {
        use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};
        let mut active = self
            .watch
            .try_lock()
            .map_err(|_| anyhow::anyhow!("repository watcher busy"))?;
        if active
            .as_ref()
            .is_some_and(|(previous, _)| previous == root)
        {
            return Ok(());
        }
        let file = git_dir.is_none().then(|| root.to_owned());
        let notifier = self.notifier.clone();
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                match event {
                    Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => return,
                    Ok(event)
                        if file.as_ref().is_some_and(|path| {
                            !event.paths.is_empty()
                                && !event
                                    .paths
                                    .iter()
                                    .any(|p| dunce::simplified(p) == dunce::simplified(path))
                        }) =>
                    {
                        return;
                    }
                    Err(error) => tracing::warn!(%error,"document watch failed"),
                    _ => {}
                }
                notifier.changed();
            },
            notify::Config::default().with_follow_symlinks(false),
        )?;
        if let Some(git_dir) = git_dir {
            watcher.watch(root, RecursiveMode::Recursive)?;
            if !git_dir.starts_with(root) {
                watcher.watch(git_dir, RecursiveMode::Recursive)?;
            }
        } else {
            // Editors often save by renaming a temporary file over the old one.
            let parent = root
                .parent()
                .ok_or_else(|| anyhow::anyhow!("missing parent"))?;
            watcher.watch(parent, RecursiveMode::NonRecursive)?;
        }
        *active = Some((root.to_owned(), watcher));
        Ok(())
    }
    fn snapshot(&self) -> Grid {
        Grid::blank(
            1,
            2,
            deck_protocol::palette::FOREGROUND,
            deck_protocol::palette::BACKGROUND,
        )
    }
    fn key(&self, _: &Key) -> anyhow::Result<()> {
        anyhow::bail!("no terminal input")
    }
    fn paste(&self, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("no terminal input")
    }
    fn resize(&self, _: u16, _: u16) -> anyhow::Result<()> {
        Ok(())
    }
    fn close(&self) {}
}

pub(crate) trait Surface: Send + Sync {
    fn live(
        &self,
        _: String,
        _: Box<deck_protocol::live::Request>,
    ) -> anyhow::Result<Box<deck_protocol::live::Page>> {
        anyhow::bail!("this session has no conversation driver")
    }
    fn watch_document(
        &self,
        _: &std::path::Path,
        _: Option<&std::path::Path>,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not a document")
    }
    fn files(&self) -> Option<&crate::files::Files> {
        None
    }
    fn buffers(&self) -> Vec<crate::neovim::Buffer> {
        Vec::new()
    }
    fn edit(&self, _path: &str, _line: u32, _column: u32) -> anyhow::Result<()> {
        anyhow::bail!("not an editor")
    }
    /// A missing right snapshot uses the editor's real working buffer.
    fn git_diff(&self, _path: &str, _left: String, _right: Option<String>) -> anyhow::Result<()> {
        anyhow::bail!("not an editor")
    }
    fn info(&self) -> SurfaceInfo;
    fn snapshot(&self) -> Grid;
    fn screen_text(&self) -> anyhow::Result<String> {
        Ok(crate::screen_text(&self.snapshot()))
    }
    /// The screen as seen from `place` in the scrollback, which is first
    /// settled against the scrollback's length (`ScrollPlace::settle`). Both
    /// happen under one hold of the surface's lock: output arriving between
    /// reading the length and reading the lines would show the view off by
    /// those lines. One without scrollback shows its screen.
    fn snapshot_scrolled(&self, place: &mut ScrollPlace) -> Grid {
        place.settle(0);
        self.snapshot()
    }
    fn editor_click(&self, _row: u16, _column: u16) -> anyhow::Result<()> {
        anyhow::bail!("not an editor")
    }
    fn scroll_editor(&self, _top: u32) -> anyhow::Result<()> {
        anyhow::bail!("not an editor")
    }
    fn dictate(&self, _edit: Option<(String, String)>) -> anyhow::Result<Option<String>> {
        anyhow::bail!("not an editor")
    }
    fn key(&self, key: &Key) -> anyhow::Result<()>;
    /// False lets the caller scroll just this client's history.
    fn wheel(&self, _lines: i32, _row: u16, _column: u16) -> anyhow::Result<bool> {
        Ok(false)
    }
    fn paste(&self, text: &str) -> anyhow::Result<()>;
    fn resize(&self, rows: u16, columns: u16) -> anyhow::Result<()>;
    /// Ends the surface's process. Its reader then reports `Exited`.
    fn close(&self);
    /// The output to save for a restart, if it changed since the last call.
    fn unsaved_output(&self) -> Option<String> {
        None
    }
}

/// A client's place in a surface's scrollback.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ScrollPlace {
    /// How many lines up into the scrollback the view is; 0 is the live
    /// screen, which follows the output.
    pub(crate) offset: usize,
    /// The scrollback's length when the place was last settled; `None`
    /// before the first time, when a scroll is from the bottom as it is.
    pub(crate) history: Option<usize>,
}

impl ScrollPlace {
    /// Moves a view up in the scrollback by as many lines as the scrollback
    /// changed since the last call, so it stays on the lines it showed: new
    /// output pushes lines in, and a taller screen takes lines back out of it
    /// (a view on those reaches the live screen, where they now are). Then
    /// clamps it to the top. Returns the offset to show.
    ///
    /// Anchored on the scrollback's length, so once it stops growing at the
    /// emulator's limit, output moves a scrolled view along with it.
    pub(crate) fn settle(&mut self, history: usize) -> usize {
        if let Some(last) = self.history
            && self.offset > 0
        {
            if history > last {
                self.offset = self.offset.saturating_add(history - last);
            } else {
                self.offset = self.offset.saturating_sub(last - history);
            }
        }
        self.offset = self.offset.min(history);
        self.history = Some(history);
        self.offset
    }
}

/// How a surface tells the host something happened, from its own threads.
pub(crate) enum SurfaceEvent {
    /// The grid changed; clients attached to it should get a new one.
    Changed(SurfaceId),
    /// A recovery snapshot, including buffers no window currently shows.
    EditorCheckpoint(SurfaceId, String),
    BuffersChanged(Vec<String>),
    CodexThread(SurfaceId, String),
    Native(SurfaceId, std::sync::Arc<()>, String, String),
    /// The surface's process ended; it is gone.
    Exited(SurfaceId, std::sync::Arc<()>),
}

/// A surface's handle on the host's event channel.
#[derive(Clone)]
pub(crate) struct Notifier {
    pub(crate) launch: std::sync::Arc<()>,
    pub(crate) surface: SurfaceId,
    pub(crate) events: Sender<SurfaceEvent>,
}

impl Notifier {
    pub(crate) fn changed(&self) {
        // The host only drops the receiver when it is shutting down, when
        // there is nobody left to tell.
        if self
            .events
            .send(SurfaceEvent::Changed(self.surface))
            .is_err()
        {
            tracing::debug!(surface = self.surface.0, "change after the host stopped");
        }
    }

    pub(crate) fn exited(&self) {
        if self
            .events
            .send(SurfaceEvent::Exited(self.surface, self.launch.clone()))
            .is_err()
        {
            tracing::debug!(surface = self.surface.0, "exit after the host stopped");
        }
    }
}

#[cfg(test)]
fn check_external_edit(markdown: bool) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let (events, receiver) = std::sync::mpsc::channel();
    let id = SurfaceId(9);
    let document = Document::new(
        SurfaceInfo {
            id,
            kind: deck_protocol::SurfaceKind::Git { module: None },
            title: String::new(),
            icon: deck_protocol::SurfaceIcon::Git,
            directory: root.display().to_string(),
            project: None,
            running: true,
        },
        Notifier {
            surface: id,
            launch: std::sync::Arc::new(()),
            events,
        },
    );
    if markdown {
        let path = root.join("viewer.md");
        std::fs::write(&path, "original").unwrap();
        document.watch_document(&path, None).unwrap();
        std::fs::write(root.join("tmp"), "replacement").unwrap();
        std::fs::rename(root.join("tmp"), &path).unwrap();
    } else {
        document.watch_document(&root, Some(&root)).unwrap();
        std::fs::write(root.join("source.txt"), "external edit").unwrap();
    }
    assert!(
        matches!(receiver.recv_timeout(Duration::from_secs(5)),Ok(SurfaceEvent::Changed(changed)) if changed==id)
    );
}

#[test]
fn repository_notifies_clients_of_external_edits() {
    check_external_edit(false);
}

#[test]
fn markdown_notifies_clients_of_replacement_saves() {
    check_external_edit(true);
}

/// Alacritty requires two columns for a wide character and its spacer.
/// Keep the largest grid well under the frame limit.
pub(crate) fn clamp_size(rows: u16, columns: u16) -> (u16, u16) {
    (rows.clamp(1, 1000), columns.clamp(2, 1000))
}

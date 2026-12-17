//! File commands and confirmations shared by Files and grid links.
use super::{SurfacePanel, links::Target};
use crate::file_ops::{self, Peer, Plan, Progress, Selection};
use anyhow::{bail, ensure};
use deck_protocol::{
    SurfaceId,
    control::Reply,
    files::{ASK_BYTES, Entry, FileCommand as Action, Kind},
};
use gpui_kit::{
    App, Context, Global, InteractiveElement as _, IntoElement, ParentElement as _, PromptLevel,
    StatefulInteractiveElement as _, Styled as _, Task, Window, div, rgb,
};
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

#[derive(Default)]
struct Previews(Vec<tempfile::NamedTempFile>);
impl Global for Previews {}

pub(super) struct Job {
    progress: Arc<Progress>,
    _redraw: Task<()>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.progress.cancelled.store(true, Ordering::Relaxed);
    }
}

type Work = Box<dyn FnOnce(&Progress) -> anyhow::Result<Outcome> + Send>;

enum Outcome {
    Complete(String),
    Opened(Peer, SurfaceId),
    LocalFolder(std::path::PathBuf),
    Resolved(Peer, String, Entry, u32, u32),
    Preview(tempfile::NamedTempFile),
    Plan(Plan, String),
}

impl Outcome {
    // Cancel can arrive after the worker returns but before the UI gets
    // the result. A completed mutation stands, but never start another job.
    fn finish(self, progress: &Progress) -> anyhow::Result<Self> {
        if !matches!(self, Self::Complete(_)) {
            progress.check()?;
        }
        Ok(self)
    }
}

pub(super) fn size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let (unit, scale) = if bytes < 1024 * 1024 {
        ("KB", 1024)
    } else if bytes < 1024 * 1024 * 1024 {
        ("MB", 1024 * 1024)
    } else {
        ("GB", 1024 * 1024 * 1024)
    };
    format!("{}.{} {unit}", bytes / scale, (bytes % scale) * 10 / scale)
}

impl SurfacePanel {
    pub(super) fn fork(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(peer) = self.peer(cx) else {
            self.browser.message = Some("Disconnected".into());
            cx.notify();
            return;
        };
        let id = self.surface;
        self.run(window, cx, move |_| {
            let Reply::Opened(opened) =
                peer.connect()?
                    .call(deck_protocol::control::Command::Archive(
                        deck_protocol::archive::Request::Fork(id),
                    ))?
            else {
                bail!("expected an agent tab")
            };
            Ok(Outcome::Opened(peer, opened))
        });
    }

    pub(super) fn search_project(&self, cx: &mut App) {
        let scope = self
            .peer(cx)
            .map_or(crate::home::search::Scope::All, |peer| {
                crate::home::search::Scope::Tab(peer.key, self.surface)
            });
        crate::home::search::open(scope, cx);
    }

    pub(super) fn open_local_folder(
        &mut self,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.run(window, cx, move |_| {
            // A menu can outlive the directory it described. Never hand
            // a replacement file or link to the system opener.
            ensure!(
                path.symlink_metadata()?.is_dir(),
                "No longer a folder: {}",
                path.display()
            );
            Ok(Outcome::LocalFolder(path))
        });
    }

    pub(super) fn peer(&self, cx: &App) -> Option<Peer> {
        Peer::from(self.connection.read(cx))
    }

    pub(super) fn status_bar(&self, cx: &mut Context<'_, Self>) -> Option<impl IntoElement> {
        let (text, button) = if let Some(job) = &self.browser.job {
            let bytes = job.progress.bytes.load(Ordering::Relaxed);
            (
                if bytes == 0 {
                    "Working…".into()
                } else {
                    format!("Transferred {}", size(bytes))
                },
                "Cancel",
            )
        } else {
            (self.browser.message.clone()?, "Dismiss")
        };
        Some(
            div()
                .absolute()
                .bottom_2()
                .left_2()
                .right_2()
                .flex()
                .items_center()
                .bg(rgb(0x0033_3333))
                .rounded_md()
                .p_2()
                .text_sm()
                .text_color(rgb(0x00ee_eeee))
                .child(div().flex_1().min_w_0().child(text))
                .child(
                    div()
                        .id("status-action")
                        .cursor_pointer()
                        .text_color(rgb(0x0086_c9ff))
                        .child(button)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(job) = &this.browser.job {
                                job.progress.cancelled.store(true, Ordering::Relaxed);
                            }
                            this.browser.message = None;
                            cx.notify();
                        })),
                ),
        )
    }

    fn run(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
        work: impl FnOnce(&Progress) -> anyhow::Result<Outcome> + Send + 'static,
    ) {
        self.start_job(window, cx, Box::new(work));
    }

    fn start_job(&mut self, window: &mut Window, cx: &mut Context<'_, Self>, work: Work) {
        if self.browser.job.is_some() {
            return;
        }
        let progress = Arc::new(Progress::default());
        let redraw = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(180))
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        self.browser.message = None;
        self.browser.job = Some(Job {
            progress: progress.clone(),
            _redraw: redraw,
        });
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let worker = progress.clone();
            let result = cx
                .background_executor()
                .spawn(async move { work(&worker) })
                .await;
            let _closed = this.update_in(cx, |this, window, cx| {
                let result = result.and_then(|outcome| outcome.finish(&progress));
                this.browser.job = None;
                match result {
                    Ok(Outcome::Complete(message)) => {
                        this.browser.message = (!message.is_empty()).then_some(message);
                    }
                    Ok(Outcome::Opened(peer, id)) => crate::route(peer, id, cx),
                    Ok(Outcome::LocalFolder(path)) => cx.open_with_system(&path),
                    Ok(Outcome::Resolved(peer, path, entry, line, column)) => {
                        this.resolved(peer, path, &entry, (line, column), window, cx);
                    }
                    Ok(Outcome::Preview(file)) => {
                        cx.open_with_system(file.path());
                        cx.default_global::<Previews>().0.push(file);
                    }
                    Ok(Outcome::Plan(plan, description)) => {
                        let question = (plan.bytes > ASK_BYTES)
                            .then(|| format!("Copy {} ({})?", description, size(plan.bytes)));
                        this.confirm(question, "Copy", window, cx, move |this, window, cx| {
                            this.run(window, cx, move |progress| {
                                plan.run(progress)?;
                                Ok(Outcome::Complete("Copy complete".into()))
                            });
                        });
                    }
                    Err(error) => this.browser.message = Some(format!("{error:#}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn confirm(
        &mut self,
        question: Option<String>,
        action: &'static str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
        accept: impl FnOnce(&mut Self, &mut Window, &mut Context<'_, Self>) + 'static,
    ) {
        if let Some(question) = question {
            let answer = window.prompt(
                PromptLevel::Warning,
                &question,
                None,
                &["Cancel", action],
                cx,
            );
            cx.spawn_in(window, async move |this, cx| {
                if answer.await == Ok(1) {
                    let _closed = this.update_in(cx, accept);
                }
            })
            .detach();
        } else {
            accept(self, window, cx);
        }
    }

    pub(super) fn command(
        &mut self,
        action: Action,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.commands(vec![action], window, cx);
    }

    pub(super) fn commands(
        &mut self,
        actions: Vec<Action>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(peer) = self.peer(cx) else {
            self.browser.message = Some("Disconnected".into());
            cx.notify();
            return;
        };
        self.run(window, cx, move |progress| {
            let mut opened = None;
            for action in actions {
                progress.check()?;
                match peer.call(action)? {
                    Reply::Opened(id) => opened = Some(id),
                    Reply::Done => {}
                    _ => bail!("unexpected response"),
                }
            }
            Ok(opened.map_or_else(
                || Outcome::Complete(String::new()),
                |id| Outcome::Opened(peer, id),
            ))
        });
    }

    pub(super) fn copy_here(
        &mut self,
        selection: Selection,
        directory: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(peer) = self.peer(cx) else {
            self.browser.message = Some("Disconnected".into());
            cx.notify();
            return;
        };
        let description = format!(
            "{} from {} to {} on {}",
            if selection.entries.len() == 1 {
                selection.entries[0].name.clone()
            } else {
                format!("{} items", selection.entries.len())
            },
            selection.peer.address,
            directory,
            peer.address
        );
        self.run(window, cx, move |progress| {
            Ok(Outcome::Plan(
                Plan::build(selection, peer, directory, progress)?,
                description,
            ))
        });
    }

    pub(super) fn open_link(
        &mut self,
        target: Target,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let (path, line, column) = match target {
            Target::Url(url) => {
                cx.open_url(&url);
                return;
            }
            Target::Path { path, line, column } => (path, line, column),
        };
        let Some(peer) = self.peer(cx) else {
            self.browser.message = Some("Disconnected".into());
            cx.notify();
            return;
        };
        let Some(directory) = self
            .connection
            .read(cx)
            .surfaces
            .get(&self.surface)
            .map(|info| info.directory.clone())
        else {
            return;
        };
        self.run(window, cx, move |_| {
            let Reply::Resolved { path, entry } = peer.call(Action::Resolve { directory, path })?
            else {
                bail!("expected a file or directory")
            };
            Ok(Outcome::Resolved(peer, path, entry, line, column))
        });
    }

    fn resolved(
        &mut self,
        peer: Peer,
        path: String,
        entry: &Entry,
        position: (u32, u32),
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let (line, column) = position;
        if !matches!(entry.kind, Kind::Folder)
            && super::preview::supported(&path)
            && position == (1, 1)
            && self
                .connection
                .read(cx)
                .surfaces
                .get(&self.surface)
                .is_some_and(|s| s.project.is_some())
        {
            return self.command(
                Action::Preview {
                    directory: String::new(),
                    path,
                },
                window,
                cx,
            );
        }
        match entry.kind {
            Kind::Folder => self.command(
                Action::Browse {
                    path,
                    terminal: false,
                },
                window,
                cx,
            ),
            Kind::Text => self.command(Action::Edit { path, line, column }, window, cx),
            kind if kind.preview() && Kind::of(&path).preview() => {
                if peer.local {
                    cx.open_with_system(std::path::Path::new(&path));
                } else {
                    let bytes = entry.size;
                    let question = (bytes > ASK_BYTES).then(|| {
                        format!(
                            "Download {} ({}) from {}?",
                            entry.name,
                            size(entry.size),
                            peer.address
                        )
                    });
                    self.confirm(question, "Download", window, cx, move |this, window, cx| {
                        this.run(window, cx, move |progress| {
                            Ok(Outcome::Preview(file_ops::preview(
                                &peer, path, bytes, progress,
                            )?))
                        });
                    });
                }
            }
            _ => {
                self.confirm(
                    Some(format!("No preview for {}. Open as text?", entry.name)),
                    "Open in Neovim",
                    window,
                    cx,
                    move |this, window, cx| {
                        this.command(Action::Edit { path, line, column }, window, cx);
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_discards_a_download_waiting_to_open() {
        let progress = Progress::default();
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_owned();
        progress.cancelled.store(true, Ordering::Relaxed);
        assert!(Outcome::Preview(file).finish(&progress).is_err());
        assert!(!path.exists());
        assert!(Outcome::Complete(String::new()).finish(&progress).is_ok());
    }
}

//! A transfer belongs to the viewing client. Closing a Files tab or changing
//! the visible checkout must not interrupt an accepted copy.
use crate::file_ops::{self, Input, Peer, Plan, Progress};
use crate::style;
use deck_protocol::files::ASK_BYTES;
use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, popover::Popover, v_flex};
use gpui_kit::{
    Anchor, App, Context, Global, IntoElement, ParentElement as _, Render, Styled as _, Window,
    div, px, relative,
};
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

#[cfg(windows)]
mod windows;

#[derive(Default)]
struct Previews(Vec<tempfile::NamedTempFile>);
impl Global for Previews {}

#[derive(Default)]
struct Transfers(Vec<Transfer>);
impl Global for Transfers {}

struct Transfer {
    description: Description,
    progress: Arc<Progress>,
    bytes: Option<u64>,
    result: Option<anyhow::Result<()>>,
}

#[derive(Clone)]
struct Description {
    name: String,
    from: String,
    to: Option<String>,
}

impl Description {
    fn action(&self) -> &'static str {
        if self.to.is_some() {
            "File copy"
        } else {
            "Download"
        }
    }
    fn details(&self) -> impl IntoElement {
        let mut rows = v_flex().gap_1().text_sm().text_color(style::foreground());
        for (title, value) in [("From", Some(&self.from)), ("To", self.to.as_ref())] {
            if let Some(value) = value {
                rows = rows.child(
                    h_flex()
                        .items_start()
                        .gap_2()
                        .child(div().w(px(38.)).text_color(style::muted()).child(title))
                        .child(div().flex_1().min_w_0().child(value.clone())),
                );
            }
        }
        rows
    }
}

impl Transfer {
    fn percent(&self) -> Option<u8> {
        let total = self.bytes?;
        let done = self.progress.bytes.load(Ordering::Relaxed);
        // A successful Finish publishes the file. Bytes alone cannot signal success.
        let value = u128::from(done) * 100 / u128::from(total.max(1));
        u8::try_from(value.min(99)).ok()
    }

    fn status(&self) -> String {
        match &self.result {
            Some(Ok(())) => "complete".into(),
            Some(Err(_)) if self.cancelled() => "cancelled".into(),
            Some(Err(_)) => "failed".into(),
            None if self.cancelled() => "cancelling".into(),
            None => self
                .percent()
                .map_or_else(|| "preparing".into(), |n| format!("{n}%")),
        }
    }

    fn cancelled(&self) -> bool {
        // A request to cancel cannot settle the outcome of an in-flight
        // Finish. Keep a lost reply or other failure visible until dismissed.
        match &self.result {
            Some(Err(error)) => error.is::<file_ops::Cancelled>(),
            Some(Ok(())) => false,
            None => self.progress.cancelled.load(Ordering::Relaxed),
        }
    }
}

fn remove(progress: &Arc<Progress>, cx: &mut App) {
    cx.global_mut::<Transfers>()
        .0
        .retain(|item| !Arc::ptr_eq(progress, &item.progress));
}

fn begin(description: Description, bytes: Option<u64>, cx: &mut App) -> Arc<Progress> {
    let progress = Arc::new(Progress::default());
    cx.default_global::<Transfers>().0.push(Transfer {
        progress: progress.clone(),
        description,
        bytes,
        result: None,
    });
    progress
}

fn finish(progress: Arc<Progress>, result: anyhow::Result<()>, cx: &mut App) {
    let Some(item) = cx
        .global_mut::<Transfers>()
        .0
        .iter_mut()
        .find(|item| Arc::ptr_eq(&item.progress, &progress))
    else {
        return;
    };
    item.result = Some(result);
    if let Some(Err(error)) = &item.result
        && !item.cancelled()
    {
        tracing::warn!(error = format!("{error:#}"), "file transfer failed");
        return;
    }
    cx.spawn(async move |cx| {
        cx.background_executor().timer(Duration::from_secs(6)).await;
        cx.update(|cx| remove(&progress, cx));
    })
    .detach();
}

pub(crate) fn copy(
    input: Input,
    destination: Peer,
    folder: Option<(deck_protocol::SurfaceId, String)>,
    window: &Window,
    cx: &mut App,
    complete: impl FnOnce(Vec<String>, &mut App) -> anyhow::Result<()> + 'static,
) {
    let from = match &input {
        Input::Files(selection) => format!("{}  {}", selection.peer.machine, selection.directory),
        Input::Desktop(_) => input.target().name(),
    };
    let to = folder.as_ref().map_or_else(
        || format!("{}  Temporary folder", destination.machine),
        |(_, directory)| format!("{}  {directory}", destination.machine),
    );
    let description = Description {
        name: input.label(),
        from,
        to: Some(to),
    };
    let progress = begin(description.clone(), None, cx);
    let target = window.window_handle();
    cx.spawn(async move |cx| {
        let worker = progress.clone();
        let result = cx
            .background_executor()
            .spawn(async move { Plan::build(input, &destination, folder, &worker) })
            .await;
        cx.update(|cx| {
            let plan = match result.and_then(|plan| {
                progress.check()?;
                Ok(plan)
            }) {
                Ok(plan) => plan,
                Err(error) => return finish(progress, Err(error), cx),
            };
            remove(&progress, cx);
            let bytes = plan.bytes;
            let paths = plan.temporary_paths.clone();
            let complete = move |cx: &mut App| complete(paths, cx);
            let conflicts = plan.conflicts.iter().cloned().collect::<Vec<_>>();
            let run = move |progress: &Progress| {
                plan.run(progress)?;
                Ok(None)
            };
            if needs_confirmation(bytes, &conflicts) {
                let _closed = target.update(cx, |_, window, cx| {
                    ask(description, bytes, conflicts, run, complete, window, cx);
                });
            } else {
                start(description, bytes, run, complete, cx);
            }
        });
    })
    .detach();
}

fn needs_confirmation(bytes: u64, conflicts: &[String]) -> bool {
    bytes > ASK_BYTES || !conflicts.is_empty()
}

fn open_document(path: &std::path::Path, cx: &mut App) {
    #[cfg(windows)]
    if path
        .to_str()
        .is_some_and(deck_protocol::files::Kind::is_html)
    {
        let path = path.to_owned();
        cx.spawn(async move |cx| {
            let result = cx
                .background_executor()
                .spawn(async move { windows::open_html(&path) })
                .await;
            if let Err(error) = result {
                cx.update(|cx| crate::show_error("Cannot open browser", &error, cx));
            }
        })
        .detach();
        return;
    }
    cx.open_with_system(path);
}

pub(crate) fn open_media(
    target: crate::workspace::Target,
    path: String,
    name: String,
    bytes: u64,
    window: &mut Window,
    cx: &mut App,
) {
    if matches!(target, crate::workspace::Target::Local) {
        open_document(std::path::Path::new(&path), cx);
        return;
    }
    let description = Description {
        name,
        from: format!("{}  {path}", target.name()),
        to: None,
    };
    let run =
        move |progress: &Progress| file_ops::preview(&target, path, bytes, progress).map(Some);
    if needs_confirmation(bytes, &[]) {
        ask(description, bytes, Vec::new(), run, |_| Ok(()), window, cx);
    } else {
        start(description, bytes, run, |_| Ok(()), cx);
    }
}

type Download = anyhow::Result<Option<tempfile::NamedTempFile>>;

fn ask(
    description: Description,
    bytes: u64,
    conflicts: Vec<String>,
    run: impl FnOnce(&Progress) -> Download + Send + 'static,
    complete: impl FnOnce(&mut App) -> anyhow::Result<()> + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let single_replacement = conflicts.len() == 1 && conflicts[0] == description.name;
    let (title, action) = if single_replacement {
        ("Replace existing file?", "Replace")
    } else if !conflicts.is_empty() {
        ("Replace existing files?", "Replace")
    } else if description.to.is_some() {
        ("Copy to destination?", "Copy")
    } else {
        ("Download and open?", "Download")
    };
    let content = description.clone();
    style::confirm(
        title,
        action,
        move || {
            v_flex()
                .gap_3()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(content.name.clone()))
                        .child(
                            div()
                                .text_color(style::muted())
                                .child(file_ops::size(bytes)),
                        ),
                )
                .child(content.details())
                .children((!single_replacement && !conflicts.is_empty()).then(|| {
                    let mut text = format!(
                        "Will replace {}",
                        conflicts
                            .iter()
                            .take(5)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    if conflicts.len() > 5 {
                        use std::fmt::Write as _;
                        write!(text, " and {} more", conflicts.len() - 5)
                            .expect("String writes cannot fail");
                    }
                    div().text_color(style::error()).child(text)
                }))
        },
        window,
        cx,
        move |_, cx| start(description, bytes, run, complete, cx),
    );
}

// A cancel can arrive after the worker flushes the file but before
// the UI opens it. A completed copy has already been published.
fn ready_download(file: Option<tempfile::NamedTempFile>, progress: &Progress) -> Download {
    if file.is_some() {
        progress.check()?;
    }
    Ok(file)
}

fn start(
    description: Description,
    bytes: u64,
    run: impl FnOnce(&Progress) -> Download + Send + 'static,
    complete: impl FnOnce(&mut App) -> anyhow::Result<()> + 'static,
    cx: &mut App,
) {
    let progress = begin(description, Some(bytes), cx);
    cx.spawn(async move |cx| {
        let worker = progress.clone();
        let redraw = cx.spawn({
            let progress = progress.clone();
            async move |cx| {
                let mut previous = 0;
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(120))
                        .await;
                    let current = progress.bytes.load(Ordering::Relaxed);
                    if previous != current {
                        previous = current;
                        cx.update(|cx| {
                            // Borrowing the global mutably notifies every visible status bar.
                            cx.global_mut::<Transfers>();
                        });
                    }
                }
            }
        });
        let result = cx
            .background_executor()
            .spawn(async move { run(&worker) })
            .await;
        drop(redraw);
        cx.update(|cx| {
            let result = result.and_then(|file| {
                if let Some(file) = ready_download(file, &progress)? {
                    open_document(file.path(), cx);
                    cx.default_global::<Previews>().0.push(file);
                }
                if !progress.cancelled.load(Ordering::Relaxed) {
                    complete(cx)?;
                }
                Ok(())
            });
            finish(progress, result, cx);
        });
    })
    .detach();
}

pub(crate) fn bar(window: &mut Window, cx: &mut App) -> impl IntoElement {
    window.use_state(cx, |_, cx| {
        cx.observe_global::<Transfers>(|_, cx| cx.notify()).detach();
        Status
    })
}

struct Status;

impl Render for Status {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let Some(items) = cx.try_global::<Transfers>().map(|t| &t.0) else {
            return div();
        };
        let mut running = items.iter().filter(|item| item.result.is_none());
        let Some(item) = running.next().or_else(|| items.last()) else {
            return div();
        };
        let mut text = format!("{} {}", item.description.action(), item.status());
        let more = running.count();
        if more > 0 {
            use std::fmt::Write as _;
            write!(text, " +{more}").expect("String writes cannot fail");
        }
        div().bg(style::hover()).flex().justify_end().child(
            Popover::new("transfers")
                .anchor(Anchor::BottomRight)
                .trigger(
                    style::quiet("tasks")
                        .label(text)
                        .icon(IconName::ChevronUp)
                        .tooltip("File transfers"),
                )
                .content(|_, window, cx| {
                    let mut rows = v_flex().gap_3().text_sm().text_color(style::foreground());
                    for (index, item) in cx.global::<Transfers>().0.iter().enumerate().rev() {
                        let progress = item.progress.clone();
                        let active = item.result.is_none();
                        let mut row = v_flex().gap_1().child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(item.description.name.clone()),
                                )
                                .child(item.status())
                                .child(
                                    style::icon_button(
                                        cx,
                                        ("transfer", index),
                                        IconName::X,
                                        if active { "Cancel transfer" } else { "Dismiss" },
                                    )
                                    .on_click(
                                        move |_, _, cx| {
                                            if active {
                                                progress.cancelled.store(true, Ordering::Relaxed);
                                                cx.global_mut::<Transfers>();
                                            } else {
                                                remove(&progress, cx);
                                            }
                                        },
                                    ),
                                ),
                        );
                        if active && let Some(percent) = item.percent() {
                            row = row.child(
                                div().h(px(3.)).bg(style::border()).child(
                                    div()
                                        .h_full()
                                        .w(relative(f32::from(percent) / 100.))
                                        .bg(style::accent()),
                                ),
                            );
                        }
                        row = row.child(item.description.details());
                        if let Some(Err(error)) = &item.result
                            && !item.cancelled()
                        {
                            row = row.child(
                                div().text_color(style::error()).child(format!("{error:#}")),
                            );
                        }
                        rows = rows.child(row);
                    }
                    let width = (window.viewport_size().width - px(64.)).min(px(420.));
                    let height = window.viewport_size().height * 0.6;
                    div()
                        .w(width)
                        .child(style::capped("transfer-list", height, rows, window, cx))
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_discards_a_download_waiting_to_open() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_owned();
        let progress = Progress::default();
        progress.cancelled.store(true, Ordering::Relaxed);
        assert!(ready_download(Some(file), &progress).is_err());
        assert!(!path.exists());
        assert!(ready_download(None, &progress).is_ok());
    }

    #[test]
    fn confirm_large_transfers_and_every_replacement() {
        let limit = 100 * 1024 * 1024;
        assert!(!needs_confirmation(limit, &[]));
        assert!(needs_confirmation(limit + 1, &[]));
        assert!(needs_confirmation(1, &["report.html".into()]));
    }

    #[test]
    fn progress_waits_for_publication_and_honours_a_completed_copy() {
        let mut item = Transfer {
            description: Description {
                name: "song.wav".into(),
                from: "mac".into(),
                to: Some("linux".into()),
            },
            progress: Arc::default(),
            bytes: None,
            result: None,
        };
        assert_eq!(item.status(), "preparing");
        item.bytes = Some(0);
        assert_eq!(item.status(), "0%");
        item.bytes = Some(u64::MAX);
        item.progress.bytes.store(1 << 63, Ordering::Relaxed);
        assert_eq!(item.status(), "50%");
        item.progress.bytes.store(u64::MAX, Ordering::Relaxed);
        assert_eq!(item.status(), "99%");
        item.progress.cancelled.store(true, Ordering::Relaxed);
        assert_eq!(item.status(), "cancelling");
        item.result = Some(item.progress.check());
        assert_eq!(item.status(), "cancelled");
        item.result = Some(Err(anyhow::anyhow!("Lost the reply to Finish")));
        assert_eq!(item.status(), "failed");
        item.result = Some(Ok(()));
        assert_eq!(item.status(), "complete");
    }
}

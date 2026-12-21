//! Agent CLI updates across every paired machine: one shared poll, the title
//! bar button that appears when there is something to do, and the window
//! that lists it and starts it. The hosts do the work and keep doing it
//! after this client closes.
use crate::{assets, reading, style};
use deck_protocol::{
    SurfaceIcon,
    control::{Command, Directory, Link, Machine, Reply},
    live::Provider,
    upgrade::{Hold, Report, Request, Stage, Tool},
};
use gpui_kit::assets::IconName;
use gpui_kit::base::SelectableText;
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _, WindowExt as _, button::Button, h_flex, v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Global, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Styled as _, Subscription, Task, Window, div,
    prelude::FluentBuilder as _,
};
use std::time::Duration;

gpui_kit::actions!(deck, [OpenUpdates]);

/// A release every few days needs no fast poll.
const POLL: Duration = Duration::from_secs(60);
/// While machines update, or someone is looking.
const ACTIVE: Duration = Duration::from_secs(2);
/// While only busy sessions are left, which can take hours. It decides how
/// long the button outlasts the last restart.
const WAITING: Duration = Duration::from_secs(15);

#[derive(PartialEq)]
struct Row {
    key: String,
    name: String,
    report: Result<Report, String>,
}

#[derive(Default)]
pub(crate) struct Updates {
    rows: Vec<Row>,
    /// Why this machine's host could not be asked at all.
    error: Option<String>,
    poll: Option<Task<()>>,
    /// The machines' last requests are in flight.
    sending: bool,
    open: bool,
}

struct Shared(Entity<Updates>);
impl Global for Shared {}

/// What the title bar button says, most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Notice {
    Working,
    Available,
    Waiting,
}

/// Starts the poll, which runs until the client exits.
pub(crate) fn register(cx: &mut App) {
    shared(cx).update(cx, |updates, cx| updates.send(None, cx));
    // For the menu entry on desktops that draw their own title bar.
    cx.on_action(|_: &OpenUpdates, cx| {
        if let Some(window) = cx.active_window()
            && let Err(error) = window.update(cx, |_, window, cx| open(window, cx))
        {
            tracing::warn!(%error, "opening agent updates");
        }
    });
}

/// The client's one list. Observe it to redraw when it changes.
pub(crate) fn shared(cx: &mut App) -> Entity<Updates> {
    if let Some(shared) = cx.try_global::<Shared>() {
        return shared.0.clone();
    }
    let updates = cx.new(|_| Updates::default());
    cx.set_global(Shared(updates.clone()));
    updates
}

impl Updates {
    fn reports(&self) -> impl Iterator<Item = &Report> {
        self.rows.iter().filter_map(|row| row.report.as_ref().ok())
    }

    fn notice(&self) -> Option<Notice> {
        let any = |stage| self.reports().any(|report| report.stage == stage);
        if any(Stage::Updating) {
            Some(Notice::Working)
        } else if self.reports().any(actionable) {
            Some(Notice::Available)
        } else if any(Stage::Restarting) {
            Some(Notice::Waiting)
        } else {
            None
        }
    }

    fn wait(&self) -> Duration {
        let any = |stage| self.reports().any(|report| report.stage == stage);
        if self.open || any(Stage::Checking) || any(Stage::Updating) {
            ACTIVE
        } else if any(Stage::Restarting) {
            WAITING
        } else {
            POLL
        }
    }

    /// Asks every machine, then keeps polling. Replacing the task drops the
    /// wait before the next poll, so a request shows its effect at once.
    fn send(&mut self, request: Option<Request>, cx: &mut Context<'_, Self>) {
        self.sending = request.is_some();
        cx.notify();
        let mut request = request;
        self.poll = Some(cx.spawn(async move |this, cx| {
            loop {
                let sent = request.take().unwrap_or(Request::Read);
                let found = cx
                    .background_executor()
                    .spawn(async move { ask(sent) })
                    .await;
                let Ok(wait) = this.update(cx, |this, cx| {
                    // Every window observes this: redraw only for news.
                    let mut changed = std::mem::take(&mut this.sending);
                    let error = match found {
                        Ok(rows) => {
                            changed |= this.rows != rows;
                            this.rows = rows;
                            None
                        }
                        Err(error) => Some(format!("{error:#}")),
                    };
                    if this.error != error {
                        if let Some(error) = &error {
                            tracing::warn!("reading agent updates: {error}");
                        }
                        this.error = error;
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                    this.wait()
                }) else {
                    return;
                };
                cx.background_executor().timer(wait).await;
            }
        }));
    }
}

/// Something `Request::Update` would change that is not already under way.
fn actionable(report: &Report) -> bool {
    match report.stage {
        Stage::Updating | Stage::Restarting => false,
        Stage::Idle | Stage::Checking => {
            report.tools.iter().any(Tool::outdated)
                || report
                    .sessions
                    .iter()
                    .any(|session| session.hold.as_ref().is_none_or(Hold::temporary))
        }
    }
}

/// Every machine at once, so one that is slow to answer delays only itself.
fn ask(request: Request) -> anyhow::Result<Vec<Row>> {
    let directory = Link::local()?.directory()?;
    let machines = std::iter::once((&directory.local, true)).chain(
        directory
            .peers
            .iter()
            .map(|peer| (&peer.machine, peer.online)),
    );
    Ok(std::thread::scope(|scope| {
        let threads: Vec<_> = machines
            .map(|(machine, online)| {
                let directory = &directory;
                let thread = online.then(|| {
                    std::thread::Builder::new()
                        .name("agent-updates".into())
                        .spawn_scoped(scope, move || call(directory, machine, request))
                });
                (machine, thread)
            })
            .collect();
        threads
            .into_iter()
            .map(|(machine, thread)| Row {
                key: machine.key.clone(),
                name: machine.name.clone(),
                report: match thread {
                    None => Err("Offline".into()),
                    Some(thread) => thread
                        .map_err(anyhow::Error::from)
                        .and_then(|thread| {
                            thread
                                .join()
                                .map_err(|_| anyhow::anyhow!("request stopped unexpectedly"))?
                        })
                        .map_err(|error| format!("{error:#}")),
                },
            })
            .collect()
    }))
}

fn call(directory: &Directory, machine: &Machine, request: Request) -> anyhow::Result<Report> {
    match Link::target(directory, &machine.key)?.call(Command::Upgrade(request))? {
        Reply::Upgrade(report) => Ok(*report),
        _ => anyhow::bail!("unexpected reply about agent updates"),
    }
}

/// The title bar button, or nothing when every agent is current.
pub(crate) fn button(cx: &mut App) -> Option<Button> {
    let notice = shared(cx).read(cx).notice()?;
    let (color, label) = match notice {
        Notice::Available => (style::tone(214), "Agent updates available"),
        Notice::Working => (style::accent(), "Updating agents"),
        Notice::Waiting => (
            style::accent(),
            "Busy agent sessions restart when they finish",
        ),
    };
    Some(
        style::icon_action(cx, "agent-updates")
            .icon(Icon::new(IconName::CircleArrowUp).text_color(color))
            .tooltip(label)
            .accessibility_label(label)
            .on_click(|_, window, cx| open(window, cx)),
    )
}

pub(crate) fn open(window: &mut Window, cx: &mut App) {
    let updates = shared(cx);
    updates.update(cx, |updates, cx| {
        updates.open = true;
        updates.send(None, cx);
    });
    let view = cx.new(|cx| Panel {
        updates: updates.clone(),
        _redraw: cx.observe(&updates, |_, _, cx| cx.notify()),
        _closed: cx.on_release(|this: &mut Panel, cx| {
            this.updates.update(cx, |updates, _| updates.open = false);
        }),
    });
    style::dialog(
        "Agent updates",
        move || view.clone(),
        gpui_kit::px(0.),
        window,
        cx,
        move |cx| footer(&updates, cx),
    );
}

fn footer(updates: &Entity<Updates>, cx: &App) -> gpui_kit::Div {
    let state = updates.read(cx);
    let (notice, sending) = (state.notice(), state.sending);
    let request = |request| {
        let updates = updates.clone();
        move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
            updates.update(cx, |updates, cx| updates.send(Some(request), cx));
        }
    };
    let clis = state
        .reports()
        .any(|report| report.tools.iter().any(Tool::outdated));
    let row = h_flex().justify_end().gap_2().child(
        style::quiet("close-updates")
            .label("Close")
            .on_click(|_, window, cx| window.close_dialog(cx)),
    );
    match notice {
        Some(Notice::Available) => row.child(
            style::primary("update-agents", cx)
                .label(if clis { "Update" } else { "Restart sessions" })
                .disabled(sending)
                .on_click(request(Request::Update)),
        ),
        Some(Notice::Waiting | Notice::Working) => row.child(
            style::quiet("stop-restarts")
                .label("Stop restarting")
                .disabled(sending)
                .on_click(request(Request::Cancel)),
        ),
        None => row.child(
            style::quiet("check-updates")
                .label("Check now")
                .disabled(sending)
                .on_click(request(Request::Check)),
        ),
    }
}

struct Panel {
    updates: Entity<Updates>,
    _redraw: Subscription,
    _closed: Subscription,
}

impl Render for Panel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let state = self.updates.read(cx);
        let summary = match state.notice() {
            Some(Notice::Available) => {
                "Idle sessions restart and resume their conversation. Busy ones restart when they finish."
            }
            Some(Notice::Working) => "Updating. You can close this window.",
            Some(Notice::Waiting) => {
                "Sessions restart as each finishes. You can close this window."
            }
            None if state.rows.is_empty() => "Checking machines...",
            None if state.reports().any(|report| !report.sessions.is_empty()) => {
                "Restart these sessions from their tabs."
            }
            None => "Every agent is up to date.",
        };
        v_flex()
            .gap_4()
            .child(div().text_color(style::muted()).child(summary))
            .children(
                state
                    .error
                    .as_ref()
                    .map(|error| reason("updates-error".into(), error)),
            )
            .children(state.rows.iter().map(machine))
    }
}

fn machine(row: &Row) -> impl IntoElement + use<> {
    let body = match &row.report {
        Err(error) => v_flex().child(reason(format!("unreachable-{}", row.key), error)),
        Ok(report) => v_flex()
            .gap_1()
            .children(report.tools.iter().map(|item| tool(row, item, report)))
            .when(!report.sessions.is_empty(), |body| {
                body.child(
                    div()
                        .pt_1()
                        .text_color(style::muted())
                        .child("Older sessions"),
                )
            })
            .children(
                report
                    .sessions
                    .iter()
                    .map(|item| session(row, item, report)),
            )
            .when(
                report.tools.is_empty() && report.stage != Stage::Checking,
                |body| {
                    body.child(
                        div()
                            .text_color(style::muted())
                            .child("No agents checked yet"),
                    )
                },
            ),
    };
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .gap_2()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child(row.name.clone())
                .when(
                    matches!(&row.report, Ok(report) if report.restarted > 0),
                    |line| {
                        let count = row.report.as_ref().map_or(0, |report| report.restarted);
                        line.child(
                            div()
                                .font_weight(gpui_kit::FontWeight::NORMAL)
                                .text_color(style::muted())
                                .child(format!("{count} restarted")),
                        )
                    },
                ),
        )
        .child(body)
}

fn icon(provider: Provider) -> Icon {
    let icon = match provider {
        Provider::Claude => SurfaceIcon::ClaudeCode,
        Provider::Codex => SurfaceIcon::Codex,
    };
    Icon::default()
        .path(assets::icon_path(icon))
        .text_color(assets::icon_color(icon))
        .small()
}

fn tool(row: &Row, tool: &Tool, report: &Report) -> impl IntoElement + use<> {
    let name = match tool.provider {
        Provider::Claude => "Claude Code",
        Provider::Codex => "Codex",
    };
    let installed = tool.installed.clone().unwrap_or_default();
    let (versions, state) = if tool.outdated() {
        (
            format!("{installed} to {}", tool.latest.clone().unwrap_or_default()),
            match (report.stage, &tool.error) {
                (Stage::Updating, _) => "Updating",
                (_, Some(_)) => "Failed",
                _ => "Update available",
            },
        )
    } else if tool.error.is_some() {
        (installed, "Check failed")
    } else {
        (installed, "Up to date")
    };
    v_flex()
        .child(line(
            icon(tool.provider),
            div().child(name).into_any_element(),
            Some(versions),
            state,
            tool.outdated(),
        ))
        .children(
            tool.error
                .as_ref()
                .map(|error| reason(format!("error-{name}-{}", row.key), error)),
        )
}

fn session(
    row: &Row,
    item: &deck_protocol::upgrade::Outdated,
    report: &Report,
) -> impl IntoElement + use<> {
    let waiting = report.stage == Stage::Restarting;
    let state = match &item.hold {
        None if waiting => "Restarting",
        None => "Ready to restart",
        Some(Hold::Working) => "Working",
        Some(Hold::Question) => "Waiting for you",
        Some(Hold::Background) => "Running in background",
        Some(Hold::Unknown) => "Restart it yourself",
        Some(Hold::Failed(_)) => "Failed",
    };
    let detail = match &item.hold {
        Some(Hold::Failed(error)) => Some(error.as_str()),
        Some(Hold::Unknown) => Some(
            "This session is too old to say whether something still runs in the background. Right-click its tab and choose Restart session.",
        ),
        _ => None,
    };
    let title = assets::tab_title(
        match item.provider {
            Provider::Claude => SurfaceIcon::ClaudeCode,
            Provider::Codex => SurfaceIcon::Codex,
        },
        item.id,
        &item.title,
    );
    v_flex()
        .child(line(
            icon(item.provider),
            div().min_w_0().truncate().child(title).into_any_element(),
            None,
            state,
            false,
        ))
        .children(detail.map(|text| reason(format!("session-{}-{}", item.id.0, row.key), text)))
}

/// One column layout for CLIs and sessions: icon, name, version, state.
fn line(
    icon: Icon,
    name: gpui_kit::AnyElement,
    version: Option<String>,
    state: &'static str,
    highlight: bool,
) -> gpui_kit::Div {
    h_flex()
        .gap_2()
        .child(icon.flex_none())
        .child(h_flex().flex_1().min_w_0().child(name))
        .children(
            version.map(|version| div().flex_none().text_color(style::muted()).child(version)),
        )
        .child(
            div()
                .flex_none()
                .text_color(if highlight {
                    style::tone(214)
                } else {
                    style::muted()
                })
                .child(state),
        )
}

/// Diagnostics people may want to paste elsewhere.
fn reason(id: String, text: &str) -> gpui_kit::AnyElement {
    let lines = SelectableText::new(
        gpui_kit::SharedString::from(format!("{id}-text")),
        text.to_owned(),
    );
    reading::copyable(
        div()
            .id(gpui_kit::SharedString::from(id))
            .pl_6()
            .text_color(style::muted())
            .child(lines),
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::{SurfaceId, upgrade::Outdated};

    fn notice(reports: Vec<Report>) -> Option<Notice> {
        let rows = reports.into_iter().map(|report| Row {
            key: String::new(),
            name: String::new(),
            report: Ok(report),
        });
        Updates {
            rows: rows.collect(),
            ..Updates::default()
        }
        .notice()
    }

    #[test]
    fn the_button_shows_only_for_something_to_do_or_under_way() {
        let tool = |latest: &str| Report {
            tools: vec![Tool {
                provider: Provider::Codex,
                installed: Some("0.179.0".into()),
                latest: Some(latest.into()),
                error: Some("offline".into()),
            }],
            ..Report::default()
        };
        let session = |hold, stage| Report {
            sessions: vec![Outdated {
                id: SurfaceId(1),
                title: "Build".into(),
                provider: Provider::Codex,
                version: None,
                hold,
            }],
            stage,
            ..Report::default()
        };
        assert_eq!(notice(vec![Report::default(), tool("0.179.0")]), None);
        assert_eq!(notice(vec![tool("0.180.0")]), Some(Notice::Available));
        // Only its own tab can restart these, so the button can't help.
        for hold in [Hold::Unknown, Hold::Failed("stopped".into())] {
            assert_eq!(notice(vec![session(Some(hold), Stage::Idle)]), None);
        }
        assert_eq!(
            notice(vec![session(Some(Hold::Working), Stage::Idle)]),
            Some(Notice::Available)
        );
        let waiting = || session(Some(Hold::Working), Stage::Restarting);
        assert_eq!(notice(vec![waiting()]), Some(Notice::Waiting));
        // One machine under way must not hide what another still offers.
        assert_eq!(
            notice(vec![waiting(), tool("0.180.0")]),
            Some(Notice::Available)
        );
    }
}

//! Status-tray indicators for what a conversation runs beside its turn:
//! sub-agents and background commands from the agent's own status, Deck
//! jobs the session started on any machine, and how full its context is.
use super::{Command, Conversation, style, usage};
use crate::{
    home::search::reader::elapsed,
    session_jobs::{MachineJob, command_title},
};
use deck_protocol::{
    SurfaceKind,
    control::JobOrigin,
    live::{Status, Work},
};
use gpui_kit::{
    Anchor, AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _,
    assets::IconName,
    component::{h_flex, popover::Popover, tooltip::Tooltip, v_flex},
    div,
    prelude::FluentBuilder as _,
    px,
};

/// Lists can hold dozens of entries; past this they scroll.
const POPUP_HEIGHT: gpui_kit::Pixels = px(360.);

pub(super) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// How long work has run, or ran. Unknown when the owner only saw it in
/// replayed history.
fn duration(started: Option<u64>, finished: Option<u64>, running: bool) -> Option<String> {
    let started = started?;
    let end = if running { now() } else { finished? };
    Some(elapsed(end.saturating_sub(started)))
}

/// Running work first, then the most recent, so the popup reads top-down
/// from what needs attention.
fn recency(work: &Work) -> (bool, std::cmp::Reverse<u64>) {
    (
        !work.running,
        std::cmp::Reverse(work.finished.or(work.started).unwrap_or_default()),
    )
}

fn ordered(work: &[Work]) -> Vec<&Work> {
    let mut rows: Vec<&Work> = work.iter().collect();
    rows.sort_by_key(|work| recency(work));
    rows
}

/// One row of the background popup: an agent's own command or a Deck job.
struct Background {
    work: Work,
    /// The machine a Deck job runs on, when it is not the session's.
    machine: Option<String>,
    /// How a Deck job ended, when that is not plain success.
    outcome: Option<String>,
    /// What a Deck job runs, which its title may not say.
    command: Option<String>,
}

/// Agent commands and Deck jobs in one list, by the same order, so a job
/// on another machine sits among the commands it ran beside.
fn background(commands: &[Work], jobs: &[MachineJob], host: &str) -> Vec<Background> {
    let mut rows: Vec<Background> = commands
        .iter()
        .map(|work| Background {
            work: Work {
                title: command_title(work).to_owned(),
                ..work.clone()
            },
            machine: None,
            outcome: None,
            command: None,
        })
        .chain(jobs.iter().map(|entry| {
            let job = &entry.job;
            let running = job.state == "running";
            Background {
                work: Work {
                    id: job.id.clone(),
                    title: job.title(),
                    running,
                    started: Some(job.started),
                    finished: job.finished,
                },
                // Remote means anywhere but the session's machine, which
                // need not be the one this client runs on.
                machine: (entry.key != host).then(|| entry.machine.clone()),
                outcome: (!running && job.state != "succeeded").then(|| job.state.clone()),
                command: Some(job.command()),
            }
        }))
        .collect();
    rows.sort_by_key(|row| recency(&row.work));
    rows
}

/// Filled green while running, an outline once finished.
fn lit(shape: gpui_kit::Div, running: bool) -> gpui_kit::Div {
    if running {
        shape.bg(active())
    } else {
        shape.border_1().border_color(style::muted())
    }
}

fn state_dot(running: bool) -> impl IntoElement {
    lit(div().size(px(7.)).flex_none().rounded_full(), running)
}

fn active() -> gpui_kit::Hsla {
    style::tone(2)
}

/// What a row is, lit while it runs: a terminal for a command on the
/// session's machine, the network for a job on another one.
fn state_icon(icon: IconName, running: bool) -> impl IntoElement {
    div()
        .flex_none()
        .text_color(if running { active() } else { style::muted() })
        .child(icon)
}

/// The time sits at the far right, so durations line up down the list;
/// a machine name goes just before it.
fn row(
    marker: impl IntoElement,
    title: String,
    machine: Option<String>,
    detail: Option<String>,
) -> gpui_kit::Div {
    h_flex()
        .w_full()
        .gap_2()
        .px_1()
        .py_0p5()
        .rounded_md()
        .child(marker)
        .child(div().flex_1().min_w_0().truncate().child(title))
        .children(machine.map(|machine| {
            div()
                .flex_none()
                .text_xs()
                .text_color(style::muted())
                .child(machine)
        }))
        .children(detail.map(|detail| div().flex_none().text_color(style::muted()).child(detail)))
}

/// Names the work that has run longest. Its time is in whole minutes, since
/// a wait can last hours and each change redraws the conversation.
fn waiting_label(commands: &[Work], jobs: &[MachineJob], now: u64) -> Option<String> {
    let commands = commands.iter().filter(|work| work.awaited());
    let jobs = jobs.iter().filter(|entry| entry.job.awaited());
    let mut work: Vec<(u64, String)> = commands
        .map(|work| (work.started.unwrap_or(now), command_title(work).to_owned()))
        .chain(jobs.map(|entry| (entry.job.started, entry.job.title())))
        .collect();
    work.sort();
    let (started, title) = work.first()?;
    let mut label = format!("Waiting for: {title}");
    if work.len() > 1 {
        label = format!("{label} and {} more", work.len() - 1);
    }
    let minutes = now.saturating_sub(*started) / 60;
    Some(match minutes {
        0 => label,
        1..60 => format!("{label} · {minutes}m"),
        _ => format!("{label} · {}h {}m", minutes / 60, minutes % 60),
    })
}

impl Conversation {
    fn started_jobs(&self, cx: &Context<'_, Self>) -> Vec<MachineJob> {
        self.session_jobs.read(cx).started_by(&JobOrigin {
            machine: self.peer.machine.clone(),
            session: self.surface,
        })
    }

    /// The background work an idle agent waits for.
    pub(super) fn awaited(&self, cx: &Context<'_, Self>) -> Option<String> {
        if !super::idle(self.viewer.state()) {
            return None;
        }
        let status = self.viewer.status();
        let commands = status.map_or(&[][..], |status| &status.commands[..]);
        waiting_label(commands, &self.started_jobs(cx), now())
    }

    /// Indicators for the tray, left of the plan quota pies.
    pub(super) fn activity_buttons(&self, cx: &Context<'_, Self>) -> Vec<AnyElement> {
        let status = self.viewer.status();
        let mut buttons = Vec::new();
        if let Some(status) = status.filter(|status| !status.subagents.is_empty()) {
            buttons.push(Self::subagent_button(status, cx).into_any_element());
        }
        let commands = status.map_or(&[][..], |status| &status.commands[..]);
        let jobs = self.started_jobs(cx);
        if !commands.is_empty() || !jobs.is_empty() {
            let unreachable = self.session_jobs.read(cx).unreachable().join("; ");
            buttons.push(
                self.jobs_button(commands, &jobs, &unreachable, cx)
                    .into_any_element(),
            );
        }
        if let Some(context) = status.and_then(|status| status.context) {
            let percent = context.percent();
            let tooltip = format!(
                "{percent}% of context used ({} of {} tokens)",
                thousands(context.used),
                thousands(context.window)
            );
            buttons.push(
                style::icon_action(cx, "context")
                    // Anukari violet: informative, not alarming at any level.
                    .child(usage::pie(percent, gpui_kit::rgb(0x0082_35de).into()))
                    .accessibility_label(tooltip.clone())
                    .tooltip(tooltip)
                    .into_any_element(),
            );
        }
        buttons
    }

    fn subagent_button(status: &Status, cx: &Context<'_, Self>) -> Popover {
        let running = status.subagents.iter().filter(|work| work.running).count();
        let total = status.subagents.len();
        let label = if running > 0 {
            format!(
                "{running} sub-agent{} running",
                if running == 1 { "" } else { "s" }
            )
        } else {
            format!(
                "{total} finished sub-agent{}",
                if total == 1 { "" } else { "s" }
            )
        };
        let badge = lit(
            div()
                .size(px(16.))
                .flex_none()
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs(),
            running > 0,
        )
        .text_color(if running > 0 {
            style::background()
        } else {
            style::muted()
        })
        .child(if running > 0 { running } else { total }.to_string());
        let subagents = status.subagents.clone();
        let weak = cx.weak_entity();
        Popover::new("subagents")
            // The tray sits at the bottom of the tab: open upward.
            .anchor(Anchor::BottomLeft)
            .trigger(
                style::icon_action(cx, "subagents-trigger")
                    .child(badge)
                    .accessibility_label(label.clone())
                    .tooltip(label),
            )
            .content(move |_, window, cx| {
                let mut list = v_flex().w(px(340.)).gap_0p5().text_sm();
                for (index, work) in ordered(&subagents).into_iter().enumerate() {
                    let title = if work.title.is_empty() {
                        "Sub-agent".to_owned()
                    } else {
                        work.title.clone()
                    };
                    let detail = duration(work.started, work.finished, work.running);
                    let weak = weak.clone();
                    let agent = work.id.clone();
                    let name = title.clone();
                    list = list.child(
                        row(state_dot(work.running), title, None, detail)
                            .id(("subagent", index))
                            .cursor_pointer()
                            .hover(|row| row.bg(style::hover()))
                            .on_click(move |_, _, cx| {
                                let _closed = weak.update(cx, |chat, cx| {
                                    chat.open_subagent(agent.clone(), name.clone(), cx);
                                });
                            }),
                    );
                }
                // Up to 64 entries: scroll past a comfortable height.
                style::capped("subagent-list", POPUP_HEIGHT, list, window, cx).into_any_element()
            })
    }

    fn jobs_button(
        &self,
        commands: &[Work],
        jobs: &[MachineJob],
        unreachable: &str,
        cx: &Context<'_, Self>,
    ) -> Popover {
        let running = commands.iter().any(|work| work.running)
            || jobs.iter().any(|entry| entry.job.state == "running");
        let label = if running {
            "Background jobs running"
        } else {
            "No background jobs running"
        };
        let rows = background(commands, jobs, &self.peer.key);
        let error = (!unreachable.is_empty()).then(|| format!("Not reachable: {unreachable}"));
        Popover::new("background-jobs")
            .anchor(Anchor::BottomLeft)
            .trigger(
                style::icon_action(cx, "jobs-trigger")
                    .child(
                        div()
                            .text_color(if running { active() } else { style::muted() })
                            .child(IconName::SquareTerminal),
                    )
                    .accessibility_label(label)
                    .tooltip(label),
            )
            .content(move |_, window, cx| {
                let mut list = v_flex().w(px(380.)).gap_0p5().text_sm();
                for (index, line) in rows.iter().enumerate() {
                    let work = &line.work;
                    let time = duration(work.started, work.finished, work.running);
                    let detail = match (&line.outcome, time) {
                        (Some(outcome), Some(time)) => Some(format!("{outcome} in {time}")),
                        (Some(outcome), None) => Some(outcome.clone()),
                        (None, time) => time,
                    };
                    let icon = if line.machine.is_some() {
                        IconName::Network
                    } else {
                        IconName::SquareTerminal
                    };
                    let hint = line.command.clone();
                    list = list.child(
                        row(
                            state_icon(icon, work.running),
                            work.title.clone(),
                            line.machine.clone(),
                            detail,
                        )
                        .id(("background-job", index))
                        .when_some(hint, |row, hint| {
                            row.tooltip(move |window, cx| {
                                Tooltip::new(hint.clone()).build(window, cx)
                            })
                        }),
                    );
                }
                if let Some(error) = &error {
                    list = list.child(
                        div()
                            .px_1()
                            .pt_1()
                            .text_xs()
                            .text_color(style::muted())
                            .child(error.clone()),
                    );
                }
                style::capped("jobs-list", POPUP_HEIGHT, list, window, cx).into_any_element()
            })
    }

    /// Opens the sub-agent read-only, as a tab beside this conversation.
    fn open_subagent(&mut self, agent: String, title: String, cx: &mut Context<'_, Self>) {
        let Some(cursor) = self.viewer.cursor() else {
            return;
        };
        let kind = SurfaceKind::Subagent {
            parent: cursor.launch.archive_key(),
            agent,
            title,
        };
        let command = match &self.project {
            Some(project) => Command::Open {
                project: project.clone(),
                kind,
            },
            None => Command::OpenGeneral(kind),
        };
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let target = crate::workspace::OpenTarget::tab(gpui_kit::Entity::entity_id(&panel).into());
        let connection = panel.read(cx).connection.clone();
        connection.update(cx, |connection, cx| {
            connection.open(command, Some(target), cx);
        });
    }
}

fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work(id: &str, running: bool, started: Option<u64>, finished: Option<u64>) -> Work {
        Work {
            id: id.into(),
            title: id.into(),
            running,
            started,
            finished,
        }
    }

    #[test]
    fn running_work_comes_first_then_the_most_recent() {
        let list = [
            work("old", false, Some(10), Some(20)),
            work("live", true, Some(5), None),
            work("recent", false, Some(30), Some(40)),
            work("replayed", false, None, None),
        ];
        let order: Vec<_> = ordered(&list).iter().map(|work| work.id.as_str()).collect();
        assert_eq!(order, ["live", "recent", "old", "replayed"]);
        assert_eq!(
            duration(Some(10), Some(95), false).as_deref(),
            Some("1m 25s")
        );
        assert_eq!(duration(None, None, false), None);
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(thousands(999), "999");
    }

    #[test]
    fn deck_jobs_mix_with_agent_commands_by_recency() {
        let job = |id: &str, key: &str, state: &str, started, finished| MachineJob {
            machine: format!("machine-{key}"),
            key: key.into(),
            job: deck_protocol::control::Job {
                service: false,
                id: id.into(),
                state: state.into(),
                started,
                finished,
                launched: false,
                invocation: None,
                origin: None,
                description: None,
                program: id.into(),
                arguments: String::new(),
                project: "deck".into(),
                exit: None,
            },
        };
        let waiting = |commands: &[Work], jobs: &[MachineJob], now| {
            waiting_label(commands, jobs, now).unwrap_or_default()
        };
        let mut server = job("web", "a", "running", 1, None);
        server.job.service = true;
        let ended = work("build", false, Some(10), Some(20));
        assert_eq!(waiting(&[ended], &[server], 100), "");
        let download = job("download", "b", "running", 100, None);
        assert_eq!(
            waiting(&[], std::slice::from_ref(&download), 159),
            "Waiting for: download"
        );
        let watch = work("watch", true, Some(200), None);
        assert_eq!(
            waiting(&[watch], &[download], 100 + 125 * 60),
            "Waiting for: download and 1 more · 2h 5m"
        );
        let commands = [
            work("server", true, Some(5), None),
            work("build", false, Some(10), Some(20)),
        ];
        let jobs = [
            job("sleep", "mac", "running", 30, None),
            job("test", "glados", "failed", 12, Some(25)),
        ];
        let rows = background(&commands, &jobs, "glados");
        let summary: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.work.title.as_str(),
                    row.machine.as_deref(),
                    row.outcome.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("sleep", Some("machine-mac"), None),
                ("server", None, None),
                ("test", None, Some("failed")),
                ("build", None, None),
            ]
        );
    }
}

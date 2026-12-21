//! Status-tray indicators for what a conversation runs beside its turn:
//! sub-agents and background commands from the agent's own status, Deck
//! jobs the session started on any machine, and how full its context is.
use super::{Command, Conversation, Reply, style, usage};
use crate::home::search::reader::elapsed;
use deck_protocol::{
    SurfaceKind,
    control::{Directory, Job, JobOrigin, Link, Machine},
    live::{Status, Work},
};
use gpui_kit::{
    Anchor, AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Task,
    assets::IconName,
    component::{h_flex, popover::Popover, v_flex},
    div, px,
};
use std::time::Duration;

/// Jobs change on a human scale; asking every machine faster buys nothing.
const JOB_POLL: Duration = Duration::from_secs(5);

/// One Deck job and the machine that runs it.
#[derive(Clone, PartialEq)]
struct Remote {
    machine: String,
    /// Whether it runs on the session's own machine, which may not be the
    /// one this client runs on.
    local: bool,
    job: Job,
}

#[derive(Default)]
pub(super) struct Activity {
    jobs: Vec<Remote>,
    poll: Option<Task<()>>,
    error: Option<String>,
}

impl Activity {
    /// Asks every paired machine for the jobs this session started. A job
    /// lives only on the machine that runs it, so no single host knows all.
    /// `host` is the key of the machine the session runs on.
    pub(super) fn refresh(
        &mut self,
        machine: &str,
        host: &str,
        surface: deck_protocol::SurfaceId,
        cx: &mut Context<'_, Conversation>,
    ) {
        if self.poll.is_some() {
            return;
        }
        let origin = JobOrigin {
            machine: machine.to_owned(),
            session: surface,
        };
        let host = host.to_owned();
        self.poll = Some(cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move { session_jobs(&origin, &host) })
                .await;
            let _closed = this.update(cx, |chat, cx| {
                let activity = &mut chat.activity;
                let (jobs, error) = match found {
                    Ok((jobs, unreachable)) => {
                        // An offline machine is ordinary; say so in the
                        // popup instead of logging on every poll.
                        let error = (!unreachable.is_empty())
                            .then(|| format!("Not reachable: {}", unreachable.join("; ")));
                        (jobs, error)
                    }
                    Err(error) => {
                        let message = format!("{error:#}");
                        if activity.error.as_ref() != Some(&message) {
                            tracing::warn!(%error, "listing session jobs");
                        }
                        // Keep the last listing beside the error.
                        (activity.jobs.clone(), Some(message))
                    }
                };
                // Most polls change nothing. The invalidation below
                // redraws once per poll anyway, which also keeps an open
                // popup's durations current; skip a second redraw here.
                if activity.jobs != jobs || activity.error != error {
                    activity.jobs = jobs;
                    activity.error = error;
                    cx.notify();
                }
            });
            cx.background_executor().timer(JOB_POLL).await;
            // Invalidate only: a hidden tab is not rendered, so it stops asking.
            let _closed = this.update(cx, |chat, cx| {
                chat.activity.poll = None;
                cx.notify();
            });
        }));
    }
}

fn session_jobs(origin: &JobOrigin, host: &str) -> anyhow::Result<(Vec<Remote>, Vec<String>)> {
    let directory: Directory = Link::local()?.directory()?;
    let machines = std::iter::once((&directory.local, true)).chain(
        directory
            .peers
            .iter()
            .map(|peer| (&peer.machine, peer.online)),
    );
    let replies = machines.map(|(machine, online)| {
        // Each tab polls every few seconds on a shared background thread.
        // A known-offline peer's stale address can hold a connect for the
        // full query timeout, so do not dial it.
        let listed = if online {
            Link::target(&directory, &machine.key)
                .and_then(|mut link| link.call(Command::SessionJobs(origin.clone())))
        } else {
            Err(anyhow::anyhow!("offline"))
        };
        (machine, listed)
    });
    gather(host, replies)
}

/// Merges each machine's reply, running jobs first, then the newest.
fn gather<'a>(
    host: &str,
    replies: impl Iterator<Item = (&'a Machine, anyhow::Result<Reply>)>,
) -> anyhow::Result<(Vec<Remote>, Vec<String>)> {
    let mut jobs = Vec::new();
    let mut unreachable = Vec::new();
    for (machine, listed) in replies {
        match listed {
            Ok(Reply::Jobs(list)) => jobs.extend(list.into_iter().map(|job| Remote {
                machine: machine.name.clone(),
                local: machine.key == host,
                job,
            })),
            Ok(_) => anyhow::bail!("unexpected reply from {}", machine.name),
            // Keep the reason: a peer on another Deck version refuses with
            // a message naming both, which is what the person needs.
            Err(error) => unreachable.push(format!("{} ({error:#})", machine.name)),
        }
    }
    jobs.sort_by_key(|remote| {
        (
            remote.job.state != "running",
            std::cmp::Reverse(remote.job.started),
        )
    });
    Ok((jobs, unreachable))
}

fn now() -> u64 {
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
fn ordered(work: &[Work]) -> Vec<&Work> {
    let mut rows: Vec<&Work> = work.iter().collect();
    rows.sort_by_key(|work| {
        (
            !work.running,
            std::cmp::Reverse(work.finished.or(work.started).unwrap_or_default()),
        )
    });
    rows
}

fn heading(text: &'static str) -> impl IntoElement {
    div()
        .px_1()
        .pt_1()
        .text_xs()
        .text_color(style::muted())
        .child(text)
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

fn row(running: bool, title: String, detail: Option<String>) -> gpui_kit::Div {
    h_flex()
        .w_full()
        .gap_2()
        .px_1()
        .py_0p5()
        .rounded_md()
        .child(state_dot(running))
        .child(div().flex_1().min_w_0().truncate().child(title))
        .children(detail.map(|detail| div().flex_none().text_color(style::muted()).child(detail)))
}

impl Conversation {
    /// Indicators for the tray, left of the plan quota pies.
    pub(super) fn activity_buttons(&self, cx: &Context<'_, Self>) -> Vec<AnyElement> {
        let status = self.viewer.status();
        let mut buttons = Vec::new();
        if let Some(status) = status.filter(|status| !status.subagents.is_empty()) {
            buttons.push(Self::subagent_button(status, cx).into_any_element());
        }
        let commands = status.map_or(&[][..], |status| &status.commands[..]);
        if !commands.is_empty() || !self.activity.jobs.is_empty() {
            buttons.push(self.jobs_button(commands, cx).into_any_element());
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
                    .child(usage::pie(percent, style::tone(208)))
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
            .content(move |_, _, _| {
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
                        row(work.running, title, detail)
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
                list
            })
    }

    fn jobs_button(&self, commands: &[Work], cx: &Context<'_, Self>) -> Popover {
        let running = commands.iter().any(|work| work.running)
            || self
                .activity
                .jobs
                .iter()
                .any(|remote| remote.job.state == "running");
        let label = if running {
            "Background jobs running"
        } else {
            "No background jobs running"
        };
        let commands = commands.to_vec();
        let jobs = self.activity.jobs.clone();
        let error = self.activity.error.clone();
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
            .content(move |_, _, _| {
                let mut list = v_flex().w(px(380.)).gap_0p5().text_sm();
                if !commands.is_empty() {
                    list = list.child(heading("Agent commands"));
                    for work in ordered(&commands) {
                        list = list.child(row(
                            work.running,
                            work.title.clone(),
                            duration(work.started, work.finished, work.running),
                        ));
                    }
                }
                if !jobs.is_empty() {
                    list = list.child(heading("Deck jobs"));
                    for remote in &jobs {
                        let job = &remote.job;
                        let running = job.state == "running";
                        let time = duration(Some(job.started), job.finished, running);
                        let detail = if running {
                            time
                        } else {
                            Some(time.map_or_else(
                                || job.state.clone(),
                                |time| format!("{} in {time}", job.state),
                            ))
                        };
                        let mut line = row(running, job.program.clone(), detail);
                        if !remote.local {
                            line = line.child(
                                h_flex()
                                    .flex_none()
                                    .gap_0p5()
                                    .text_xs()
                                    .text_color(style::muted())
                                    .child(IconName::Network)
                                    .child(remote.machine.clone()),
                            );
                        }
                        list = list.child(line);
                    }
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
                list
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
    fn jobs_are_local_to_the_sessions_machine_and_refusals_keep_their_reason() {
        let machine = |key: &str, name: &str| Machine {
            key: key.into(),
            name: name.into(),
            ..Machine::default()
        };
        let job = |id: &str, state: &str, started| Job {
            id: id.into(),
            state: state.into(),
            started,
            launched: false,
            invocation: None,
            finished: None,
            origin: None,
            program: "cargo".into(),
            project: "deck".into(),
            exit: None,
        };
        // This client runs on the laptop; the session runs on the desktop.
        let (laptop, desktop, mac) = (
            machine("aa", "laptop"),
            machine("bb", "desktop"),
            machine("cc", "mac"),
        );
        let (jobs, unreachable) = gather(
            "bb",
            [
                (&laptop, Ok(Reply::Jobs(vec![job("old", "succeeded", 1)]))),
                (&desktop, Ok(Reply::Jobs(vec![job("build", "running", 2)]))),
                (&mac, Err(anyhow::anyhow!("protocol 41, expected 42"))),
            ]
            .into_iter(),
        )
        .unwrap();
        let listed: Vec<_> = jobs
            .iter()
            .map(|remote| (remote.job.id.as_str(), remote.local))
            .collect();
        assert_eq!(listed, [("build", true), ("old", false)]);
        assert_eq!(unreachable, ["mac (protocol 41, expected 42)"]);
    }
}

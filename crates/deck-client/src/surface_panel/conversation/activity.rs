//! Status-tray indicators for what a conversation runs beside its turn:
//! sub-agents and background commands from the agent's own status, Deck
//! jobs the session started on any machine, and how full its context is.
use super::{Command, Conversation, style, usage};
use crate::{home::search::reader::elapsed, session_jobs::MachineJob};
use deck_protocol::{
    SurfaceKind,
    control::JobOrigin,
    live::{Status, Work},
};
use gpui_kit::{
    Anchor, AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _,
    assets::IconName,
    component::{h_flex, popover::Popover, v_flex},
    div, px,
};

/// Lists can hold dozens of entries; past this they scroll.
const POPUP_HEIGHT: gpui_kit::Pixels = px(360.);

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
        let shared = self.session_jobs.read(cx);
        let jobs = shared.started_by(&JobOrigin {
            machine: self.peer.machine.clone(),
            session: self.surface,
        });
        if !commands.is_empty() || !jobs.is_empty() {
            let unreachable = shared.unreachable().join("; ");
            buttons.push(
                self.jobs_button(commands, jobs, &unreachable, cx)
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
                // Up to 64 entries: scroll past a comfortable height.
                style::capped("subagent-list", POPUP_HEIGHT, list, window, cx).into_any_element()
            })
    }

    fn jobs_button(
        &self,
        commands: &[Work],
        jobs: Vec<MachineJob>,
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
        let commands = commands.to_vec();
        // A job is remote when it runs anywhere but the session's machine,
        // which need not be the one this client runs on.
        let host = self.peer.key.clone();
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
                    for entry in &jobs {
                        let job = &entry.job;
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
                        if entry.key != host {
                            line = line.child(
                                h_flex()
                                    .flex_none()
                                    .gap_0p5()
                                    .text_xs()
                                    .text_color(style::muted())
                                    .child(IconName::Network)
                                    .child(entry.machine.clone()),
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
}

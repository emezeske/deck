//! What every machine is doing, beside the machine tree: agents that need
//! the Captain first, then work, jobs and load.
use super::participants::Place;
use super::search::reader::elapsed;
use super::style::{self, Indicator};
use super::{Home, header, muted, scrollable};
use crate::fleet::{self, Answer, needs_you};
use crate::reading;
use deck_protocol::SurfaceId;
use deck_protocol::control::{Directory, Job, Session};
use deck_protocol::overview::{Amount, Load, Overview, SessionLoad};
use gpui_kit::assets::IconName;
use gpui_kit::base::SelectableText;
use gpui_kit::component::{Icon, h_flex, tooltip::Tooltip, v_flex};
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement as _,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, div,
    prelude::FluentBuilder as _, px,
};

const MACHINE: gpui_kit::Pixels = px(92.);
const TIME: gpui_kit::Pixels = px(76.);
const ORIGIN: gpui_kit::Pixels = px(170.);
const OUTCOME: gpui_kit::Pixels = px(76.);
const GIB: u64 = 1024 * 1024 * 1024;
/// Session loads worth a line.
const BUSIEST: usize = 5;

struct AgentRow<'a> {
    /// The machine's key.
    key: &'a str,
    machine: &'a str,
    session: &'a Session,
    seconds: Option<u64>,
}

struct JobRow<'a> {
    /// The machine's key.
    key: &'a str,
    machine: &'a str,
    job: &'a Job,
    /// How long it has run, or how long ago it finished.
    seconds: u64,
}

#[derive(Default)]
struct Board<'a> {
    needs: Vec<AgentRow<'a>>,
    working: Vec<AgentRow<'a>>,
    idle: Vec<AgentRow<'a>>,
    jobs: Vec<JobRow<'a>>,
}

fn board<'a>(machines: impl Iterator<Item = &'a Answer<Overview>>) -> Board<'a> {
    let mut board = Board::default();
    for answer in machines {
        let Ok(overview) = &answer.reply else {
            continue;
        };
        let ago = |time: u64| overview.now.saturating_sub(time);
        for agent in &overview.agents {
            let row = AgentRow {
                key: &answer.key,
                machine: &answer.name,
                session: &agent.session,
                seconds: agent.since.map(ago),
            };
            if needs_you(row.session) {
                board.needs.push(row);
            } else if matches!(row.session.state.as_str(), "working" | "waiting") {
                board.working.push(row);
            } else if row.session.state != "ended" {
                board.idle.push(row);
            }
        }
        board.jobs.extend(overview.jobs.iter().map(|job| JobRow {
            key: &answer.key,
            machine: &answer.name,
            job,
            seconds: ago(job.finished.unwrap_or(job.started)),
        }));
    }
    // The longest wait and the longest work first, but the agent that just
    // finished is the one to go back to.
    for rows in [&mut board.needs, &mut board.working] {
        rows.sort_by_key(|row| std::cmp::Reverse(row.seconds));
    }
    board
        .idle
        .sort_by_key(|row| (row.seconds.is_none(), row.seconds));
    board
        .jobs
        .sort_by_key(|row| (row.job.state != "running", row.seconds));
    board
}

/// A disk this full soon stops builds.
fn nearly_full(disk: Amount) -> bool {
    let free = disk.total.saturating_sub(disk.used);
    disk.total > 0 && (free < 20 * GIB || free < disk.total / 20)
}

/// Whole gigabytes. A machine's memory and disk need no more.
fn capacity(bytes: u64) -> String {
    if bytes < 1024 * GIB {
        return format!("{} GB", (bytes + GIB / 2) / GIB);
    }
    let tenths = bytes / (GIB * 1024 / 10);
    format!("{}.{} TB", tenths / 10, tenths % 10)
}

/// Diagnostics people may want to paste elsewhere.
fn problem(id: String, text: &str) -> Div {
    let lines = SelectableText::new("text", text.to_owned());
    div().px_1().child(reading::copyable(
        div().id(SharedString::from(id)).child(lines),
    ))
}

/// The address of a session that a machine names in a job or a load. A name
/// can belong to two machines, but the one that answered means itself by its
/// own. A machine unknown here still gets a row, so a load's parts add up.
fn address(
    directory: &Directory,
    (key, name): (&str, &str),
    machine: &str,
    session: SurfaceId,
) -> String {
    let owner = if machine == name {
        key
    } else {
        directory
            .machine(machine)
            .map_or(machine, |machine| &machine.key)
    };
    format!("{owner}/{}", session.0)
}

/// The columns a pane has room for. A row's name is worth more than they are.
#[derive(Clone, Copy)]
struct Columns {
    machine: bool,
    origin: bool,
    /// Without it the icon still marks a failure.
    outcome: bool,
}

fn time(seconds: Option<u64>) -> Div {
    div()
        .w(TIME)
        .flex_none()
        .text_right()
        .text_color(muted())
        .children(seconds.map(elapsed))
}

fn machine_name(name: &str) -> Div {
    div()
        .w(MACHINE)
        .flex_none()
        .truncate()
        .text_color(muted())
        .child(name.to_owned())
}

fn line() -> Div {
    h_flex()
        .h(px(28.))
        .px_1()
        .gap_3()
        .rounded_sm()
        .hover(|row| row.bg(style::hover()))
}

fn section(title: &'static str, rows: Vec<AnyElement>) -> Option<Div> {
    (!rows.is_empty()).then(|| {
        v_flex()
            .child(
                div()
                    .px_1()
                    .pb_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .children(rows)
    })
}

/// The last minute of readings, the newest at the right.
fn graph(readings: &[u8]) -> Div {
    h_flex()
        .h_4()
        .w(px(90.))
        .flex_none()
        .items_end()
        .justify_end()
        .gap(px(1.))
        .children(readings.iter().map(|value| {
            div()
                .w(px(2.))
                .h(px(1. + f32::from(*value) * 0.15))
                .bg(style::accent())
        }))
}

fn meter(label: &'static str, readings: &[u8]) -> Option<Div> {
    let now = *readings.last()?;
    Some(
        h_flex()
            .gap_2()
            .child(div().text_color(muted()).child(label))
            .child(graph(readings))
            .child(div().w(px(40.)).text_right().child(format!("{now}%"))),
    )
}

fn meters(load: &Load) -> Div {
    let free = load.disk.total.saturating_sub(load.disk.used);
    h_flex()
        .px_1()
        .flex_wrap()
        .gap_x_5()
        .gap_y_1()
        .children(meter("CPU", &load.cpu))
        .children(meter("GPU", &load.gpu))
        .child(
            h_flex()
                .gap_2()
                .child(div().text_color(muted()).child("Memory"))
                .child(format!(
                    "{} of {}",
                    capacity(load.memory.used),
                    capacity(load.memory.total)
                )),
        )
        .when(load.disk.total > 0, |row| {
            row.child(
                h_flex()
                    .gap_2()
                    .child(div().text_color(muted()).child("Disk"))
                    .child(
                        div()
                            .when(nearly_full(load.disk), |text| {
                                text.text_color(style::error())
                            })
                            .child(format!("{} free", capacity(free))),
                    ),
            )
        })
}

/// Sessions that use enough to matter, and what everything else uses.
fn busiest(load: &Load) -> (Vec<&SessionLoad>, u8) {
    let sessions: Vec<_> = load
        .sessions
        .iter()
        .filter(|session| session.cpu > 0 || session.memory >= GIB)
        .take(BUSIEST)
        .collect();
    let known = sessions
        .iter()
        .fold(0u8, |sum, session| sum.saturating_add(session.cpu));
    let total = load.cpu.last().copied().unwrap_or_default();
    (sessions, total.saturating_sub(known))
}

impl Home {
    fn agent_row(&self, directory: &Directory, row: &AgentRow<'_>, columns: Columns) -> AnyElement {
        let address = format!("{}/{}", row.key, row.session.id.0);
        line()
            .child(self.people.label(
                directory,
                &address,
                format!("overview-{address}"),
                Place::Machine,
            ))
            // A failed agent's label already says so.
            .when(row.session.state == "approval", |line| {
                line.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(style::error())
                        .child("Needs your answer"),
                )
            })
            .when(row.session.state == "waiting" && columns.outcome, |line| {
                line.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(muted())
                        .child("Waiting for a message"),
                )
            })
            .children(columns.machine.then(|| machine_name(row.machine)))
            .child(time(row.seconds))
            .into_any_element()
    }

    /// The session that started a job, or that a load belongs to.
    fn origin(
        &self,
        directory: &Directory,
        answered: (&str, &str),
        machine: &str,
        session: SurfaceId,
        id: String,
    ) -> AnyElement {
        let address = address(directory, answered, machine, session);
        self.people
            .label(directory, &address, id, Place::Machine)
            .into_any_element()
    }

    fn job_row(&self, directory: &Directory, row: &JobRow<'_>, columns: Columns) -> AnyElement {
        let job = row.job;
        let command = format!("{} {}", job.program, job.arguments)
            .trim()
            .to_owned();
        let (indicator, outcome) = match job.state.as_str() {
            "running" => (Some(Indicator::Working), None),
            "succeeded" => (None, Some("Done")),
            "cancelled" => (None, Some("Cancelled")),
            "timeout" => (Some(Indicator::Failed), Some("Timed out")),
            "interrupted" => (Some(Indicator::Failed), Some("Interrupted")),
            _ => (Some(Indicator::Failed), Some("Failed")),
        };
        let hint = format!("{}\n{}", job.project, command);
        line()
            .child(
                h_flex()
                    .id(SharedString::from(format!("overview-job-{}", job.id)))
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(style::icon(
                        Icon::new(IconName::SquareTerminal)
                            .size_4()
                            .text_color(muted()),
                        indicator,
                    ))
                    .child(div().min_w_0().truncate().child(command))
                    .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx)),
            )
            // An empty slot keeps the columns lined up.
            .when(columns.origin, |line| {
                line.child(h_flex().w(ORIGIN).flex_none().children(
                    job.origin.as_ref().map(|origin| {
                        self.origin(
                            directory,
                            (row.key, row.machine),
                            &origin.machine,
                            origin.session,
                            format!("overview-origin-{}", job.id),
                        )
                    }),
                ))
            })
            .when(columns.outcome, |line| {
                line.child(
                    div()
                        .w(OUTCOME)
                        .flex_none()
                        .text_right()
                        .text_xs()
                        .text_color(if indicator.is_some() {
                            style::error()
                        } else {
                            muted()
                        })
                        .children(outcome),
                )
            })
            .children(columns.machine.then(|| machine_name(row.machine)))
            .child(match outcome {
                Some(_) => div()
                    .w(TIME)
                    .flex_none()
                    .text_right()
                    .text_color(muted())
                    .child(format!("{} ago", brief(row.seconds))),
                None => time(Some(row.seconds)),
            })
            .into_any_element()
    }

    fn machine_block(&self, directory: &Directory, answer: &Answer<Overview>) -> AnyElement {
        let block = v_flex().pb_3().gap_1().child(
            div()
                .px_1()
                .child(answer.name.clone())
                .when(answer.reply.is_err(), |name| name.text_color(muted())),
        );
        let load = match &answer.reply {
            Err(error) => {
                let id = format!("overview-error-{}", answer.key);
                return block
                    .child(problem(id, error).text_color(muted()))
                    .into_any_element();
            }
            Ok(Overview { load: None, .. }) => {
                let note = div().px_1().text_color(muted()).child("Reading…");
                return block.child(note).into_any_element();
            }
            Ok(Overview {
                load: Some(load), ..
            }) => load,
        };
        let (sessions, other) = busiest(load);
        let share = |cpu: u8| {
            div()
                .w(px(40.))
                .flex_none()
                .text_right()
                .child(format!("{cpu}%"))
        };
        let known = !sessions.is_empty();
        block
            .child(meters(load))
            .children(sessions.into_iter().map(|session| {
                let label = self.origin(
                    directory,
                    (&answer.key, &answer.name),
                    &session.machine,
                    session.session,
                    format!(
                        "overview-load-{}-{}-{}",
                        answer.key, session.machine, session.session.0
                    ),
                );
                line()
                    .child(label)
                    .child(
                        div()
                            .flex_none()
                            .text_color(muted())
                            .child(crate::file_ops::size(session.memory)),
                    )
                    .child(share(session.cpu))
            }))
            .when(known && other > 0, |block| {
                block.child(
                    line()
                        .text_color(muted())
                        .child(div().flex_1().child("Everything else"))
                        .child(share(other)),
                )
            })
            .into_any_element()
    }

    fn overview_filter(
        machines: &[Answer<Overview>],
        shown: Option<&String>,
        cx: &Context<'_, Self>,
    ) -> gpui_kit::Stateful<Div> {
        let all = std::iter::once((None, "All".to_owned()));
        let each = machines
            .iter()
            .map(|answer| (Some(answer.key.clone()), answer.name.clone()));
        header()
            .id("overview-filter")
            // Several machines outgrow a narrow pane.
            .overflow_x_scroll()
            .gap_3()
            .children(all.chain(each).map(|(key, name)| {
                let selected = shown == key.as_ref();
                // A tab's id is its title, which two machines can share.
                let id = format!("overview-filter-{}", key.as_deref().unwrap_or_default());
                div().id(SharedString::from(id)).h_full().flex_none().child(
                    style::tab(name, selected).on_click(cx.listener(move |this, _, _, cx| {
                        this.overview_machine.clone_from(&key);
                        cx.notify();
                    })),
                )
            }))
    }

    pub(super) fn overview(
        &self,
        directory: &Directory,
        width: gpui_kit::Pixels,
        cx: &mut Context<'_, Self>,
    ) -> Div {
        let fleet = fleet::shared(cx);
        fleet.update(cx, fleet::Fleet::watch);
        let fleet = fleet.read(cx);
        let page = v_flex().size_full().min_w_0();
        if fleet.machines().is_empty() {
            let status = match fleet.error() {
                Some(error) => problem("overview-error".into(), error),
                None => div().px_1().child("Reading every machine…"),
            };
            return page.child(div().p_3().text_color(muted()).child(status));
        }
        // A machine that was unpaired takes its filter with it.
        let filter = self
            .overview_machine
            .as_ref()
            .filter(|key| fleet.machines().iter().any(|answer| answer.key == **key));
        let shown: Vec<_> = fleet
            .machines()
            .iter()
            .filter(|answer| filter.is_none_or(|key| answer.key == *key))
            .collect();
        let columns = Columns {
            machine: shown.len() > 1 && width >= px(420.),
            origin: width >= px(620.),
            outcome: width >= px(420.),
        };
        let board = board(shown.iter().copied());
        let agents = |rows: &[AgentRow<'_>]| {
            rows.iter()
                .map(|row| self.agent_row(directory, row, columns))
                .collect::<Vec<_>>()
        };
        let content = v_flex()
            .pl_3()
            .pr_4()
            .py_3()
            .gap_4()
            .children(fleet.error().map(|error| {
                problem("overview-error".into(), error).text_color(style::error())
            }))
            .child(
                section("Needs you", agents(&board.needs))
                    .unwrap_or_else(|| div().px_1().text_color(muted()).child("Nothing needs you")),
            )
            .children(section("Working", agents(&board.working)))
            .children(section(
                "Jobs",
                board
                    .jobs
                    .iter()
                    .map(|row| self.job_row(directory, row, columns))
                    .collect(),
            ))
            .children(section(
                "Machines",
                shown
                    .iter()
                    .map(|answer| self.machine_block(directory, answer))
                    .collect(),
            ))
            // Last, since it is the longest list and needs nothing.
            .children(section("Idle", agents(&board.idle)));
        page.child(Self::overview_filter(fleet.machines(), filter, cx))
            .child(scrollable("overview", &self.overview_scroll, content))
    }
}

/// One unit, to leave room for "ago".
fn brief(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m", seconds / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::SurfaceIcon;
    use deck_protocol::control::{Machine, Peer};
    use deck_protocol::overview::Agent;

    #[test]
    fn agents_are_grouped_by_need_and_timed_by_their_own_machine() {
        let agent = |id, state: &str, since| Agent {
            session: Session {
                id: SurfaceId(id),
                icon: SurfaceIcon::ClaudeCode,
                title: String::new(),
                directory: String::new(),
                project: None,
                state: state.into(),
            },
            since,
        };
        let answer = |name: &str, now, agents| Answer {
            key: name.to_owned(),
            name: name.to_owned(),
            reply: Ok(Overview {
                now,
                agents,
                ..Overview::default()
            }),
        };
        let machines = [
            answer(
                "desktop",
                1000,
                vec![
                    agent(1, "working", Some(900)),
                    agent(2, "idle", None),
                    agent(3, "idle", Some(400)),
                    agent(4, "ended", Some(1)),
                ],
            ),
            // This clock runs far ahead of the other.
            answer(
                "mac",
                9000,
                vec![
                    agent(5, "working", Some(8000)),
                    // Mid-turn, in `deck await`.
                    agent(8, "waiting", Some(8500)),
                    agent(6, "approval", Some(8990)),
                    agent(7, "idle", Some(8995)),
                ],
            ),
            Answer {
                key: "off".into(),
                name: "off".into(),
                reply: Err("Offline".into()),
            },
        ];
        let board = board(machines.iter());
        let rows = |rows: &[AgentRow<'_>]| {
            rows.iter()
                .map(|row| (row.session.id.0, row.seconds))
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(&board.needs), [(6, Some(10))]);
        assert_eq!(
            rows(&board.working),
            [(5, Some(1000)), (8, Some(500)), (1, Some(100))]
        );
        assert_eq!(rows(&board.idle), [(7, Some(5)), (3, Some(600)), (2, None)]);
    }

    #[test]
    fn a_session_is_found_when_machines_share_a_name_or_are_unknown() {
        let machine = |key: &str, name: &str| Machine {
            key: key.into(),
            name: name.into(),
            ..Machine::default()
        };
        let peer = |machine| Peer {
            machine,
            address: None,
            online: true,
            seen: None,
        };
        let directory = Directory {
            local: machine("first", "studio"),
            peers: vec![
                peer(machine("second", "studio")),
                peer(machine("third", "mac")),
            ],
        };
        let address = |answered, machine| address(&directory, answered, machine, SurfaceId(3));
        assert_eq!(address(("second", "studio"), "studio"), "second/3");
        assert_eq!(address(("second", "studio"), "mac"), "third/3");
        assert_eq!(address(("third", "mac"), "gone"), "gone/3");
    }

    #[test]
    fn capacities_are_whole_gigabytes_until_they_are_terabytes() {
        assert_eq!(capacity(29 * GIB + 200_000_000), "29 GB");
        assert_eq!(capacity(1000 * GIB), "1000 GB");
        assert_eq!(capacity(1024 * GIB), "1.0 TB");
        assert_eq!(capacity(1502 * GIB), "1.4 TB");
    }

    #[test]
    fn a_disk_warns_by_size_and_by_share() {
        let disk = |used, total| Amount {
            used: used * GIB,
            total: total * GIB,
        };
        assert!(!nearly_full(disk(300, 400)));
        assert!(nearly_full(disk(385, 400)));
        assert!(nearly_full(disk(3850, 4000)));
        assert!(!nearly_full(Amount::default()));
    }
}

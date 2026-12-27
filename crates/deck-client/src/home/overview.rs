//! What every machine is doing, beside the machine tree: agents that need
//! the Captain first, then load, work and jobs.
use super::participants::Place;
use super::search::reader::elapsed;
use super::style::{self, Indicator};
use super::{Home, header, muted, scrollable};
use crate::fleet::{self, Answer, needs_you};
use crate::reading;
use crate::session_jobs::command_title;
use deck_protocol::SurfaceId;
use deck_protocol::control::{Directory, Session};
use deck_protocol::live::Work;
use deck_protocol::overview::{Amount, Load, Overview, Owner, Usage};
use gpui_kit::assets::IconName;
use gpui_kit::base::SelectableText;
use gpui_kit::component::{Icon, h_flex, tooltip::Tooltip, v_flex};
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement as _,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, div,
    prelude::FluentBuilder as _, px, relative,
};

const MACHINE: gpui_kit::Pixels = px(92.);
const TIME: gpui_kit::Pixels = px(76.);
const ORIGIN: gpui_kit::Pixels = px(170.);
const OUTCOME: gpui_kit::Pixels = px(76.);
const CPU: gpui_kit::Pixels = px(40.);
const MEMORY: gpui_kit::Pixels = px(52.);
const GAP: gpui_kit::Pixels = px(12.);
const GIB: u64 = 1024 * 1024 * 1024;

struct AgentRow<'a> {
    /// Idle until background work it started ends.
    awaits: bool,
    /// The machine's key.
    key: &'a str,
    machine: &'a str,
    session: &'a Session,
    seconds: Option<u64>,
    usage: Option<&'a Usage>,
}

/// A Deck job or an agent's own background command.
struct JobRow<'a> {
    /// The machine's key.
    key: &'a str,
    machine: &'a str,
    id: String,
    title: String,
    hint: String,
    /// A Deck job's state, or `running` or `finished` for a command, whose
    /// agent does not report how it went.
    state: &'a str,
    /// The machine and session that started it.
    origin: Option<(&'a str, SurfaceId)>,
    /// How long it has run, or how long ago it finished.
    seconds: Option<u64>,
    usage: Option<&'a Usage>,
}

impl JobRow<'_> {
    /// Whether another machine started it.
    fn remote(&self) -> bool {
        self.origin
            .is_some_and(|(machine, _)| machine != self.machine)
    }
}

fn command_row<'a>(
    answer: &'a Answer<Overview>,
    now: u64,
    session: SurfaceId,
    work: &Work,
) -> JobRow<'a> {
    let (state, since) = if work.running {
        ("running", work.started)
    } else {
        ("finished", work.finished)
    };
    JobRow {
        key: &answer.key,
        machine: &answer.name,
        id: format!("{}-{}-{}", answer.key, session.0, work.id),
        title: command_title(work).to_owned(),
        hint: command_title(work).to_owned(),
        state,
        origin: Some((&answer.name, session)),
        seconds: since.map(|time| now.saturating_sub(time)),
        // Its programs count toward the agent, which runs them.
        usage: None,
    }
}

#[derive(Default)]
struct Board<'a> {
    needs: Vec<AgentRow<'a>>,
    working: Vec<AgentRow<'a>>,
    idle: Vec<AgentRow<'a>>,
    jobs: Vec<JobRow<'a>>,
}

fn board<'a>(
    machines: impl Iterator<Item = &'a Answer<Overview>>,
    badges: &fleet::Badges,
) -> Board<'a> {
    let mut board = Board::default();
    for answer in machines {
        let Ok(overview) = &answer.reply else {
            continue;
        };
        let ago = |time: u64| overview.now.saturating_sub(time);
        let usage = |owner: &Owner| {
            let load = overview.load.as_ref()?;
            load.usage.iter().find(|usage| usage.owner == *owner)
        };
        for agent in &overview.agents {
            let badge = badges.get(&(answer.key.clone(), agent.session.id));
            let row = AgentRow {
                // What it waits for can be on a machine not shown here.
                awaits: badge == Some(&Indicator::Waiting),
                key: &answer.key,
                machine: &answer.name,
                session: &agent.session,
                seconds: agent.since.map(ago),
                usage: usage(&Owner::Session(agent.session.id)),
            };
            if needs_you(row.session) {
                board.needs.push(row);
            } else if row.awaits || matches!(row.session.state.as_str(), "working" | "waiting") {
                board.working.push(row);
            } else if row.session.state != "ended" {
                board.idle.push(row);
            }
            let commands = agent.commands.iter();
            board.jobs.extend(
                commands.map(|work| command_row(answer, overview.now, agent.session.id, work)),
            );
        }
        board.jobs.extend(overview.jobs.iter().map(|job| {
            JobRow {
                key: &answer.key,
                machine: &answer.name,
                id: job.id.clone(),
                title: job.title(),
                hint: format!("{}\n{}", job.project, job.command()),
                state: &job.state,
                origin: job
                    .origin
                    .as_ref()
                    .map(|origin| (origin.machine.as_str(), origin.session)),
                seconds: Some(ago(job.finished.unwrap_or(job.started))),
                usage: usage(&Owner::Job(job.id.clone())),
            }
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
        .sort_by_key(|row| (row.state != "running", row.seconds.is_none(), row.seconds));
    board
}

/// A disk this full soon stops builds.
fn nearly_full(disk: Amount) -> bool {
    let free = disk.total.saturating_sub(disk.used);
    disk.total > 0 && (free < 20 * GIB || free < disk.total / 20)
}

/// Short enough for a column or the inside of a bar.
fn compact(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    let tenths = |unit: u64| {
        let tenths = bytes / (unit / 10);
        format!("{}.{}", tenths / 10, tenths % 10)
    };
    if bytes < GIB {
        format!("{}M", bytes / MIB)
    } else if bytes < 10 * GIB {
        format!("{}G", tenths(GIB))
    } else if bytes < 1024 * GIB {
        format!("{}G", (bytes + GIB / 2) / GIB)
    } else {
        format!("{}T", tenths(1024 * GIB))
    }
}

/// "41 / 64G", with the unit once when both share it. A narrow pane has no
/// room for the spaces.
fn used_of_total(amount: Amount, narrow: bool) -> String {
    let (used, total) = (compact(amount.used), compact(amount.total));
    let unit = total.chars().next_back().unwrap_or_default();
    let used = used.strip_suffix(unit).unwrap_or(&used);
    let separator = if narrow { "/" } else { " / " };
    format!("{used}{separator}{total}")
}

/// Diagnostics people may want to paste elsewhere.
pub(super) fn problem(id: String, text: &str) -> Div {
    let lines = SelectableText::new("text", text.to_owned());
    div().px_1().child(reading::copyable(
        div().id(SharedString::from(id)).child(lines),
    ))
}

/// The address of the session that a machine says started a job. A name
/// can belong to two machines, but the one that answered means itself by its
/// own.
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
    usage: bool,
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

pub(super) fn title(text: impl Into<SharedString>) -> Div {
    div()
        .text_sm()
        .text_color(style::foreground())
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

/// `after` is the width of the columns to the right of the usage.
fn section(
    text: &'static str,
    columns: Columns,
    after: gpui_kit::Pixels,
    rows: Vec<AnyElement>,
) -> Option<Div> {
    (!rows.is_empty()).then(|| {
        v_flex()
            .child(
                h_flex()
                    .px_1()
                    .pb_1()
                    .gap_3()
                    .text_xs()
                    .text_color(muted())
                    .child(title(text).flex_1())
                    .when(columns.usage, |row| {
                        row.child(div().w(CPU).flex_none().text_right().child("CPU"))
                            .child(div().w(MEMORY).flex_none().text_right().child("Memory"))
                            .child(div().w(after).flex_none())
                    }),
            )
            .children(rows)
    })
}

/// Always takes its room, so rows stay put as the load comes and goes.
fn usage(usage: Option<&Usage>) -> [Div; 2] {
    let cell = |width, text: Option<String>| {
        div()
            .w(width)
            .flex_none()
            .text_right()
            .text_color(muted())
            .children(text)
    };
    [
        cell(CPU, usage.map(|usage| format!("{}%", usage.cpu))),
        cell(MEMORY, usage.map(|usage| compact(usage.memory))),
    ]
}

/// The outline shows how far a reading is from full.
fn gauge() -> Div {
    h_flex()
        .relative()
        .flex_1()
        .min_w_0()
        .h(px(22.))
        .rounded_xs()
        .border_1()
        .border_color(muted().opacity(0.6))
        .overflow_hidden()
}

/// Sits over the fill, so a gauge needs no room beside it.
fn reading(text: String) -> Div {
    div().relative().px_1().text_xs().truncate().child(text)
}

/// The last minute of readings, the newest at the right.
fn graph(readings: &[u8]) -> Div {
    let Some(now) = readings.last() else {
        return gauge().child(reading("n/a".into()).text_color(muted()));
    };
    // Empty slots keep the bars' width while the first minute fills up.
    let missing = Load::READINGS.saturating_sub(readings.len());
    let bars = std::iter::repeat_n(&0, missing).chain(readings);
    gauge()
        .child(
            h_flex()
                .absolute()
                .inset_0()
                .items_end()
                .children(bars.map(|value| {
                    div()
                        .flex_1()
                        .h(relative(f32::from(*value) / 100.))
                        .bg(style::accent().opacity(0.45))
                })),
        )
        .child(reading(format!("{now}%")))
}

/// Filled to the share in use, with both amounts inside.
fn bar(id: String, amount: Amount, warn: bool, narrow: bool) -> AnyElement {
    if amount.total == 0 {
        return gauge()
            .child(reading("n/a".into()).text_color(muted()))
            .into_any_element();
    }
    let color = if warn {
        style::error()
    } else {
        style::accent()
    };
    let hint = format!(
        "{} of {} used, {} free",
        compact(amount.used),
        compact(amount.total),
        compact(amount.total.saturating_sub(amount.used))
    );
    gauge()
        .id(SharedString::from(id))
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .h_full()
                .w(relative(share(amount)))
                .bg(color.opacity(0.45)),
        )
        .child(reading(used_of_total(amount, narrow)))
        .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
        .into_any_element()
}

#[expect(clippy::cast_precision_loss, reason = "only the width of a bar")]
fn share(amount: Amount) -> f32 {
    (amount.used as f32 / amount.total as f32).min(1.)
}

/// The machine table's name column and gap. A narrow pane gives up some of
/// both, or the text inside the boxes would not fit.
fn table(narrow: bool) -> (gpui_kit::Pixels, gpui_kit::Pixels) {
    if narrow {
        (px(68.), px(6.))
    } else {
        (MACHINE, GAP)
    }
}

fn machine_row(answer: &Answer<Overview>, narrow: bool) -> AnyElement {
    let (name, gap) = table(narrow);
    // No hover: the row itself does nothing.
    let row = h_flex().h(px(30.)).px_1().gap(gap).child(
        div()
            .w(name)
            .flex_none()
            .truncate()
            .when(answer.reply.is_err(), |name| name.text_color(muted()))
            .child(answer.name.clone()),
    );
    match &answer.reply {
        Err(error) => {
            let id = format!("overview-error-{}", answer.key);
            // A long error needs its lines more than the row its height.
            row.h_auto()
                .min_h(px(30.))
                .child(problem(id, error).flex_1().min_w_0().text_color(muted()))
        }
        Ok(Overview { load: None, .. }) => row.child(div().text_color(muted()).child("Reading…")),
        Ok(Overview {
            load: Some(load), ..
        }) => row
            .child(graph(&load.cpu))
            .child(graph(&load.gpu))
            .child(bar(
                format!("overview-memory-{}", answer.key),
                load.memory,
                false,
                narrow,
            ))
            .child(bar(
                format!("overview-disk-{}", answer.key),
                load.disk,
                nearly_full(load.disk),
                narrow,
            )),
    }
    .into_any_element()
}

fn machines(answers: &[&Answer<Overview>], narrow: bool) -> Div {
    let (name, gap) = table(narrow);
    let label = |text| div().flex_1().min_w_0().truncate().child(text);
    v_flex()
        .child(
            h_flex()
                .px_1()
                .pb_1()
                .gap(gap)
                .text_xs()
                .text_color(muted())
                .child(title("Machines").w(name).flex_none())
                .children(["CPU", "GPU", if narrow { "RAM" } else { "Memory" }, "Disk"].map(label)),
        )
        .children(answers.iter().map(|answer| machine_row(answer, narrow)))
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
            .when(columns.outcome, |line| {
                let waiting = if row.awaits {
                    Some("Waiting for background work")
                } else {
                    (row.session.state == "waiting").then_some("Waiting for a message")
                };
                line.children(waiting.map(|text| {
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(muted())
                        .child(text)
                }))
            })
            .when(columns.usage, |line| line.children(usage(row.usage)))
            .children(columns.machine.then(|| machine_name(row.machine)))
            .child(time(row.seconds))
            .into_any_element()
    }

    /// The session that started a job.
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
        let (indicator, outcome) = match row.state {
            "running" => (Some(Indicator::Working), None),
            "succeeded" => (None, Some("Done")),
            "finished" => (None, Some("Finished")),
            "cancelled" => (None, Some("Cancelled")),
            "timeout" => (Some(Indicator::Failed), Some("Timed out")),
            "interrupted" => (Some(Indicator::Failed), Some("Interrupted")),
            _ => (Some(Indicator::Failed), Some("Failed")),
        };
        let hint = row.hint.clone();
        let icon = if row.remote() {
            IconName::Network
        } else {
            IconName::SquareTerminal
        };
        line()
            .child(
                h_flex()
                    .id(SharedString::from(format!("overview-job-{}", row.id)))
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(style::icon(
                        Icon::new(icon)
                            .size_4()
                            .text_color(muted()),
                        indicator,
                    ))
                    .child(div().min_w_0().truncate().child(row.title.clone()))
                    .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx)),
            )
            // An empty slot keeps the columns lined up.
            .when(columns.origin, |line| {
                line.child(h_flex().w(ORIGIN).flex_none().children(
                    row.origin.map(|(machine, session)| {
                        self.origin(
                            directory,
                            (row.key, row.machine),
                            machine,
                            session,
                            format!("overview-origin-{}", row.id),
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
            .when(columns.usage, |line| line.children(usage(row.usage)))
            .children(columns.machine.then(|| machine_name(row.machine)))
            .child(match outcome {
                Some(_) => div()
                    .w(TIME)
                    .flex_none()
                    .text_right()
                    .text_color(muted())
                    .children(row.seconds.map(|seconds| format!("{} ago", brief(seconds)))),
                None => time(row.seconds),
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
            origin: width >= px(840.),
            outcome: width >= px(420.),
            usage: width >= px(560.),
        };
        let after = if columns.machine {
            MACHINE + GAP + TIME
        } else {
            TIME
        };
        let board = board(shown.iter().copied(), fleet.badges());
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
                section("Needs you", columns, after, agents(&board.needs))
                    .unwrap_or_else(|| div().px_1().text_color(muted()).child("Nothing needs you")),
            )
            // Above the lists that change often, so it holds still.
            .child(machines(&shown, width < px(420.)))
            .children(section("Working", columns, after, agents(&board.working)))
            .children(section("Idle", columns, after, agents(&board.idle)))
            .children(section(
                "Jobs",
                columns,
                after,
                board
                    .jobs
                    .iter()
                    .map(|row| self.job_row(directory, row, columns))
                    .collect(),
            ));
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
    use deck_protocol::control::{Job, JobOrigin, Machine, Peer};
    use deck_protocol::overview::Agent;

    #[test]
    fn agents_are_grouped_by_need_and_timed_by_their_own_machine() {
        let agent = |id, state: &str, since| Agent {
            session: Session {
                awaits: Some(false),
                seen: false,
                id: SurfaceId(id),
                icon: SurfaceIcon::ClaudeCode,
                title: String::new(),
                directory: String::new(),
                project: None,
                state: state.into(),
            },
            since,
            commands: Vec::new(),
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
        let board = board(machines.iter(), &fleet::Badges::new());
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
    fn jobs_and_agents_commands_share_one_list_and_name_what_they_are_for() {
        let job = |id: &str, description: Option<&str>, machine: &str| Job {
            service: false,
            launched: false,
            invocation: None,
            finished: None,
            origin: Some(JobOrigin {
                machine: machine.into(),
                session: SurfaceId(3),
            }),
            description: description.map(str::to_owned),
            id: id.into(),
            program: "cargo".into(),
            arguments: "test".into(),
            project: "deck".into(),
            started: 9_000,
            state: "running".into(),
            exit: None,
        };
        let work = |title: &str, running, finished| Work {
            id: title.into(),
            title: title.into(),
            running,
            started: Some(9_500),
            finished,
        };
        let answer = Answer {
            key: "mac".to_owned(),
            name: "mac".to_owned(),
            reply: Ok(Overview {
                now: 10_000,
                jobs: vec![
                    job("a", Some("Run the tests"), "desktop"),
                    job("b", None, "mac"),
                ],
                agents: vec![Agent {
                    session: Session {
                        awaits: Some(false),
                        seen: false,
                        id: SurfaceId(5),
                        icon: SurfaceIcon::ClaudeCode,
                        title: String::new(),
                        directory: String::new(),
                        project: None,
                        state: "idle".into(),
                    },
                    since: None,
                    commands: vec![
                        work("Built", false, Some(9_900)),
                        work("Watch CI", true, None),
                        work("", false, Some(9_000)),
                    ],
                }],
                ..Overview::default()
            }),
        };
        let waiting = ("mac".to_owned(), SurfaceId(5));
        let badges = fleet::Badges::from([(waiting, Indicator::Waiting)]);
        let board = board(std::iter::once(&answer), &badges);
        let rows: Vec<_> = board
            .jobs
            .iter()
            .map(|row| (row.title.as_str(), row.state, row.remote(), row.seconds))
            .collect();
        assert_eq!(
            rows,
            [
                ("Watch CI", "running", false, Some(500)),
                ("Run the tests", "running", true, Some(1000)),
                ("cargo test", "running", false, Some(1000)),
                ("Built", "finished", false, Some(100)),
                ("Background command", "finished", false, Some(1000)),
            ]
        );
        // Idle, but not done.
        assert!(board.idle.is_empty());
        assert!(board.working[0].awaits);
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
    fn amounts_fit_a_narrow_column() {
        assert_eq!(compact(416 * 1024 * 1024), "416M");
        assert_eq!(compact(GIB * 5 / 4), "1.2G");
        assert_eq!(compact(61 * GIB + GIB * 3 / 4), "62G");
        assert_eq!(compact(1000 * GIB), "1000G");
        assert_eq!(compact(1024 * GIB), "1.0T");
        assert_eq!(compact(1864 * GIB), "1.8T");
        let amount = |used, total| Amount {
            used: used * GIB,
            total: total * GIB,
        };
        assert_eq!(used_of_total(amount(41, 64), false), "41 / 64G");
        assert_eq!(used_of_total(amount(41, 64), true), "41/64G");
        assert_eq!(used_of_total(amount(982, 1864), true), "982G/1.8T");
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

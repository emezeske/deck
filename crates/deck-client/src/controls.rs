//! Local run selection, log viewport and controls. Jobs live on the host.
use crate::{style, workspace::Target};
use deck_protocol::{
    actions::{Bar, Request},
    control::{Checkout, Command, Job, Reply},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _, h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle,
    StatefulInteractiveElement as _, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use std::time::Duration;

#[cfg(windows)]
type VisibleLog = std::rc::Rc<std::cell::Cell<Option<(u64, usize, usize)>>>;

/// Heights of the last painted log rows. A long diagnostic can wrap onto
/// many lines, so counting discarded lines alone cannot preserve a viewport.
#[derive(Default)]
struct LogLayout {
    first: u64,
    tops: Vec<gpui_kit::Pixels>,
}

impl LogLayout {
    fn retained_offset(&self, first: u64, offset: gpui_kit::Pixels) -> gpui_kit::Pixels {
        if first <= self.first {
            return offset;
        }
        let Some(top) = usize::try_from(first - self.first)
            .ok()
            .and_then(|i| self.tops.get(i))
        else {
            return px(0.);
        };
        // The first eviction also inserts the notice above the retained rows.
        let notice = if self.first == 0 { px(22.) } else { px(0.) };
        (offset + *top - notice).min(px(0.))
    }
}

pub(crate) struct Controls {
    target: Target,
    checkout: Checkout,
    model: Bar,
    jobs: Vec<Job>,
    selected: Option<String>,
    connection: gpui_kit::WeakEntity<crate::connection::Connection>,
    more: bool,
    scroll: ScrollHandle,
    discarded: u64,
    layout: std::rc::Rc<std::cell::RefCell<LogLayout>>,
    #[cfg(windows)]
    visible_log: VisibleLog,
    bytes: Vec<u8>,
    offset: u64,
    notice: String,
    busy: bool,
    readers: std::collections::BTreeMap<String, gpui_kit::Task<()>>,
    confirmation: Option<(String, Request)>,
}

// A refresh can race the run announcement or a final log chunk. Preserve
// runs missing from an older snapshot and never move a finished job back
// to running. Launched apps can outlive any number of later builds.
fn merge_runs(
    current: &mut Vec<Job>,
    incoming: impl IntoIterator<Item = Job>,
    selected: Option<&str>,
) -> Option<String> {
    let mut follow = None;
    // The host snapshot arrives newest first. Older records only matter for
    // running apps and jobs that ended while this client was disconnected.
    let active: std::collections::BTreeSet<_> = current
        .iter()
        .filter(|job| job.state == "running")
        .map(|job| job.id.clone())
        .collect();
    for (index, job) in incoming.into_iter().enumerate() {
        if index >= 64 && job.state != "running" && !active.contains(&job.id) {
            continue;
        }
        if let Some(record) = current.iter_mut().find(|record| record.id == job.id) {
            if record.state == "running" && (job.state != "running" || job.launched) {
                *record = job;
            }
        } else {
            if job.state == "running" {
                follow.get_or_insert_with(|| job.id.clone());
            }
            current.insert(0, job);
        }
    }
    current.sort_by_key(|job| (job.state != "running", std::cmp::Reverse(job.started)));
    current.truncate(64);
    if follow.is_none() && !current.iter().any(|j| Some(j.id.as_str()) == selected) {
        follow = current.first().map(|j| j.id.clone());
    }
    follow
}

fn location(line: &str) -> Option<(&str, u32, u32)> {
    static LOCATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        // Preserve spaces after an absolute root, rustc arrow or MSBuild
        // project number. Otherwise don't swallow a diagnostic's prose.
        regex::Regex::new(
            r#"(?ix)
            (?:^|\s)(?:\d+>)?
            (?:
                (?:-->\s+|")(.+?\.[a-z0-9_]+)"?
                | ((?:(?:[a-z]:[\\/]|/|\\\\).+?|[^\s()]+)\.[a-z0-9_]+)
            )
            [:(](\d+)(?:[:,](\d+))?
        "#,
        )
        .expect("source diagnostic")
    });
    let found = LOCATION.captures(line)?;
    Some((
        found.get(1).or_else(|| found.get(2))?.as_str(),
        found.get(3)?.as_str().parse().ok()?,
        found
            .get(4)
            .and_then(|v| v.as_str().parse().ok())
            .unwrap_or(1),
    ))
}

fn commands(argv: &[String], launch: &[String]) -> String {
    let display = |args: &[String]| {
        args.iter()
            .map(|arg| {
                if !arg.is_empty()
                    && arg
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_./:".contains(c))
                {
                    arg.clone()
                } else {
                    format!("{arg:?}")
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    if launch.is_empty() {
        display(argv)
    } else {
        format!("{} then {}", display(argv), display(launch))
    }
}

fn run_name(job: &Job) -> String {
    let label = job
        .invocation
        .as_ref()
        .map_or(&job.program, |run| &run.action.label);
    let now = job
        .finished
        .unwrap_or_else(|| u64::try_from(jiff::Timestamp::now().as_second()).unwrap_or_default());
    let start = i64::try_from(job.started)
        .ok()
        .and_then(|s| jiff::Timestamp::from_second(s).ok())
        .map_or_else(String::new, |t| {
            jiff::tz::TimeZone::system()
                .to_datetime(t)
                .strftime("%H:%M:%S")
                .to_string()
        });
    format!(
        "{start}   {label}   {}   {}s",
        if job.launched && job.state == "running" {
            "app running"
        } else {
            &job.state
        },
        now.saturating_sub(job.started)
    )
}
impl Controls {
    pub(crate) fn root(&self) -> std::borrow::Cow<'_, str> {
        deck_protocol::paths::display_path(&self.checkout.path)
    }

    pub(crate) fn new(
        target: Target,
        checkout: Checkout,
        connection: gpui_kit::WeakEntity<crate::connection::Connection>,
    ) -> Self {
        Self {
            target,
            checkout,
            model: Bar::default(),
            jobs: Vec::new(),
            selected: None,
            connection,
            more: false,
            scroll: ScrollHandle::new(),
            discarded: 0,
            layout: std::rc::Rc::default(),
            #[cfg(windows)]
            visible_log: VisibleLog::default(),
            bytes: Vec::new(),
            offset: 0,
            notice: String::new(),
            busy: false,
            readers: std::collections::BTreeMap::new(),
            confirmation: None,
        }
    }
    pub(crate) fn reconnect(&mut self, target: Target, cx: &mut Context<'_, Self>) {
        self.target = target;
        self.readers.clear();
        if let Some(id) = self.selected.clone() {
            self.pick(id, cx);
        }
        self.refresh(cx);
    }
    fn refresh(&mut self, cx: &mut Context<'_, Self>) {
        self.submit(Request::Read, cx);
    }
    fn submit(&mut self, request: Request, cx: &mut Context<'_, Self>) {
        if self.busy {
            return;
        }
        self.confirmation = None;
        self.busy = true;
        self.notice.clear();
        cx.notify();
        let project = self.checkout.project.id.clone();
        let target = self.target.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut link = target.connect()?;
                    let reply = link.call(Command::Project { project, request })?;
                    let jobs = if matches!(reply, Reply::Bar(_)) {
                        Some(link.call(Command::Jobs)?)
                    } else {
                        None
                    };
                    Ok::<_, anyhow::Error>((reply, jobs))
                })
                .await;
            let _closed = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok((Reply::Bar(controls), Some(Reply::Jobs(jobs)))) => {
                        this.checkout.path.clone_from(&controls.checkout);
                        this.model = *controls;
                        let recent = jobs.into_iter().rev().filter(|j| {
                            j.invocation
                                .as_ref()
                                .is_some_and(|i| i.project == this.checkout.project.id)
                        });
                        if let Some(id) =
                            merge_runs(&mut this.jobs, recent, this.selected.as_deref())
                        {
                            this.pick(id, cx);
                        }
                        // Several apps may already be running on reconnect.
                        for job in &this.jobs {
                            if job.state == "running"
                                && this
                                    .readers
                                    .get(&job.id)
                                    .is_none_or(gpui_kit::Task::is_ready)
                            {
                                if this.selected.as_ref() == Some(&job.id) {
                                    this.bytes.clear();
                                    this.offset = 0;
                                }
                                let reader = this.read_log(job.id.clone(), cx);
                                this.readers.insert(job.id.clone(), reader);
                            }
                        }
                    }
                    Ok((Reply::Job(job), _)) => {
                        this.open_output(cx);
                        this.started(job, cx);
                    }
                    Ok((Reply::Opened(id), _)) => crate::open_at(this.target.clone(), Some(id), cx),
                    Ok(_) => this.notice = "Unexpected project reply".into(),
                    Err(error) => this.notice = format!("{error:#}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // The host also announces a run to the client that started it. Either
    // the announcement or the command reply can arrive first.
    pub(crate) fn started(&mut self, job: Job, cx: &mut Context<'_, Self>) {
        if job
            .invocation
            .as_ref()
            .is_none_or(|i| i.project != self.checkout.project.id)
        {
            return;
        }
        if let Some(id) = merge_runs(&mut self.jobs, [job], self.selected.as_deref()) {
            self.pick(id, cx);
            cx.notify();
        }
    }

    fn pick(&mut self, id: String, cx: &mut Context<'_, Self>) {
        #[cfg(windows)]
        self.visible_log.set(None);
        self.selected = Some(id.clone());
        self.discarded = 0;
        self.layout = std::rc::Rc::default();
        self.scroll.scroll_to_bottom();
        self.bytes.clear();
        self.offset = 0;
        self.readers.retain(|_, reader| !reader.is_ready());
        // Replacing the task cancels any earlier read for this same job.
        let reader = self.read_log(id.clone(), cx);
        self.readers.insert(id, reader);
        cx.notify();
    }

    fn read_log(&self, id: String, cx: &mut Context<'_, Self>) -> gpui_kit::Task<()> {
        let target = self.target.clone();
        cx.spawn(async move |this, cx| {
            let mut link = None;
            let mut offset = 0;
            loop {
                let job = id.clone();
                let host = target.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let mut connection = match link {
                            Some(link) => link,
                            None => host.connect()?,
                        };
                        let Reply::Log { job, bytes, more } =
                            connection.call(Command::Log { job, offset })?
                        else {
                            anyhow::bail!("expected output")
                        };
                        Ok::<_, anyhow::Error>((connection, job, bytes, more))
                    })
                    .await;
                let Ok(Some((connection, more))) = this.update(cx, |this, cx| {
                    if let Ok((_, job, _, _)) = &result
                        && job.state != "running"
                        && this
                            .jobs
                            .iter()
                            .any(|old| old.id == job.id && old.state == "running")
                    {
                        if job.invocation.as_ref().is_some_and(|i| i.action.configure)
                            && this.confirmation.is_none()
                        {
                            this.refresh(cx);
                        }
                        if job.state != "succeeded" {
                            this.notice = run_name(job);
                        }
                    }
                    match result {
                        Ok((connection, job, bytes, more)) => {
                            let running = job.state == "running";
                            let record = this.jobs.iter_mut().find(|j| j.id == id)?;
                            if record.state == "running"
                                && (!running || job.launched && !record.launched)
                            {
                                *record = job;
                                cx.notify();
                            }
                            offset += bytes.len() as u64;
                            if this.selected.as_ref() != Some(&id) {
                                return (record.state == "running").then_some((connection, false));
                            }
                            if !bytes.is_empty() {
                                this.bytes.extend(bytes);
                                if this.bytes.len() > 512 * 1024 {
                                    this.discarded +=
                                        this.bytes
                                            .drain(..this.bytes.len() - 512 * 1024)
                                            .filter(|byte| *byte == b'\n')
                                            .count() as u64;
                                }
                                this.offset = offset;
                            }
                            // The selected log shows a running clock even during quiet builds.
                            cx.notify();
                            (more || running).then_some((connection, more))
                        }
                        Err(error) => {
                            this.notice = format!("Reading output: {error:#}");
                            cx.notify();
                            None
                        }
                    }
                }) else {
                    return;
                };
                link = Some(connection);
                if !more {
                    cx.background_executor()
                        .timer(Duration::from_millis(400))
                        .await;
                }
            }
        })
    }

    fn stop(&self, id: String, cx: &mut Context<'_, Self>) {
        let target = self.target.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { target.connect()?.call(Command::Cancel(id)) })
                .await;
            if let Err(error) = result {
                let _closed = this.update(cx, |this, cx| {
                    this.notice = format!("{error:#}");
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn run(&mut self, request: Request, _: &mut Window, cx: &mut Context<'_, Self>) {
        let (commands, confirm) = match &request {
            Request::Run { key, .. } => {
                let Some(action) = self.model.actions.get(key) else {
                    return;
                };
                (
                    commands(&action.argv, &action.launch),
                    action.confirm || !self.model.trusted,
                )
            }
            Request::Discover(_) => {
                let text = self
                    .model
                    .selectors
                    .values()
                    .filter(|m| !m.discover.is_empty())
                    .map(|m| commands(&m.discover, &[]))
                    .chain(self.model.actions.iter().map(|(key, a)| {
                        format!(
                            "{}  {}",
                            a.label,
                            commands(
                                self.model.templates.get(key).unwrap_or(&a.argv),
                                self.model.launches.get(key).unwrap_or(&a.launch)
                            )
                        )
                    }))
                    .collect::<Vec<_>>()
                    .join("\n");
                (text, true)
            }
            _ => return self.submit(request, cx),
        };
        if !confirm {
            return self.submit(request, cx);
        }
        let trust = matches!(request, Request::Discover(_));
        let prompt = if trust {
            "Trust these project actions and refresh choices?"
        } else {
            "Run this command?"
        };
        let detail = format!(
            "{}\n{}\n{commands}",
            self.target.name(),
            deck_protocol::paths::display_path(&self.checkout.path)
        );
        self.confirmation = Some((format!("{prompt}\n{detail}"), request));
        cx.notify();
    }

    fn picker(
        &self,
        key: &str,
        menu: &deck_protocol::actions::Selector,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let weak = cx.entity().downgrade();
        let revision = self.model.revision.clone();
        let label = menu
            .choices
            .iter()
            .find(|c| Some(&c.value) == menu.selected.as_ref())
            .map_or_else(
                || format!("Choose {key}"),
                |c| {
                    if self.model.actions.contains_key(key) {
                        c.label.clone()
                    } else {
                        format!("{key}  {}", c.label)
                    }
                },
            );
        let choices = menu.choices.clone();
        let key = key.to_owned();
        style::selector(gpui_kit::SharedString::from(format!("select-{key}")))
            .disabled(self.busy || choices.is_empty())
            .tooltip(format!("Select {key}"))
            .label(label)
            .dropdown_menu(move |mut menu, _, _| {
                for choice in &choices {
                    let weak = weak.clone();
                    let request = Request::Select {
                        revision: revision.clone(),
                        key: key.clone(),
                        value: choice.value.clone(),
                    };
                    menu = menu.item(PopupMenuItem::new(choice.label.clone()).on_click(
                        move |_, _, cx| {
                            let _closed =
                                weak.update(cx, |this, cx| this.submit(request.clone(), cx));
                        },
                    ));
                }
                menu
            })
    }

    fn open_output(&self, cx: &mut Context<'_, Self>) {
        let command = Command::Open {
            project: self.checkout.project.id.clone(),
            kind: deck_protocol::SurfaceKind::Output,
        };
        let _closed = self.connection.update(cx, |connection, cx| {
            connection.open(command, None, cx);
        });
    }

    #[cfg(windows)]
    pub(crate) fn visible_output(&self) -> Option<String> {
        let (offset, first, count) = self.visible_log.get()?;
        if self.offset != offset || count == 0 {
            return None;
        }
        let log = String::from_utf8_lossy(&self.bytes);
        Some(
            log.lines()
                .skip(first)
                .take(count)
                .flat_map(|line| line.chars().chain(['\n']))
                .take(1024)
                .collect(),
        )
    }

    pub(crate) fn logs(&self, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let active = self
            .jobs
            .iter()
            .find(|job| Some(&job.id) == self.selected.as_ref());
        let jobs = self.jobs.clone();
        let weak = cx.entity().downgrade();
        let mut header = style::toolbar().gap_2().child(
            style::selector("pick-run")
                .label(active.map_or_else(|| "No runs".into(), run_name))
                .dropdown_menu(move |mut menu, _, _| {
                    for job in &jobs {
                        let id = job.id.clone();
                        let weak = weak.clone();
                        menu = menu.item(PopupMenuItem::new(run_name(job)).on_click(
                            move |_, _, cx| {
                                let _closed = weak.update(cx, |this, cx| this.pick(id.clone(), cx));
                            },
                        ));
                    }
                    menu
                }),
        );
        if let Some(job) = active
            && let Some(run) = &job.invocation
        {
            let request = Request::Run {
                revision: run.revision.clone(),
                key: run.key.clone(),
            };
            header = header
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(style::muted())
                        .font_family(crate::grid_view::font_family())
                        .text_size(crate::grid_view::font_size(cx))
                        .child(commands(&run.action.argv, &run.action.launch)),
                )
                .child(
                    style::quiet("rerun")
                        .disabled(
                            job.state == "running"
                                || self.busy
                                || self.model.revision != run.revision,
                        )
                        .label("Rerun")
                        .icon(IconName::RotateCw)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.run(request.clone(), window, cx);
                        })),
                );
        }
        let log = String::from_utf8_lossy(&self.bytes);
        let mut list = v_flex()
            .px_3()
            .font_family(crate::grid_view::font_family())
            .text_size(crate::grid_view::font_size(cx));
        let first = log.lines().count().saturating_sub(600);
        let first_line = self.discarded + first as u64;
        let truncated = first > 0 || self.offset > self.bytes.len() as u64;
        if truncated {
            list = list.child(div().flex_none().h(px(22.)).child("Showing recent output"));
        }
        for (index, line) in log.lines().skip(first).enumerate() {
            let row = div().id(("log", index)).child(line.to_owned());
            if let Some((path, line, column)) = location(line) {
                let target = self.target.clone();
                let path = if path.starts_with('/')
                    || path.starts_with(r"\\")
                    || path.as_bytes().get(1) == Some(&b':')
                {
                    path.to_owned()
                } else {
                    crate::file_ops::join(&self.checkout.path, path)
                };
                list = list.child(row.cursor_pointer().text_color(style::accent()).on_click(
                    move |_, _, cx| crate::edit_at(target.clone(), path.clone(), line, column, cx),
                ));
            } else {
                list = list.child(row);
            }
        }
        let layout = self.layout.clone();
        let scroll = self.scroll.clone();
        let retain = gpui_kit::canvas(
            move |_, _, _| {
                if !style::at_bottom(&scroll) {
                    let mut offset = scroll.offset();
                    offset.y = layout.borrow().retained_offset(first_line, offset.y);
                    scroll.set_offset(offset);
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0();
        let layout = self.layout.clone();
        #[cfg(windows)]
        let (visible, scroll, offset) =
            (self.visible_log.clone(), self.scroll.clone(), self.offset);
        let list = list.on_children_prepainted(move |rows, _, _| {
            let rows = rows.get(usize::from(truncated)..).unwrap_or_default();
            let mut layout = layout.borrow_mut();
            layout.first = first_line;
            layout.tops.clear();
            if let Some(origin) = rows.first() {
                layout
                    .tops
                    .extend(rows.iter().map(|row| row.top() - origin.top()));
            }
            #[cfg(windows)]
            {
                let bounds = scroll.bounds();
                let start = rows.partition_point(|row| row.bottom() <= bounds.top());
                let end = rows.partition_point(|row| row.top() < bounds.bottom());
                let start = start.max(end.saturating_sub(12));
                visible.set(Some((offset, first + start, end.saturating_sub(start))));
            }
        });
        style::page()
            .child(header)
            .child(retain)
            .child(style::follow_tail(&self.scroll))
            .child(style::scrollable("logs", &self.scroll, list))
    }
}

impl Render for Controls {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let mut row = h_flex()
            .gap_1()
            .px_2()
            .py_1()
            .bg(style::hover())
            .text_color(style::foreground());
        if let Some(branch) = &self.model.branch {
            row = row.child(
                style::quiet("branch")
                    .label(branch.clone())
                    .icon(IconName::GitBranch)
                    .tooltip("Git")
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(crate::workspace::NewGit), cx);
                    }),
            );
        }
        let mut extra = None;
        let mut buttons = h_flex().gap_1().flex_wrap();
        if self.model.pending {
            buttons = buttons.child("Configure pending");
        }
        for (key, menu) in &self.model.selectors {
            if self
                .model
                .actions
                .get(key)
                .is_none_or(|action| action.confirm && !self.more)
            {
                buttons = buttons.child(self.picker(key, menu, cx));
            }
        }
        let mut actions = self.model.actions.iter().collect::<Vec<_>>();
        actions.sort_by_key(|(_, action)| !action.configure);
        for (key, action) in actions {
            if !self.more && action.confirm {
                continue;
            }
            let request = Request::Run {
                revision: self.model.revision.clone(),
                key: key.clone(),
            };
            let mut group = h_flex().flex_none().gap_1().child(
                style::outlined(gpui_kit::SharedString::from(format!("action-{key}")))
                    .label(action.label.clone())
                    .disabled(action.argv.is_empty() || self.busy)
                    .tooltip(commands(&action.argv, &action.launch))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.run(request.clone(), window, cx);
                    })),
            );
            if let Some(menu) = self.model.selectors.get(key) {
                group = group.child(self.picker(key, menu, cx));
            }
            buttons = buttons.child(group);
        }
        if self.more {
            extra = Some(buttons.bg(style::hover()).px_2().py_1());
            row = row.child(div().flex_1());
        } else {
            row = row.child(buttons.flex_1().min_w_0());
        }
        if !self.model.actions.is_empty() {
            row = row.child(
                style::quiet("more")
                    .icon(if self.more {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronUp
                    })
                    .label(if self.more { "Less" } else { "More" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.more = !this.more;
                        cx.notify();
                    })),
            );
            if self.more || !self.model.trusted {
                row = row.child(
                    style::outlined("discover")
                        .label(if self.model.trusted {
                            "Refresh choices"
                        } else {
                            "Trust actions"
                        })
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.run(Request::Discover(this.model.revision.clone()), window, cx);
                        })),
                );
            }
        }
        for job in self.jobs.iter().filter(|j| j.state == "running") {
            let id = job.id.clone();
            row = row.child(
                style::action(gpui_kit::SharedString::from(format!("stop-{id}")))
                    .label(if job.launched { "Stop app" } else { "Stop" })
                    .tooltip(run_name(job))
                    .on_click(cx.listener(move |this, _, _, cx| this.stop(id.clone(), cx))),
            );
        }
        row = row
            .child(crate::transfers::bar(window, cx))
            .child(
                style::quiet("output")
                    .label("Output")
                    .icon(IconName::PanelBottom)
                    .on_click(cx.listener(|this, _, _, cx| this.open_output(cx))),
            )
            .child(
                style::icon_button(cx, "reload-actions", IconName::RefreshCw, "Refresh project")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            );
        v_flex()
            .flex_none()
            .text_sm()
            .text_color(style::foreground())
            .children(extra)
            .when_some(self.confirmation.clone(), |panel, (question, request)| {
                panel.child(
                    v_flex()
                        .bg(style::hover())
                        .p_3()
                        .gap_2()
                        .child(style::capped(
                            "confirm-command",
                            px(210.),
                            question,
                            window,
                            cx,
                        ))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    style::action("accept-run")
                                        .label(if matches!(request, Request::Discover(_)) {
                                            "Trust and refresh"
                                        } else {
                                            "Run"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.submit(request.clone(), cx);
                                        })),
                                )
                                .child(style::quiet("deny-run").label("Cancel").on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.confirmation = None;
                                        cx.notify();
                                    }),
                                )),
                        ),
                )
            })
            .when(!self.notice.is_empty(), |panel| {
                panel.child(div().p_2().child(self.notice.clone()))
            })
            .child(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn announcements_and_refreshes_follow_a_live_run_once_in_either_order() {
        let job = |id: &str, started, state: &str| Job {
            id: id.into(),
            started,
            state: state.into(),
            program: "build".into(),
            project: "test".into(),
            exit: None,
            invocation: None,
            finished: None,
            launched: false,
        };
        let previous = job("old", 1, "succeeded");
        let live = job("new", 2, "running");
        for broadcast_first in [true, false] {
            let mut runs = vec![previous.clone()];
            let first = if broadcast_first {
                vec![live.clone()]
            } else {
                vec![previous.clone(), live.clone()]
            };
            assert_eq!(
                merge_runs(&mut runs, first, Some("old")).as_deref(),
                Some("new")
            );
            assert_eq!(merge_runs(&mut runs, [previous.clone()], Some("new")), None);
            assert_eq!(runs[0], live);
            runs[0].state = "succeeded".into();
            assert_eq!(merge_runs(&mut runs, [live.clone()], Some("new")), None);
            assert_eq!(runs[0].state, "succeeded");
            assert_eq!(runs.len(), 2);
        }
    }

    #[test]
    fn running_apps_keep_their_stop_button_across_builds_and_refreshes() {
        let app = Job {
            id: "app".into(),
            started: 1,
            state: "running".into(),
            program: "app".into(),
            project: "test".into(),
            exit: None,
            invocation: None,
            finished: None,
            launched: true,
        };
        let build = Job {
            id: "build".into(),
            started: 100,
            launched: false,
            ..app.clone()
        };
        let old = (2..90).rev().map(|started| Job {
            id: started.to_string(),
            started,
            state: "succeeded".into(),
            ..build.clone()
        });
        let mut runs = Vec::new();
        let snapshot = std::iter::once(build.clone())
            .chain(old)
            .chain([app.clone()]);
        assert_eq!(
            merge_runs(&mut runs, snapshot, None).as_deref(),
            Some("build")
        );
        assert_eq!(runs.len(), 64);
        assert_eq!(runs[..2], [build, app]);
    }

    #[test]
    fn rolling_log_keeps_wrapped_lines_in_place_until_evicted() {
        let mut layout = LogLayout {
            first: 0,
            tops: vec![px(0.), px(44.), px(66.)],
        };
        assert_eq!(layout.retained_offset(1, -px(70.)), -px(48.));
        layout.first = 500;
        assert_eq!(layout.retained_offset(501, -px(70.)), -px(26.));
        assert_eq!(layout.retained_offset(502, -px(70.)), -px(4.));
        assert_eq!(layout.retained_offset(510, -px(70.)), px(0.));
    }

    #[test]
    fn diagnostics_have_one_based_columns() {
        assert_eq!(location(" --> src/a.rs:21:14"), Some(("src/a.rs", 21, 14)));
        assert_eq!(
            location(r"C:\dir\b.cpp(32,7): error"),
            Some((r"C:\dir\b.cpp", 32, 7))
        );
        for path in [
            r"C:\My Project\b.cpp",
            "/home/test/My Project/ü.rs",
            "src/new file.rs",
        ] {
            assert_eq!(
                location(&format!(" --> {path}:21:14")),
                Some((path, 21, 14))
            );
        }
        assert_eq!(
            location(r"1>C:\My Project\b.cpp(32,7): error"),
            Some((r"C:\My Project\b.cpp", 32, 7))
        );
    }
}

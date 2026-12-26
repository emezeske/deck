//! Local run selection, log viewport and controls. Jobs live on the host.
use crate::{style, workspace::Target};
use anyhow::Context as _;
use deck_protocol::{
    actions::{Action, Bar, Request},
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

struct Sent {
    /// The bar as reloaded after the host refused a stale request.
    bar: Option<Box<Bar>>,
    result: anyhow::Result<Reply>,
}

/// The same request against a reloaded bar, if it still means what the reader
/// clicked. `shown` is the action as it was displayed.
fn renew(request: &Request, shown: Option<&Action>, fresh: &Bar) -> Option<Request> {
    let revision = fresh.revision.clone();
    match request {
        Request::Run { key, .. } if shown.is_some() && fresh.actions.get(key) == shown => {
            Some(Request::Run {
                key: key.clone(),
                revision,
            })
        }
        Request::Select { key, value, .. }
            if fresh
                .selectors
                .get(key)
                .is_some_and(|menu| menu.choices.iter().any(|c| c.value == *value)) =>
        {
            Some(Request::Select {
                key: key.clone(),
                value: value.clone(),
                revision,
            })
        }
        _ => None,
    }
}

/// An agent's commit or another window can change the project after the bar was
/// read. Every request then carries a stale revision, Configure included, so
/// the bar must reload itself or no button works again.
///
/// The outer error of `call` is a broken exchange, whose request may have
/// taken effect. Only a refusal, the inner error, is safe to send again.
fn send(
    request: &Request,
    shown: Option<&Action>,
    mut call: impl FnMut(Request) -> anyhow::Result<anyhow::Result<Reply>>,
) -> anyhow::Result<Sent> {
    let refusal = match call(request.clone())? {
        Ok(reply) => {
            return Ok(Sent {
                bar: None,
                result: Ok(reply),
            });
        }
        Err(refusal) => refusal,
    };
    let (Request::Select { revision, .. } | Request::Run { revision, .. }) = request else {
        return Err(refusal);
    };
    let Reply::Bar(fresh) = call(Request::Read)?
        .with_context(|| format!("{refusal:#}. Reloading the project's choices"))?
    else {
        anyhow::bail!("unexpected project reply");
    };
    if fresh.revision == *revision {
        return Err(refusal);
    }
    let result = match renew(request, shown, &fresh) {
        Some(renewed) => call(renewed)?,
        None => Err(anyhow::anyhow!(
            "The project changed, so nothing was run or selected. Check the updated choices and try again."
        )),
    };
    Ok(Sent {
        bar: Some(fresh),
        result,
    })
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
        self.submit(Request::Read, None, cx);
    }
    /// `shown` is the action the reader saw when choosing to run it.
    fn submit(&mut self, request: Request, shown: Option<Action>, cx: &mut Context<'_, Self>) {
        if self.busy {
            return;
        }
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
                    let sent = send(&request, shown.as_ref(), |request| {
                        let project = project.clone();
                        let reply = link.call(Command::Project { project, request });
                        match reply {
                            Err(error) if link.incomplete() => Err(error),
                            reply => Ok(reply),
                        }
                    })?;
                    let jobs = if matches!(sent.result, Ok(Reply::Bar(_))) {
                        Some(link.call(Command::Jobs)?)
                    } else {
                        None
                    };
                    Ok::<_, anyhow::Error>((sent, jobs))
                })
                .await;
            let _closed = this.update(cx, |this, cx| {
                this.busy = false;
                let result = result.and_then(|(sent, jobs)| {
                    if let Some(fresh) = sent.bar {
                        this.checkout.path.clone_from(&fresh.checkout);
                        this.model = *fresh;
                    }
                    Ok((sent.result?, jobs))
                });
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
                        if job.invocation.as_ref().is_some_and(|i| i.action.configure) {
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

    pub(crate) fn shortcut(
        &mut self,
        event: &gpui_kit::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let [letter] = event.keystroke.key.as_bytes() else {
            return;
        };
        let Some((key, _)) = self
            .model
            .shortcuts
            .iter()
            .find(|(_, shortcut)| **shortcut == char::from(*letter))
        else {
            return;
        };
        cx.stop_propagation();
        if !event.is_held {
            self.run(key.clone(), window, cx);
        }
    }

    fn run(&mut self, key: String, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(action) = self.model.actions.get(&key) else {
            return;
        };
        if self.busy {
            return;
        }
        if action.argv.is_empty() {
            self.notice = format!(
                "{} needs a target. Check the project settings and configure the build.",
                action.label
            );
            cx.notify();
            return;
        }
        let request = Request::Run {
            key,
            revision: self.model.revision.clone(),
        };
        let shown = Some(action.clone());
        if !action.confirm {
            return self.submit(request, shown, cx);
        }
        let detail = format!(
            "{}\n{}\n{}",
            self.target.name(),
            self.root(),
            commands(&action.argv, &action.launch),
        );
        let weak = cx.entity().downgrade();
        style::confirm(
            "Run this command?",
            "Run",
            move || div().child(detail.clone()),
            window,
            cx,
            move |_, cx| {
                let _closed = weak.update(cx, |this, cx| this.submit(request, shown, cx));
            },
        );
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
            .map_or_else(|| format!("Choose {key}"), |c| c.label.clone());
        let choices = menu.choices.clone();
        let key = key.to_owned();
        style::icon_selector(cx, gpui_kit::SharedString::from(format!("select-{key}")))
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
                            let _closed = weak.update(cx, |this, cx| {
                                this.submit(request.clone(), None, cx);
                            });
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
            style::selector(cx, "pick-run")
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
            let key = run.key.clone();
            header = header
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(style::muted())
                        .map(|view| crate::grid_view::code_font(view, cx))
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
                            this.run(key.clone(), window, cx);
                        })),
                );
        }
        let log = String::from_utf8_lossy(&self.bytes);
        let font_size = crate::grid_view::font_size(cx);
        let line_height = font_size * 1.5;
        let mut list = v_flex()
            .px_3()
            .map(|view| crate::grid_view::code_font(view, cx))
            .text_size(font_size)
            .line_height(line_height);
        let first = log.lines().count().saturating_sub(600);
        let first_line = self.discarded + first as u64;
        let truncated = first > 0 || self.offset > self.bytes.len() as u64;
        if truncated {
            list = list.child(div().flex_none().h(px(22.)).child("Showing recent output"));
        }
        let mut lines = log.lines().skip(first).enumerate().peekable();
        let mut blanks = Vec::new();
        while let Some((index, line)) = lines.next() {
            // GPUI drops whitespace-only selections when joining text runs.
            // Keep intentional blank lines with their preceding text.
            let mut text = line.to_owned();
            let mut count = 0;
            while let Some((_, blank)) = lines.next_if(|(_, s)| s.trim().is_empty()) {
                text.push('\n');
                text.push_str(blank);
                count += 1;
            }
            blanks.push(count);
            // A rolling log must not transfer a selection to a replacement row.
            let number = first_line + index as u64;
            let row =
                gpui_kit::base::SelectableText::new(("log", number), text).document_order(number);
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
                list = list.child(
                    div()
                        .id(("diagnostic", number))
                        .child(row)
                        .cursor_pointer()
                        .text_color(style::accent())
                        .on_click(move |event, window, cx| {
                            if crate::reading::activates_link(event)
                                && !gpui_kit::base::TextSelection::has_selection(window, cx)
                            {
                                crate::edit_at(target.clone(), path.clone(), line, column, cx);
                            }
                        }),
                );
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
            let origin = rows.first().map_or(px(0.), gpui_kit::Bounds::top);
            // Retention and visible text use logical line numbers even when
            // one wrapped text run ends in several blank lines.
            for (row, &count) in rows.iter().zip(&blanks) {
                layout.tops.push(row.top() - origin);
                for n in (1..=count).rev() {
                    layout.tops.push(row.bottom() - origin - line_height * n);
                }
            }
            #[cfg(windows)]
            {
                let bounds = scroll.bounds();
                let start = layout
                    .tops
                    .partition_point(|y| origin + *y <= bounds.top())
                    .saturating_sub(1);
                let end = layout
                    .tops
                    .partition_point(|y| origin + *y < bounds.bottom());
                let start = start.max(end.saturating_sub(12));
                visible.set(Some((offset, first + start, end.saturating_sub(start))));
            }
        });
        let document = match &self.selected {
            Some(job) => list.id(gpui_kit::SharedString::from(job.clone())),
            None => list.id("empty-log"),
        };
        style::page()
            .child(header)
            .child(retain)
            .child(style::follow_tail(&self.scroll))
            .child(style::scrollable(
                "logs",
                &self.scroll,
                crate::reading::copyable(document),
            ))
    }
}

impl Render for Controls {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        // Wrap complete controls together. A fixed-height button aligns the
        // branch and tools with the other items on their respective lines.
        let strip = || {
            h_flex()
                .w_full()
                .flex_wrap()
                .gap_x_1()
                .gap_y_1()
                .px_2()
                .py_1()
                .bg(style::hover())
        };
        let mut row = strip();
        if self.busy && self.model.revision.is_empty() {
            row = row.child(
                div()
                    .px_1()
                    .text_color(style::muted())
                    .child("Loading project…"),
            );
        }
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
        for (key, menu) in &self.model.selectors {
            if !self.model.actions.contains_key(key) {
                row = row.child(self.picker(key, menu, cx));
            }
        }
        // Move the actions and utility icons together before splitting them.
        let mut buttons = h_flex().flex_grow(1.).max_w_full().flex_wrap().gap_1();
        let mut extra = strip();
        let mut has_extra = false;
        let mut actions = self.model.actions.iter().collect::<Vec<_>>();
        actions.sort_by_key(|(_, action)| !action.configure);
        for (key, action) in actions {
            if action.confirm {
                has_extra = true;
                if !self.more {
                    continue;
                }
            }
            let action_key = key.clone();
            let mut hint = commands(&action.argv, &action.launch);
            if let Some(letter) = self.model.shortcuts.get(key) {
                hint = format!("Alt+{}  {hint}", letter.to_ascii_uppercase());
            }
            let mut group = h_flex().flex_none().child(
                style::outlined(cx, gpui_kit::SharedString::from(format!("action-{key}")))
                    .label(action.label.clone())
                    .disabled(action.argv.is_empty() || self.busy)
                    .tooltip(hint)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.run(action_key.clone(), window, cx);
                    })),
            );
            if let Some(menu) = self.model.selectors.get(key)
                && !menu.choices.is_empty()
            {
                group = group.child(self.picker(key, menu, cx));
            }
            if action.confirm {
                extra = extra.child(group);
            } else {
                buttons = buttons.child(group);
            }
        }
        for job in self.jobs.iter().filter(|j| j.state == "running") {
            let id = job.id.clone();
            buttons = buttons.child(
                style::action(gpui_kit::SharedString::from(format!("stop-{id}")))
                    .label(if job.launched { "Stop app" } else { "Stop" })
                    .tooltip(run_name(job))
                    .on_click(cx.listener(move |this, _, _, cx| this.stop(id.clone(), cx))),
            );
        }
        // A reload can show or hide this between two clicks. After the buttons,
        // it cannot move another one under the pointer.
        if self.model.pending {
            buttons = buttons.child(
                div()
                    .px_1()
                    .self_center()
                    .text_color(style::muted())
                    .child("Unconfigured"),
            );
        }
        let mut tools = h_flex().flex_none().ml_auto().gap_1();
        if has_extra {
            tools = tools.child(
                style::icon_button(
                    cx,
                    "more",
                    if self.more {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronUp
                    },
                    if self.more {
                        "Hide extra actions"
                    } else {
                        "More actions"
                    },
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.more = !this.more;
                    cx.notify();
                })),
            );
        }
        tools = tools
            .child(
                style::icon_button(cx, "output", IconName::PanelBottom, "Output")
                    .on_click(cx.listener(|this, _, _, cx| this.open_output(cx))),
            )
            .child(
                style::icon_button(
                    cx,
                    "reload-actions",
                    IconName::RefreshCw,
                    "Refresh project and choices",
                )
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, _, cx| this.submit(Request::Refresh, None, cx))),
            );
        row = row.child(
            buttons
                .child(crate::transfers::bar(window, cx))
                .child(tools),
        );
        v_flex()
            .flex_none()
            .text_sm()
            .text_color(style::foreground())
            .when(has_extra && self.more, |panel| panel.child(extra))
            .when(!self.notice.is_empty(), |panel| {
                panel.child(div().p_2().child(self.notice.clone()))
            })
            .child(row)
    }
}

#[cfg(feature = "test-support")]
pub(crate) fn test_only_shortcuts(
    workspace: &gpui_kit::Entity<crate::workspace::Workspace>,
    client: &gpui_kit::Entity<crate::connection::Connection>,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    use gpui_kit::{AppContext as _, Keystroke, component::WindowExt as _};
    // Confirmation exercises real dispatch without contacting a host.
    let controls = cx.new(|_| {
        let mut controls = test_only_controls(client);
        for (key, letter) in [("build", 'b'), ("test", 't'), ("run", 'g')] {
            controls.model.shortcuts.insert(key.into(), letter);
            controls.model.actions.insert(
                key.into(),
                Action {
                    label: key.into(),
                    argv: vec![key.into()],
                    confirm: true,
                    launch: vec![],
                    configure: false,
                    terminal: false,
                    timeout_seconds: 10,
                },
            );
        }
        controls
    });
    workspace.update(cx, |view, cx| view.test_only_set_controls(controls, cx));
    window.draw(cx).clear(cx);
    for key in ["alt-b", "alt-t", "alt-g"] {
        let started = std::time::Instant::now();
        window.dispatch_keystroke(Keystroke::parse(key).expect("valid shortcut"), cx);
        assert!(
            window.has_active_dialog(cx),
            "{key} did not reach the project action"
        );
        window.draw(cx).clear(cx);
        if deck_protocol::profiling() {
            tracing::info!(key, elapsed = ?started.elapsed(), "action shortcut to confirmation draw");
        }
        window.dispatch_keystroke(Keystroke::parse(key).expect("valid shortcut"), cx);
        window.close_dialog(cx);
        assert!(
            !window.has_active_dialog(cx),
            "shortcut escaped a modal dialog"
        );
        window.draw(cx).clear(cx);
    }
}

#[cfg(feature = "test-support")]
fn test_only_controls(client: &gpui_kit::Entity<crate::connection::Connection>) -> Controls {
    let checkout = Checkout {
        path: "test".into(),
        project: deck_protocol::control::Project {
            id: "project".into(),
            name: "project".into(),
            worktree: "main".into(),
            remote: None,
        },
    };
    Controls::new(Target::Local, checkout, client.downgrade())
}

#[cfg(feature = "test-support")]
pub(crate) fn test_only_log(client: &gpui_kit::Entity<crate::connection::Connection>) -> Controls {
    let mut controls = test_only_controls(client);
    controls.bytes = format!("{}{TEST_ONLY_OUTPUT}\n", "compiling\n".repeat(600)).into_bytes();
    controls.offset = controls.bytes.len() as u64;
    controls
}

#[cfg(feature = "test-support")]
pub(crate) const TEST_ONLY_OUTPUT: &str = "src/main.rs:12:3: warning\n\n  check this";

#[cfg(feature = "test-support")]
pub(crate) fn test_only_output(
    controls: &gpui_kit::Entity<Controls>,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) {
    use gpui_kit::{base::TextSelection, point};
    let expected = TEST_ONLY_OUTPUT;
    let started = std::time::Instant::now();
    window.draw(cx).clear(cx);
    window.draw(cx).clear(cx);
    let draw = started.elapsed();
    let log = controls.read(cx);
    let bounds = log.scroll.bounds();
    let layout = log.layout.borrow();
    let tops = &layout.tops;
    assert_eq!(tops.len(), 600);
    let height = tops[1] - tops[0];
    let span = tops[599] - tops[597];
    drop(layout);
    let start = point(
        bounds.left() + px(12.),
        bounds.bottom() - span - height * 0.5,
    );
    let end = point(start.x + px(180.), bounds.bottom() - height * 0.5);
    // Starting and finishing on the same clickable diagnostic is a drag,
    // even though both events hit its link.
    crate::connection::test_ui::drag(start, point(start.x + px(95.), start.y), window, cx);
    window.draw(cx).clear(cx);
    assert!(TextSelection::selected_text(window, cx).starts_with("src/"));
    let started = std::time::Instant::now();
    crate::connection::test_ui::drag(start, end, window, cx);
    window.draw(cx).clear(cx);
    let selection = TextSelection::selected_text(window, cx);
    if deck_protocol::profiling() {
        tracing::info!(?draw, drag=?started.elapsed(), "output selection draw");
    }
    assert_eq!(selection, expected);
    crate::connection::test_ui::copy_and_open_menu(
        expected,
        point(start.x + px(25.), start.y),
        window,
        cx,
    );
    window.draw(cx).clear(cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::actions::{Choice, Selector};

    fn bar(revision: &str, program: &str) -> Bar {
        let action = Action {
            label: "Run".into(),
            argv: vec![program.into()],
            configure: false,
            launch: Vec::new(),
            confirm: false,
            terminal: false,
            timeout_seconds: 10,
        };
        let kit = Selector {
            choices: vec![Choice {
                value: program.into(),
                label: program.into(),
            }],
            selected: None,
        };
        Bar {
            revision: revision.into(),
            actions: [("run".into(), action)].into(),
            selectors: [("kit".into(), kit)].into(),
            ..Bar::default()
        }
    }

    /// Answers like a host whose bar is `current`, and records what it accepted.
    fn ask(request: &Request, shown: &Bar, current: &Bar) -> (anyhow::Result<Sent>, Vec<Request>) {
        let mut accepted = Vec::new();
        let sent = send(request, shown.actions.get("run"), |request| {
            Ok(match &request {
                Request::Run { revision, .. } | Request::Select { revision, .. }
                    if *revision != current.revision =>
                {
                    Err(anyhow::anyhow!("refresh first"))
                }
                Request::Run { key, .. } if key == "busy" => Err(anyhow::anyhow!("busy")),
                Request::Read => Ok(Reply::Bar(Box::new(current.clone()))),
                _ => {
                    accepted.push(request);
                    Ok(Reply::Opened(deck_protocol::SurfaceId(1)))
                }
            })
        });
        (sent, accepted)
    }

    #[test]
    fn a_stale_bar_reloads_and_runs_only_what_was_shown() {
        let run = |revision: &str| Request::Run {
            revision: revision.into(),
            key: "run".into(),
        };
        let select = |revision: &str| Request::Select {
            revision: revision.into(),
            key: "kit".into(),
            value: "tool".into(),
        };
        let old = bar("old", "tool");
        let same = bar("new", "tool");
        for (request, renewed) in [(run("old"), run("new")), (select("old"), select("new"))] {
            let (sent, accepted) = ask(&request, &old, &same);
            let sent = sent.unwrap();
            assert!(sent.result.is_ok());
            assert_eq!(sent.bar.as_deref(), Some(&same));
            assert_eq!(accepted, [renewed]);
        }
        let other = bar("new", "other");
        for request in [run("old"), select("old")] {
            let (sent, accepted) = ask(&request, &old, &other);
            let sent = sent.unwrap();
            assert!(sent.result.is_err());
            assert_eq!(sent.bar.as_deref(), Some(&other));
            assert_eq!(accepted, []);
        }
    }

    #[test]
    fn only_a_stale_refusal_is_sent_again() {
        let current = bar("new", "tool");
        let busy = Request::Run {
            revision: "new".into(),
            key: "busy".into(),
        };
        let (sent, accepted) = ask(&busy, &current, &current);
        assert_eq!(sent.err().unwrap().to_string(), "busy");
        assert_eq!(accepted, []);
        let mut calls = 0;
        let broken = send(&busy, None, |_| {
            calls += 1;
            anyhow::bail!("connection lost")
        });
        assert!(broken.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn announcements_and_refreshes_follow_a_live_run_once_in_either_order() {
        let job = |id: &str, started, state: &str| Job {
            service: false,
            id: id.into(),
            started,
            state: state.into(),
            program: "build".into(),
            arguments: String::new(),
            project: "test".into(),
            exit: None,
            invocation: None,
            finished: None,
            origin: None,
            description: None,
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
            service: false,
            id: "app".into(),
            started: 1,
            state: "running".into(),
            program: "app".into(),
            arguments: String::new(),
            project: "test".into(),
            exit: None,
            invocation: None,
            finished: None,
            origin: None,
            description: None,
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

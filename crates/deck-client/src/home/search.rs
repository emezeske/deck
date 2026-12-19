//! Search runs independently on each available host. Only snippets and
//! the requested page of one conversation travel over the network.
use super::{Handle, Home, Tab, participants, style, value};
use anyhow::bail;
use deck_protocol::{
    SurfaceIcon,
    archive::{Filter, PAGE, Query, Request, Results, Summary},
    control::{Command, Directory, Link, Reply},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _, h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FontWeight, HighlightStyle, InteractiveElement as _,
    IntoElement, ParentElement as _, ScrollHandle, StatefulInteractiveElement as _, Styled as _,
    StyledText, Subscription, Task, Window, actions, div, prelude::FluentBuilder as _, px,
};
use std::collections::BTreeMap;

pub(crate) mod reader;
use reader::Reader;
#[cfg(feature = "test-support")]
pub(crate) use reader::test_reader;

actions!(deck, [Reopen]);

pub(crate) enum Scope {
    Source(Option<String>, String),
    All,
    Project(String),
    Recent,
    Reopen,
}

pub(crate) fn open(scope: Scope, cx: &mut App) {
    let handle = cx.global::<Handle>();
    if let (Some(window), Some(home)) = (handle.window, handle.home.clone())
        && let Some(home) = home.upgrade()
    {
        cx.defer(move |cx| {
            if let Err(error) = window.update(cx, |_, window, cx| {
                window.activate_window();
                home.update(cx, |this, cx| this.start_search(scope, window, cx));
            }) {
                tracing::warn!(%error,"opening session search");
            }
        });
    } else {
        cx.global_mut::<Handle>().pending = Some(scope);
        super::open(cx);
    }
}

#[derive(Clone)]
struct ResultRow {
    host: String,
    item: Summary,
}

pub(super) struct Search {
    pub(super) pending: Option<Scope>,
    input: Entity<InputState>,
    replacement: Entity<InputState>,
    query: Query,
    machine: Option<String>,
    results: Vec<ResultRow>,
    more: bool,
    view: Option<Entity<Reader>>,
    activity: bool,
    list_scroll: ScrollHandle,
    notice: String,
    error: String,
    missing: bool,
    loading: bool,
    _change: Subscription,
    task: Option<Task<()>>,
}

impl Search {
    pub(super) fn new(window: &mut Window, cx: &mut Context<'_, Home>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search agent sessions and messages")
        });
        #[cfg(windows)]
        crate::surface_panel::sotto::field(&input, "Search agent history", window, cx);
        let replacement = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Replacement working directory on this machine")
        });
        let change = cx.subscribe(&input, |this, _, event, cx| {
            if this.tab == Tab::Search
                && (matches!(event, InputEvent::PressEnter { .. })
                    || matches!(event, InputEvent::Change)
                        && value(&this.search.input, cx) != this.search.query.text)
            {
                this.search_now(false, cx);
            }
        });
        Self {
            pending: None,
            input,
            replacement,
            query: Query::default(),
            machine: None,
            results: Vec::new(),
            more: false,
            view: None,
            activity: true,
            list_scroll: ScrollHandle::new(),
            notice: String::new(),
            error: String::new(),
            missing: false,
            loading: false,
            _change: change,
            task: None,
        }
    }
}

fn call(directory: &Directory, host: &str, request: Request) -> anyhow::Result<Reply> {
    Link::target(directory, host)?.call(Command::Archive(request))
}

fn aggregate(
    pages: Vec<(String, anyhow::Result<Results>)>,
    directory: &Directory,
) -> (Vec<ResultRow>, bool, String) {
    let mut rows = Vec::new();
    let mut more = false;
    let mut notices = Vec::new();
    for (host, result) in pages {
        let name = directory
            .machine(&host)
            .map_or(host.as_str(), |m| m.name.as_str());
        match result {
            Ok(page) => {
                if page.indexing {
                    notices.push(format!("Indexing {name}"));
                }
                if page.errors > 0 {
                    notices.push(format!("{name} had {} import errors", page.errors));
                }
                more |= page.more;
                rows.extend(page.rows.into_iter().map(|item| ResultRow {
                    item,
                    host: host.clone(),
                }));
            }
            Err(error) => notices.push(format!("{name}: {error:#}")),
        }
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.item.updated));
    more |= rows.len() > PAGE;
    rows.truncate(PAGE);
    (rows, more, notices.join("  "))
}

impl Home {
    pub(super) fn start_search(
        &mut self,
        scope: Scope,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Scope::Source(project, machine) = scope {
            return self.start_source(project, machine, window, cx);
        }
        self.tab = Tab::Search;
        self.status.clear();
        self.search.input.update(cx, |field, cx| {
            field.set_value("", window, cx);
            field.focus(window, cx);
        });
        self.search.pending = Some(scope);
        self.search_now(false, cx);
    }

    pub(super) fn search_now(&mut self, more: bool, cx: &mut Context<'_, Self>) {
        let Some(directory) = self.directory.clone() else {
            return;
        };
        let search = &mut self.search;
        let mut reopen = false;
        if let Some(scope) = search.pending.take() {
            search.query = Query::default();
            search.machine = None;
            match scope {
                Scope::All | Scope::Source(..) => {}
                Scope::Project(project) => search.query.project = Some(project),
                Scope::Recent | Scope::Reopen => {
                    search.query.state = Filter::RecentlyClosed;
                    reopen = matches!(scope, Scope::Reopen);
                }
            }
        }
        search.query.text = value(&search.input, cx);
        if !more {
            search.results.clear();
            search.list_scroll = ScrollHandle::new();
            search.view = None;
        }
        search.notice.clear();
        search.error.clear();
        search.loading = true;
        search.more = false;
        let mut requests = Vec::new();
        for machine in std::iter::once(&directory.local).chain(
            directory
                .peers
                .iter()
                .filter(|p| p.online)
                .map(|p| &p.machine),
        ) {
            if search
                .machine
                .as_ref()
                .is_some_and(|key| key != &machine.key)
            {
                continue;
            }
            let mut query = search.query.clone();
            query.offset = search
                .results
                .iter()
                .filter(|row| row.host == machine.key)
                .count();
            requests.push((machine.key.clone(), query));
        }
        // Dropping the old task prevents a slow peer from replacing newer results.
        search.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(160))
                .await;
            let pages = futures::future::join_all(requests.into_iter().map(|(host, query)| {
                let directory = directory.clone();
                cx.background_executor().spawn(async move {
                    let result = call(&directory, &host, Request::Search(query)).and_then(
                        |reply| match reply {
                            Reply::Search(page) => Ok(page),
                            _ => bail!("expected search results"),
                        },
                    );
                    (host, result)
                })
            }))
            .await;
            // A concurrent import can take minutes, but closed tabs are
            // recorded synchronously. Only a failed host query can hide
            // a more recently closed tab.
            let complete = pages.iter().all(|(_, result)| result.is_ok());
            let (rows, more, notice) = aggregate(pages, &directory);
            let _closed = this.update(cx, |this, cx| {
                let state = &mut this.search;
                state.loading = false;
                state.more = more;
                state.notice = notice;
                for row in rows {
                    if !state
                        .results
                        .iter()
                        .any(|r| r.host == row.host && r.item.key == row.item.key)
                    {
                        state.results.push(row);
                    }
                }
                if reopen
                    && complete
                    && this.tab == Tab::Search
                    && let Some(row) = state.results.first().cloned()
                {
                    this.launch(row, false, None, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn conversation(
        &mut self,
        host: String,
        key: String,
        from: i64,
        backwards: bool,
        tools: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(directory) = self.directory.clone() else {
            return;
        };
        let state = &mut self.search;
        state.loading = true;
        state.error.clear();
        state.missing = false;
        // Searching inside tool output is independent of inspecting the
        // activity in a conversation. A tool hit should open its disclosure.
        let reveal = tools
            && state.query.tools
            && !backwards
            && from > 0
            && state
                .results
                .iter()
                .any(|row| row.host == host && row.item.key == key && row.item.hit == from);
        let target = directory
            .machine(&host)
            .ok()
            .and_then(|machine| participants::target(&directory, machine));
        state.task = Some(cx.spawn(async move |this, cx| {
            let source = host.clone();
            let reply = cx
                .background_executor()
                .spawn(async move {
                    call(
                        &directory,
                        &source,
                        Request::Read {
                            key,
                            from,
                            backwards,
                            tools,
                        },
                    )
                })
                .await;
            let _closed = this.update(cx, |this, cx| {
                let state = &mut this.search;
                state.loading = false;
                match reply {
                    Ok(Reply::Conversation(page)) => {
                        // A failed or cancelled read leaves the old page and
                        // its Activity setting in place.
                        state.activity = tools;
                        state.view = Some(cx.new(|cx| {
                            let reader = Reader::new(host, target, *page, reveal, cx);
                            if backwards {
                                reader.scroll.to_bottom();
                            }
                            reader
                        }));
                    }
                    Ok(_) => state.error = "Expected a conversation".into(),
                    Err(error) => state.error = format!("{error:#}"),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn launch(
        &mut self,
        row: ResultRow,
        fork: bool,
        folder: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.busy {
            return;
        }
        let Some(directory) = self.directory.clone() else {
            return;
        };
        let Some(target) = directory
            .machine(&row.host)
            .ok()
            .and_then(|m| participants::target(&directory, m))
        else {
            self.search.error = "Machine is offline".into();
            cx.notify();
            return;
        };
        if !fork && let Some(id) = row.item.open {
            crate::open_at(target, Some(id), cx);
            return;
        }
        self.busy = true;
        self.search.error.clear();
        cx.spawn(async move |this, cx| {
            let key = row.item.key;
            let result = cx
                .background_executor()
                .spawn(async move {
                    let reply = call(
                        &directory,
                        &row.host,
                        Request::Launch {
                            key,
                            fork,
                            directory: folder,
                        },
                    )?;
                    let Reply::Opened(id) = reply else {
                        bail!("expected a new session")
                    };
                    Ok::<_, anyhow::Error>(id)
                })
                .await;
            let _closed = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(id) => {
                        crate::open_at(target, Some(id), cx);
                        if this.tab == Tab::Search {
                            this.search_now(false, cx);
                        }
                    }
                    Err(error) => {
                        this.search.error = format!("{error:#}");
                        this.search.missing = this.search.error.contains("working directory")
                            || this.search.error.contains("Working directory");
                        if this.search.missing && this.search.view.is_none() {
                            this.search
                                .error
                                .push_str(". Open the result to choose another directory.");
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn confirm_launch(
        &mut self,
        row: ResultRow,
        fork: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let folder = if self.search.missing
            && self.search.view.as_ref().is_some_and(|reader| {
                let reader = reader.read(cx);
                reader.host == row.host && reader.page.summary.key == row.item.key
            }) {
            super::optional(&self.search.replacement, cx)
        } else {
            None
        };
        if !fork && row.item.imported {
            let answer = window.prompt(
                gpui_kit::PromptLevel::Warning,
                "Resume this imported conversation?",
                Some("If it is still open outside Deck, close that session first to avoid two writers."),
                &["Cancel", "Resume"],
                cx,
            );
            cx.spawn(async move |this, cx| {
                if answer.await == Ok(1) {
                    let _closed = this.update(cx, |this, cx| this.launch(row, false, folder, cx));
                }
            })
            .detach();
        } else {
            self.launch(row, fork, folder, cx);
        }
    }
}

// Registrations are unique by name only within one machine. Use the
// first checkout's machine to distinguish different projects named alike.
pub(super) fn projects(directory: &Directory) -> BTreeMap<String, String> {
    let mut checkouts = BTreeMap::new();
    let mut counts = BTreeMap::new();
    for machine in
        std::iter::once(&directory.local).chain(directory.peers.iter().map(|p| &p.machine))
    {
        for checkout in &machine.projects {
            let project = &checkout.project;
            checkouts
                .entry(&project.id)
                .or_insert((&project.name, &machine.name));
        }
    }
    for (name, _) in checkouts.values() {
        *counts.entry(*name).or_insert(0) += 1;
    }
    checkouts
        .into_iter()
        .map(|(id, (name, machine))| {
            let label = if counts[name] > 1 {
                format!("{name} / {machine}")
            } else {
                name.clone()
            };
            (id.clone(), label)
        })
        .collect()
}

#[derive(Clone)]
enum Choice {
    Project(Option<String>),
    Machine(Option<String>),
    Agent(Option<SurfaceIcon>),
    Status(Filter),
}
fn filter(
    id: &'static str,
    options: Vec<(String, Choice, bool)>,
    cx: &Context<'_, Home>,
) -> impl IntoElement {
    let label = options
        .iter()
        .find(|(_, _, selected)| *selected)
        .or(options.first())
        .map_or_else(String::new, |o| o.0.clone());
    let weak = cx.entity().downgrade();
    style::selector(id)
        .label(label)
        .dropdown_menu(move |mut menu, _, _| {
            for (label, choice, _) in &options {
                let weak = weak.clone();
                let choice = choice.clone();
                menu = menu.item(PopupMenuItem::new(label.clone()).on_click(move |_, _, cx| {
                    let _closed = weak.update(cx, |this, cx| {
                        match &choice {
                            Choice::Project(value) => this.search.query.project.clone_from(value),
                            Choice::Machine(value) => this.search.machine.clone_from(value),
                            Choice::Status(value) => this.search.query.state = *value,
                            Choice::Agent(value) => this.search.query.agent = *value,
                        }
                        this.search_now(false, cx);
                    });
                }));
            }
            menu
        })
}

fn activity_start(
    messages: &[deck_protocol::archive::Message],
    earlier: bool,
    later: bool,
) -> (i64, bool) {
    // A forward read starting in a tool-only tail can return an empty
    // page with no navigation, even when earlier prose exists.
    if !earlier {
        return (0, false);
    }
    if !later {
        return (i64::MAX, true);
    }
    let start = messages.iter().find(|message| message.role != "Tool");
    (start.map_or(0, |message| message.id), false)
}

fn stamp(seconds: u64) -> String {
    let Some(time) = i64::try_from(seconds)
        .ok()
        .and_then(|s| jiff::Timestamp::from_second(s).ok())
    else {
        return String::new();
    };
    jiff::tz::TimeZone::system()
        .to_datetime(time)
        .strftime("%b %d, %Y  %H:%M")
        .to_string()
}

fn excerpt(text: &str) -> StyledText {
    let mut display = String::new();
    let mut marks = Vec::new();
    let mut start = None;
    for c in text.chars() {
        match c {
            '\u{1}' => start = Some(display.len()),
            '\u{2}' => {
                if let Some(i) = start.take()
                    && i < display.len()
                {
                    marks.push((
                        i..display.len(),
                        HighlightStyle {
                            color: Some(style::accent()),
                            ..Default::default()
                        },
                    ));
                }
            }
            c if c.is_control() => display.push(' '),
            _ => display.push(c),
        }
    }
    StyledText::new(display).with_highlights(marks)
}

impl Home {
    fn filters(&self, directory: &Directory, cx: &Context<'_, Self>) -> impl IntoElement {
        let search = &self.search;
        let query = &search.query;
        let mut machines = vec![(
            "All machines".into(),
            Choice::Machine(None),
            search.machine.is_none(),
        )];
        for host in
            std::iter::once(&directory.local).chain(directory.peers.iter().map(|p| &p.machine))
        {
            machines.push((
                host.name.clone(),
                Choice::Machine(Some(host.key.clone())),
                search.machine.as_ref() == Some(&host.key),
            ));
        }
        let mut choices = vec![(
            "All projects".into(),
            Choice::Project(None),
            query.project.is_none(),
        )];
        let mut project_names = projects(directory);
        if let Some(key) = &query.project {
            project_names
                .entry(key.clone())
                .or_insert_with(|| key.clone());
        }
        for (key, name) in project_names {
            choices.push((
                name,
                Choice::Project(Some(key.clone())),
                query.project.as_ref() == Some(&key),
            ));
        }
        choices[1..].sort_by(|a, b| a.0.cmp(&b.0));
        let agents = [
            ("All agents", None),
            ("Claude", Some(SurfaceIcon::ClaudeCode)),
            ("Codex", Some(SurfaceIcon::Codex)),
        ]
        .into_iter()
        .map(|(label, value)| (label.into(), Choice::Agent(value), value == query.agent))
        .collect();
        let states = [
            ("All sessions", Filter::All),
            ("Open", Filter::Open),
            ("Archived", Filter::Archived),
            ("Recently closed", Filter::RecentlyClosed),
        ]
        .into_iter()
        .map(|(label, value)| (label.into(), Choice::Status(value), value == query.state))
        .collect();
        style::toolbar()
            .flex_wrap()
            .child(filter("project-filter", choices, cx))
            .child(filter("machine-filter", machines, cx))
            .child(filter("agent-filter", agents, cx))
            .child(filter("status-filter", states, cx))
            .child(
                style::toggle("tools", query.tools, cx)
                    .label("Search tools")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.search.query.tools = !this.search.query.tools;
                        this.search_now(false, cx);
                    })),
            )
    }

    pub(super) fn search_panel(
        &self,
        directory: &Directory,
        show_results: bool,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let search = &self.search;
        let split = search.view.is_some();
        let mut list = v_flex().p_2().gap_1();
        for (index, row) in search.results.iter().enumerate() {
            let item = &row.item;
            let machine = directory
                .machine(&row.host)
                .map_or("Offline", |m| m.name.as_str());
            let project = item
                .project
                .as_ref()
                .and_then(|id| directory.project(id).ok())
                .map_or_else(String::new, |p| format!(" / {}", p.name));
            let location = format!("{machine}{project}");
            let active = search.view.as_ref().is_some_and(|reader| {
                let reader = reader.read(cx);
                reader.host == row.host && reader.page.summary.key == item.key
            });
            let host = row.host.clone();
            let key = item.key.clone();
            let hit = item.hit;
            let time = if search.query.state == Filter::RecentlyClosed {
                item.updated / 1000
            } else {
                item.updated
            };
            list = list.child(
                v_flex()
                    .id(("result", index))
                    .map(|row| style::row(row, active))
                    .px_2()
                    .py_2()
                    .gap_1()
                    .flex_none()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                gpui_kit::svg()
                                    .size_4()
                                    .flex_none()
                                    .path(crate::assets::icon_path(item.icon))
                                    .text_color(crate::assets::icon_color(item.icon)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(item.title.clone()),
                            )
                            .when(split && item.open.is_some(), |row| {
                                row.child(div().text_color(style::accent()).child("Open"))
                            })
                            .when(!split, |line| {
                                let resume = row.clone();
                                let fork = row.clone();
                                line.child(
                                    style::quiet(("resume-result", index))
                                        .label(if item.open.is_some() {
                                            "Go to session"
                                        } else {
                                            "Resume"
                                        })
                                        .disabled(
                                            self.busy || item.open.is_none() && !item.available,
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.confirm_launch(resume.clone(), false, window, cx);
                                        })),
                                )
                                .child(
                                    style::quiet(("fork-result", index))
                                        .label("Fork")
                                        .disabled(self.busy || !item.available)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.confirm_launch(fork.clone(), true, window, cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_color(style::muted())
                            .child(div().flex_1().min_w_0().truncate().child(location))
                            .child(stamp(time)),
                    )
                    .when(!item.excerpt.is_empty(), |row| {
                        row.child(div().min_w_0().truncate().child(excerpt(&item.excerpt)))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let tools = this.search.activity || this.search.query.tools && hit > 0;
                        this.conversation(host.clone(), key.clone(), hit, false, tools, cx);
                    })),
            );
        }
        if search.results.is_empty() && !search.loading {
            list = list.child(
                div()
                    .p_3()
                    .text_color(style::muted())
                    .child("No matching agent sessions"),
            );
        }
        if search.more {
            list = list.child(
                style::quiet("load-more")
                    .label("Load more")
                    .on_click(cx.listener(|this, _, _, cx| this.search_now(true, cx))),
            );
        }
        let mut body =
            h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .when(!split || show_results, |body| {
                    body.child(
                        v_flex()
                            .h_full()
                            .min_w_0()
                            .when(split, |col| {
                                col.w(px(300.))
                                    .max_w(gpui_kit::relative(0.42))
                                    .border_r_1()
                                    .border_color(style::border())
                            })
                            .when(!split, gpui_kit::Styled::flex_1)
                            .child(style::scrollable("matches", &search.list_scroll, list)),
                    )
                });
        if let Some(reader) = &search.view {
            body = body.child(self.viewer(reader, cx));
        }
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                self.navigation(cx)
                    .h_auto()
                    .min_h(px(48.))
                    .py_1()
                    .child(super::search_box(&search.input, cx))
                    .child(
                        style::icon_button(
                            cx,
                            "refresh-search",
                            gpui_kit::assets::IconName::RefreshCw,
                            "Refresh search",
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.search_now(false, cx))),
                    ),
            )
            .child(self.filters(directory, cx))
            .when(search.loading || !search.notice.is_empty(), |panel| {
                panel.child(div().px_4().py_1().text_color(style::muted()).child(
                    if search.loading {
                        "Searching...".into()
                    } else {
                        search.notice.clone()
                    },
                ))
            })
            .when(!search.error.is_empty(), |panel| {
                panel.child(div().px_4().py_1().child(search.error.clone()))
            })
            .child(body)
    }

    fn viewer(&self, entity: &Entity<Reader>, cx: &Context<'_, Self>) -> impl IntoElement {
        let reader = entity.read(cx);
        let host = reader.host.as_str();
        let view = &reader.page;
        let item = &view.summary;
        let resume = ResultRow {
            host: host.into(),
            item: item.clone(),
        };
        let fork = resume.clone();
        let mut controls = h_flex()
            .flex_wrap()
            .gap_2()
            .child(
                style::primary("resume", cx)
                    .label(if item.open.is_some() {
                        "Go to session"
                    } else {
                        "Resume"
                    })
                    .disabled(self.busy || item.open.is_none() && !item.available)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_launch(resume.clone(), false, window, cx);
                    })),
            )
            .child(
                style::action("fork")
                    .label("Fork")
                    .disabled(self.busy || !item.available)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_launch(fork.clone(), true, window, cx);
                    })),
            );
        let machine = host.to_owned();
        let key = item.key.clone();
        let (start, backwards) = activity_start(&view.messages, view.earlier, view.later);
        controls = controls.child(
            style::toggle("activity-filter", self.search.activity, cx)
                .label("Activity")
                .tooltip("Show tool calls and subagent activity")
                .disabled(self.search.loading)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.conversation(
                        machine.clone(),
                        key.clone(),
                        start,
                        backwards,
                        !this.search.activity,
                        cx,
                    );
                })),
        );
        if view.parent.is_some() || !view.children.is_empty() {
            let branches = view
                .parent
                .iter()
                .map(|key| ("Parent".to_owned(), key.clone()))
                .chain(
                    view.children
                        .iter()
                        .enumerate()
                        .map(|(index, key)| (format!("Fork {}", index + 1), key.clone())),
                )
                .collect::<Vec<_>>();
            let weak = cx.weak_entity();
            let host = host.to_owned();
            controls = controls.child(style::selector("branches").label("Related").dropdown_menu(
                move |mut menu, _, _| {
                    for (label, key) in &branches {
                        let host = host.clone();
                        let key = key.clone();
                        let weak = weak.clone();
                        menu = menu.item(PopupMenuItem::new(label.clone()).on_click(
                            move |_, _, cx| {
                                let _closed = weak.update(cx, |this, cx| {
                                    this.conversation(
                                        host.clone(),
                                        key.clone(),
                                        0,
                                        false,
                                        this.search.activity,
                                        cx,
                                    );
                                });
                            },
                        ));
                    }
                    menu
                },
            ));
        }
        let page = |id, icon: gpui_kit::assets::IconName, label, from, backwards| {
            let host = host.to_owned();
            let key = item.key.clone();
            style::icon_button(cx, id, icon, label)
                .disabled(self.search.loading)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.conversation(
                        host.clone(),
                        key.clone(),
                        from,
                        backwards,
                        this.search.activity,
                        cx,
                    );
                }))
        };
        controls = controls.child(div().flex_1());
        if view.earlier
            && let Some(first) = view.messages.first()
        {
            controls = controls
                .child(page("first", IconName::ArrowUp, "First messages", 0, false))
                .child(page(
                    "earlier",
                    IconName::ChevronUp,
                    "Earlier messages",
                    first.id,
                    true,
                ));
        }
        if view.later
            && let Some(last) = view.messages.last()
        {
            controls = controls
                .child(page(
                    "later",
                    IconName::ChevronDown,
                    "Later messages",
                    last.id.saturating_add(1),
                    false,
                ))
                .child(page(
                    "last",
                    IconName::ArrowDown,
                    "Latest messages",
                    i64::MAX,
                    true,
                ));
        }
        v_flex()
            .h_full()
            .flex_1()
            .min_w_0()
            .child(
                v_flex()
                    .px_4()
                    .py_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(style::border())
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .id("conversation-title")
                                    .tooltip({
                                        let directory =
                                            deck_protocol::paths::display_path(&item.directory)
                                                .into_owned();
                                        move |window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(
                                                directory.clone(),
                                            )
                                            .build(window, cx)
                                        }
                                    })
                                    .child(item.title.clone()),
                            )
                            .child(
                                style::icon_button(
                                    cx,
                                    "dismiss",
                                    IconName::X,
                                    "Close conversation",
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.search.task = None;
                                        this.search.loading = false;
                                        this.search.view = None;
                                        this.search.error.clear();
                                        cx.notify();
                                    },
                                )),
                            ),
                    )
                    .when(!item.available, |header| {
                        header.child("Native transcript unavailable or still indexing.")
                    })
                    .when(self.search.missing, |header| {
                        header.child(Input::new(&self.search.replacement))
                    })
                    .child(controls),
            )
            .child(entity.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::archive::Message;

    #[test]
    fn activity_toggle_keeps_the_ends_reachable_even_on_tool_only_pages() {
        let mut message = Message {
            id: 30,
            role: "Tool".into(),
            text: "output".into(),
        };
        assert_eq!(
            activity_start(std::slice::from_ref(&message), true, false),
            (i64::MAX, true)
        );
        assert_eq!(
            activity_start(std::slice::from_ref(&message), true, true),
            (0, false)
        );
        message.role = "Agent".into();
        assert_eq!(
            activity_start(std::slice::from_ref(&message), false, true),
            (0, false)
        );
        assert_eq!(activity_start(&[message], true, true), (30, false));
    }
}

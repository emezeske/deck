//! Search runs independently on each available host. Only snippets and
//! the requested page of one conversation travel over the network.
use super::{Handle, Home, Tab, participants, style, value};
use anyhow::bail;
use deck_protocol::{
    SurfaceIcon,
    archive::{Filter, GENERAL, PAGE, Query, Request, Results, Summary},
    control::{Command, Directory, Link, Reply},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _, Sizable as _,
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FontWeight, HighlightStyle, InteractiveElement as _,
    IntoElement, ParentElement as _, StatefulInteractiveElement as _, Styled as _, StyledText,
    Subscription, Task, UniformListScrollHandle, Window, actions, div, prelude::FluentBuilder as _,
    px,
};
use std::collections::BTreeMap;

pub(crate) mod reader;
mod recent;
use reader::Reader;
#[cfg(feature = "test-support")]
pub(crate) use reader::test_reader;
pub(crate) use recent::recent;

actions!(deck, [Reopen]);

pub(crate) enum Scope {
    Source(Option<String>, String),
    All,
    Project(String),
    Conversation {
        project: String,
        host: String,
        key: String,
    },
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
    list_scroll: UniformListScrollHandle,
    notice: String,
    error: String,
    missing: Option<(String, String)>,
    loading: bool,
    _change: Subscription,
    task: Option<Task<()>>,
    // Opening or closing a conversation must not interrupt result pagination.
    next_page: Option<Task<()>>,
}

impl Search {
    fn has_filters(&self) -> bool {
        self.machine.is_some()
            || self.query.project.is_some()
            || self.query.agent.is_some()
            || self.query.state != Filter::All
            || self.query.tools
    }

    fn needs_directory(&self, host: &str, key: &str) -> bool {
        self.missing
            .as_ref()
            .is_some_and(|(machine, session)| machine == host && session == key)
    }

    pub(super) fn new(window: &mut Window, cx: &mut Context<'_, Home>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search history"));
        #[cfg(windows)]
        crate::surface_panel::sotto::field(&input, "Search agent history", window, cx);
        let replacement = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Working directory missing. Enter a replacement and retry.")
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
            list_scroll: UniformListScrollHandle::new(),
            notice: String::new(),
            error: String::new(),
            missing: None,
            loading: false,
            _change: change,
            task: None,
            next_page: None,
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

fn offsets(results: &[ResultRow]) -> BTreeMap<String, usize> {
    let mut offsets = BTreeMap::new();
    for row in results {
        *offsets.entry(row.host.clone()).or_default() += 1;
    }
    offsets
}

async fn fetch(
    directory: &Directory,
    query: Query,
    machine: Option<String>,
    offsets: BTreeMap<String, usize>,
    executor: gpui_kit::BackgroundExecutor,
) -> (Vec<ResultRow>, bool, String, bool) {
    let hosts = std::iter::once(&directory.local)
        .chain(
            directory
                .peers
                .iter()
                .filter(|peer| peer.online)
                .map(|peer| &peer.machine),
        )
        .filter(|host| machine.as_ref().is_none_or(|key| key == &host.key));
    let pages = futures::future::join_all(hosts.map(|host| {
        let host = host.key.clone();
        let mut query = query.clone();
        query.offset = offsets.get(&host).copied().unwrap_or_default();
        let directory = directory.clone();
        executor.spawn(async move {
            let result =
                call(&directory, &host, Request::Search(query)).and_then(|reply| match reply {
                    Reply::Search(page) => Ok(page),
                    _ => bail!("expected search results"),
                });
            (host, result)
        })
    }))
    .await;
    // A concurrent import can take minutes, but closed tabs are
    // recorded synchronously. Only a failed host query can hide
    // a more recently closed tab.
    let complete = pages.iter().all(|(_, result)| result.is_ok());
    let (rows, more, notice) = aggregate(pages, directory);
    (rows, more, notice, complete)
}

fn merge(results: &mut Vec<ResultRow>, rows: Vec<ResultRow>) -> bool {
    let before = results.len();
    let mut seen = results
        .iter()
        .map(|r| (r.host.clone(), r.item.key.clone()))
        .collect::<std::collections::BTreeSet<_>>();
    results.extend(
        rows.into_iter()
            .filter(|row| seen.insert((row.host.clone(), row.item.key.clone()))),
    );
    results.len() > before
}

fn resume(
    target: &crate::workspace::Target,
    key: String,
    fork: bool,
    directory: Option<String>,
) -> anyhow::Result<deck_protocol::SurfaceId> {
    let reply = target.connect()?.call(Command::Archive(Request::Launch {
        key,
        fork,
        directory,
    }))?;
    let Reply::Opened(id) = reply else {
        bail!("expected a new session")
    };
    Ok(id)
}

pub(crate) fn confirm_import(
    window: &mut Window,
    cx: &mut App,
    resume: impl FnOnce(&mut App) + 'static,
) {
    style::confirm(
        "Resume imported conversation?",
        "Resume",
        || {
            div().child("If this conversation is open outside Deck, close it there first so two sessions don’t write to the same history.")
        },
        window,
        cx,
        move |_, cx| resume(cx),
    );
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
        let text = value(&search.input, cx);
        let typing = !text.is_empty() && text != search.query.text;
        let mut reopen = false;
        let mut read = None;
        if let Some(scope) = search.pending.take() {
            search.query = Query::default();
            search.machine = None;
            match scope {
                Scope::All | Scope::Source(..) => {}
                Scope::Project(project) => search.query.project = Some(project),
                Scope::Conversation { project, host, key } => {
                    search.query.project = Some(project);
                    read = Some((host, key));
                }
                Scope::Recent | Scope::Reopen => {
                    search.query.state = Filter::RecentlyClosed;
                    reopen = matches!(scope, Scope::Reopen);
                }
            }
        }
        search.query.text = text;
        if !more {
            search.next_page = None;
            search.results.clear();
            search.list_scroll = UniformListScrollHandle::new();
            search.view = None;
            search.missing = None;
            search.notice.clear();
            search.error.clear();
            search.loading = true;
        }
        search.more = false;
        let offsets = offsets(&search.results);
        let query = search.query.clone();
        let machine = search.machine.clone();
        // Dropping the old task prevents a slow peer from replacing newer results.
        let task = cx.spawn(async move |this, cx| {
            if typing {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(160))
                    .await;
            }
            let (rows, has_more, notice, complete) = fetch(
                &directory,
                query,
                machine,
                offsets,
                cx.background_executor().clone(),
            )
            .await;
            let _closed = this.update(cx, |this, cx| {
                let state = &mut this.search;
                if more {
                    state.next_page = None;
                } else {
                    state.loading = false;
                }
                state.more = merge(&mut state.results, rows) && has_more;
                state.notice = notice;
                if let Some((host, key)) = read {
                    this.conversation(host, key, 0, false, cx);
                } else if reopen
                    && complete
                    && this.tab == Tab::Search
                    && let Some(row) = state.results.first().cloned()
                {
                    this.launch(row, false, None, cx);
                }
                cx.notify();
            });
        });
        if more {
            search.next_page = Some(task);
        } else {
            search.task = Some(task);
        }
        cx.notify();
    }

    fn conversation(
        &mut self,
        host: String,
        key: String,
        from: i64,
        backwards: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(directory) = self.directory.clone() else {
            return;
        };
        let state = &mut self.search;
        state.loading = true;
        state.error.clear();
        // A tool hit should open its disclosure.
        let reveal = state.query.tools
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
                            tools: true,
                        },
                    )
                })
                .await;
            let _closed = this.update(cx, |this, cx| {
                let state = &mut this.search;
                state.loading = false;
                match reply {
                    Ok(Reply::Conversation(page)) => {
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
            let owner = target.clone();
            let key = row.item.key.clone();
            let result = cx
                .background_executor()
                .spawn(async move { resume(&owner, row.item.key, fork, folder) })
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
                        if this.tab == Tab::Search
                            && this
                                .search
                                .error
                                .to_ascii_lowercase()
                                .contains("working directory")
                        {
                            this.search.missing = Some((row.host.clone(), key.clone()));
                            this.conversation(row.host, key, row.item.hit, false, cx);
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
        let folder = if self.search.needs_directory(&row.host, &row.item.key) {
            super::optional(&self.search.replacement, cx)
        } else {
            self.search
                .replacement
                .update(cx, |input, cx| input.set_value("", window, cx));
            None
        };
        if !fork && row.item.imported && row.item.open.is_none() {
            let home = cx.weak_entity();
            confirm_import(window, cx, move |cx| {
                let _closed = home.update(cx, |this, cx| this.launch(row, false, folder, cx));
            });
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
                deck_protocol::paths::location(Some(name), machine)
            } else {
                deck_protocol::paths::project_label(name).into_owned()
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
    style::selector(cx, id)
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

fn date(seconds: u64) -> String {
    let Some(time) = i64::try_from(seconds)
        .ok()
        .and_then(|s| jiff::Timestamp::from_second(s).ok())
    else {
        return String::new();
    };
    jiff::tz::TimeZone::system()
        .to_datetime(time)
        .strftime("%b %d, %Y")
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

#[derive(Clone, Copy)]
struct Columns {
    location: f32,
    date: bool,
}

impl Columns {
    fn history(width: f32) -> Self {
        Self {
            location: if width >= 540. {
                (width * 0.22).min(132.)
            } else {
                0.
            },
            date: width >= 400.,
        }
    }
}

const ROW_HEIGHT: f32 = 30.;

#[derive(Clone, Copy)]
enum ListKind {
    History(Filter),
    Recent,
}

impl ResultRow {
    fn line(
        &self,
        directory: &Directory,
        index: usize,
        columns: Columns,
        active: bool,
        kind: ListKind,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let item = &self.item;
        let machine = directory
            .machine(&self.host)
            .map_or("Offline", |m| m.name.as_str());
        let project = item
            .project
            .as_ref()
            .and_then(|id| directory.project(id).ok());
        let location = deck_protocol::paths::location(project.map(|p| p.name.as_str()), machine);
        let updated = date(
            if matches!(kind, ListKind::History(Filter::RecentlyClosed)) {
                item.updated / 1000
            } else {
                item.updated
            },
        );
        let mut label = h_flex()
            .min_w_0()
            .flex_1()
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
            );
        if columns.location > 0. {
            label = label.child(
                div()
                    .flex_none()
                    .w(px(columns.location))
                    .text_right()
                    .truncate()
                    .text_color(style::muted())
                    .child(if matches!(kind, ListKind::Recent) {
                        machine.to_owned()
                    } else {
                        location.clone()
                    }),
            );
        }
        if columns.date {
            label = label.child(
                div()
                    .flex_none()
                    .w(px(88.))
                    .text_right()
                    .text_color(style::muted())
                    .child(updated.clone()),
            );
        }
        let name = item.title.clone();
        let snippet = item.excerpt.clone();
        let label = label
            .id(("session-info", index))
            .tooltip(move |window, cx| {
                let name = name.clone();
                let where_when = format!("{location}    {updated}");
                let snippet = snippet.clone();
                gpui_kit::component::tooltip::Tooltip::element(move |_, _| {
                    v_flex()
                        .max_w(px(420.))
                        .gap_1()
                        .child(name.clone())
                        .child(div().text_color(style::muted()).child(where_when.clone()))
                        .when(!snippet.is_empty(), |tip| tip.child(excerpt(&snippet)))
                })
                .build(window, cx)
            });
        style::row(h_flex().id(("result", index)), active)
            .w_full()
            .min_w_0()
            .h(px(ROW_HEIGHT))
            .px_2()
            .gap_2()
            .child(label)
    }
}

impl Home {
    fn row_actions(&self, row: &ResultRow, index: usize, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let label = if row.item.open.is_some() {
            "Go to session"
        } else {
            "Resume session"
        };
        let go = row.clone();
        let fork = row.clone();
        h_flex()
            .flex_none()
            .child(
                style::icon_button(cx, ("resume-result", index), IconName::ExternalLink, label)
                    .disabled(self.busy || row.item.open.is_none() && !row.item.available)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.confirm_launch(go.clone(), false, window, cx);
                    })),
            )
            .child(
                style::icon_button(
                    cx,
                    ("fork-result", index),
                    IconName::GitFork,
                    "Fork session",
                )
                .disabled(self.busy || !row.item.available)
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.confirm_launch(fork.clone(), true, window, cx);
                })),
            )
    }

    fn result_list(&self, columns: Columns, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let search = &self.search;
        let count = search.results.len();
        if count == 0 {
            return div()
                .p_3()
                .text_color(style::muted())
                .when(!search.loading, |list| {
                    list.child("No matching agent sessions")
                });
        }
        let list = gpui_kit::uniform_list(
            "matches",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                if this.search.more && style::near_list_end(range.end, this.search.results.len()) {
                    this.search_now(true, cx);
                }
                let search = &this.search;
                range
                    .filter_map(|index| {
                        let container = div().pl_2().pr(style::SCROLL_GUTTER).h(px(ROW_HEIGHT));
                        let row = search.results.get(index)?;
                        let active = search.view.as_ref().is_some_and(|reader| {
                            let reader = reader.read(cx);
                            reader.host == row.host && reader.page.summary.key == row.item.key
                        });
                        let host = row.host.clone();
                        let key = row.item.key.clone();
                        let hit = row.item.hit;
                        Some(
                            container.child(
                                row.line(
                                    this.directory.as_ref()?,
                                    index,
                                    columns,
                                    active,
                                    ListKind::History(search.query.state),
                                )
                                .child(this.row_actions(row, index, cx))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.conversation(
                                            host.clone(),
                                            key.clone(),
                                            hit,
                                            false,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&search.list_scroll)
        .size_full();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(list)
            .child(style::scrollbar("history-bar", &search.list_scroll))
    }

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
        for name in project_names.values_mut() {
            if name.eq_ignore_ascii_case(deck_protocol::paths::GENERAL_LABEL) {
                name.push_str(" (project)");
            }
        }
        project_names.insert(GENERAL.into(), deck_protocol::paths::GENERAL_LABEL.into());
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
                Checkbox::new("tools")
                    .small()
                    .ml_1()
                    .label("Include tool output")
                    .tooltip("Search commands, tool calls and their results")
                    .checked(query.tools)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.search.query.tools = *checked;
                        this.search_now(false, cx);
                    })),
            )
            .child(
                style::icon_button(cx, "clear-filters", IconName::FunnelX, "Clear filters")
                    .disabled(!search.has_filters())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.search.pending = Some(Scope::All);
                        this.search_now(false, cx);
                    })),
            )
    }

    pub(super) fn search_panel(
        &self,
        directory: &Directory,
        width: gpui_kit::Pixels,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let search = &self.search;
        let split = search.view.is_some();
        let show_results = width >= px(1060.);
        let available = f32::from(width) - (f32::from(width) * 0.32).min(300.);
        let list_width = if split {
            (available * 0.42).min(420.)
        } else {
            available
        };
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
                                col.w(px(list_width))
                                    .flex_none()
                                    .border_r_1()
                                    .border_color(style::border())
                            })
                            .when(!split, gpui_kit::Styled::flex_1)
                            .py_1()
                            .child(self.result_list(Columns::history(list_width), cx)),
                    )
                });
        if let Some(reader) = &search.view {
            body = body.child(self.viewer(reader, show_results, cx));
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

    fn viewer(
        &self,
        entity: &Entity<Reader>,
        show_results: bool,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let reader = entity.read(cx);
        let host = reader.host.as_str();
        let view = &reader.page;
        let item = &view.summary;
        let mut controls = h_flex().flex_none().gap_1();
        if !show_results
            || !self
                .search
                .results
                .iter()
                .any(|r| r.host == host && r.item.key == item.key)
        {
            let row = ResultRow {
                host: host.into(),
                item: item.clone(),
            };
            controls = controls.child(self.row_actions(&row, usize::MAX, cx));
        }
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
            controls = controls.child(
                style::selector(cx, "branches")
                    .label("Related")
                    .dropdown_menu(move |mut menu, _, _| {
                        for (label, key) in &branches {
                            let host = host.clone();
                            let key = key.clone();
                            let weak = weak.clone();
                            menu = menu.item(PopupMenuItem::new(label.clone()).on_click(
                                move |_, _, cx| {
                                    let _closed = weak.update(cx, |this, cx| {
                                        this.conversation(host.clone(), key.clone(), 0, false, cx);
                                    });
                                },
                            ));
                        }
                        menu
                    }),
            );
        }
        let page = |id, icon: gpui_kit::assets::IconName, label, from, backwards| {
            let host = host.to_owned();
            let key = item.key.clone();
            style::icon_button(cx, id, icon, label)
                .disabled(self.search.loading)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.conversation(host.clone(), key.clone(), from, backwards, cx);
                }))
        };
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
                            .child(controls)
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
                    .when(self.search.needs_directory(host, &item.key), |header| {
                        header.child(Input::new(&self.search.replacement))
                    }),
            )
            .child(entity.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paging_skips_only_visible_results_and_keeps_equal_keys_on_distinct_machines() {
        let directory = Directory {
            local: deck_protocol::control::Machine {
                name: "Local".into(),
                key: "local".into(),
                source: None,
                projects: vec![],
                sessions: vec![],
            },
            peers: vec![],
        };
        let mut results = Vec::new();
        for page in 0..2 {
            let offsets = offsets(&results);
            let pages = ["local", "remote"].map(|host| {
                let skip = offsets.get(host).copied().unwrap_or_default();
                let rows = (skip..PAGE)
                    .map(|i| Summary {
                        key: i.to_string(),
                        title: "Session".into(),
                        directory: String::new(),
                        project: None,
                        icon: SurfaceIcon::Codex,
                        updated: u64::try_from(PAGE - i).unwrap(),
                        open: None,
                        imported: false,
                        available: true,
                        excerpt: String::new(),
                        hit: 0,
                    })
                    .collect();
                (
                    host.to_owned(),
                    Ok(Results {
                        rows,
                        more: false,
                        indexing: false,
                        errors: 0,
                    }),
                )
            });
            let (rows, more, notice) = aggregate(pages.into(), &directory);
            assert_eq!(notice, "");
            assert_eq!(more, page == 0);
            assert!(merge(&mut results, rows.clone()));
            assert!(!style::near_list_end(results.len() - 5, results.len()));
            assert!(style::near_list_end(results.len() - 4, results.len()));
            assert!(!merge(&mut results, rows));
        }
        assert_eq!(results.len(), 2 * PAGE);
        assert!(
            results
                .windows(2)
                .all(|pair| pair[0].item.updated >= pair[1].item.updated)
        );
        assert_eq!(offsets(&results)["remote"], PAGE);
    }

    #[test]
    fn narrow_lists_give_session_names_priority() {
        assert!(!Columns::history(300.).date);
        assert_eq!(Columns::history(420.).location, 0.);
        assert!(Columns::history(900.).location > 0.);
        assert!(Columns::history(900.).date);
    }
}

//! One overview per client. The local host owns the directory and message history.
mod machines;
mod mentions;
mod overview;
mod participants;
mod quota;
pub(crate) mod search;
mod sources;
use crate::style;

use anyhow::bail;
use deck_protocol::control::{Clock, Command, Directory, Link, Message, Participant, Reply};
use deck_protocol::paths;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{
    Disableable as _, h_flex,
    resizable::{ResizableState, h_resizable, resizable_panel},
    v_flex,
};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, FontWeight, Global,
    InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Pixels, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    Window, WindowBounds, WindowOptions, actions, div, prelude::FluentBuilder as _, px, size,
};
use jiff::{Timestamp, tz::TimeZone};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use participants::{People, Place};
use style::{accent, border, header, hover, muted, primary, scrollable};
actions!(deck, [OpenHome]);

#[derive(Default)]
struct Handle {
    opening: bool,
    window: Option<AnyWindowHandle>,
    home: Option<gpui_kit::WeakEntity<Home>>,
    pending: Option<search::Scope>,
    pending_chat: Option<Thread>,
}
impl Global for Handle {}

pub(super) fn register(cx: &mut App) {
    cx.set_global(Handle::default());
    cx.bind_keys([KeyBinding::new("ctrl-alt-h", OpenHome, None)]);
    cx.on_action(|_: &OpenHome, cx| open(cx));
    cx.on_action(|_: &search::Reopen, cx| search::open(search::Scope::Reopen, cx));
}

const OPEN_MARKER: &str = "home.open";

/// The left panel keeps its tabs on one line at its narrowest.
const SIDEBAR_MIN: Pixels = px(340.);
const SIDEBAR: Pixels = px(360.);
/// Together with `SIDEBAR_MIN` this fits the narrowest Home window.
const CHAT_MIN: Pixels = px(290.);

fn sidebar_width(folder: &Path) -> anyhow::Result<Pixels> {
    match std::fs::read(folder.join("sidebar.json")) {
        Ok(bytes) => Ok(px(serde_json::from_slice::<f32>(&bytes)?).max(SIDEBAR_MIN)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SIDEBAR),
        Err(error) => Err(error.into()),
    }
}

fn set_sidebar_width(folder: &Path, width: Pixels) -> anyhow::Result<()> {
    paths::write_atomically(
        &folder.join("sidebar.json"),
        &serde_json::to_vec(&f32::from(width))?,
    )
}

fn search_box(input: &Entity<InputState>, cx: &App) -> gpui_kit::Div {
    #[cfg(not(windows))]
    let _ = cx;
    let field = v_flex().min_w_0().flex_1().gap_1();
    #[cfg(windows)]
    let field = field.children(crate::surface_panel::sotto::inline(input.read(cx), cx));
    field.child(Input::new(input))
}

fn was_open(folder: &Path) -> anyhow::Result<bool> {
    Ok(folder.join(OPEN_MARKER).try_exists()?)
}

fn set_open(folder: &Path, open: bool) -> anyhow::Result<()> {
    let marker = folder.join(OPEN_MARKER);
    if open {
        paths::write_atomically(&marker, b"")
    } else {
        match std::fs::remove_file(marker) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn remember(open: bool) {
    if let Err(error) = paths::client_dir().and_then(|folder| set_open(&folder, open)) {
        tracing::warn!(%error, open, "could not save whether Deck Home is open");
    }
}

pub(super) fn restore() -> bool {
    paths::client_dir()
        .and_then(|folder| was_open(&folder))
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read whether Deck Home was open");
            false
        })
}

pub(super) fn placement(restart: bool) -> crate::window_state::Placement {
    let folder = paths::client_dir()
        .map(|path| path.join("home"))
        .map_err(|error| tracing::warn!(%error, "cannot keep Home bounds"))
        .ok();
    crate::window_state::Placement::read(folder, restart)
}

pub(crate) fn conversation(message: &Message, cx: &mut App) {
    let thread = Thread::of(message);
    if let Some(handle) = window(cx)
        && let Some(home) = cx
            .global::<Handle>()
            .home
            .as_ref()
            .and_then(gpui_kit::WeakEntity::upgrade)
    {
        cx.defer(move |cx| {
            if let Err(error) = handle.update(cx, |_, window, cx| {
                window.activate_window();
                home.update(cx, |this, cx| this.select(thread, window, cx));
            }) {
                tracing::warn!(%error, "opening conversation");
            }
        });
    } else {
        cx.global_mut::<Handle>().pending_chat = Some(thread);
        open(cx);
    }
}

pub(super) fn window(cx: &App) -> Option<AnyWindowHandle> {
    cx.global::<Handle>().window
}

pub(super) fn open(cx: &mut App) {
    if cx.global::<Handle>().opening {
        return;
    }
    if let Some(handle) = cx.global::<Handle>().window
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    open_at(placement(false), true, cx);
}

pub(super) fn open_at(placement: crate::window_state::Placement, focus: bool, cx: &mut App) {
    let defaults = placement.options(focus, || {
        WindowBounds::Windowed(Bounds::centered(None, size(px(1160.), px(740.)), cx))
    });
    let options = WindowOptions {
        window_min_size: Some(size(px(640.), px(380.))),
        app_id: cfg!(target_os = "linux").then(|| deck_protocol::paths::APP_ID.to_owned()),
        ..defaults
    };
    cx.global_mut::<Handle>().opening = true;
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.global_mut::<Handle>().opening = false;
        window.set_window_title(&paths::window_title(
            paths::HOME_LABEL,
            paths::instance_name().as_deref(),
        ));
        cx.global_mut::<Handle>().window = Some(window.window_handle());
        // Record the open immediately so even a forced restart restores Home.
        // Only an explicit window close clears it. App teardown releases the
        // view too, but does not ask the window to close.
        remember(true);
        window.on_window_should_close(cx, |_, cx| {
            closed(cx);
            true
        });
        cx.new(|cx| Home::new(placement, window, cx))
    });
    cx.spawn(async move |cx| {
        if let Err(error) = opened.await {
            tracing::error!(%error,"could not open Deck Home");
            cx.update(|cx| {
                cx.global_mut::<Handle>().opening = false;
                if cx.windows().is_empty() {
                    cx.quit();
                }
            });
        }
    })
    .detach();
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Thread {
    Room(String),
    Direct(String, String),
}
impl Thread {
    fn direct(a: &str, b: &str) -> Self {
        Self::Direct(a.min(b).to_owned(), a.max(b).to_owned())
    }
    fn of(message: &Message) -> Self {
        if message.to.starts_with('#') {
            Self::Room(message.to.clone())
        } else {
            Self::direct(&message.sender, &message.to)
        }
    }
    fn destination(&self, owner: &str) -> Option<String> {
        match self {
            Self::Room(room) => Some(room.clone()),
            Self::Direct(a, b) if a == owner => Some(b.clone()),
            Self::Direct(a, b) if b == owner => Some(a.clone()),
            Self::Direct(..) => None,
        }
    }

    fn reply_to(&self, directory: &Directory, people: &People) -> Option<String> {
        self.destination(&format!("{}/owner", directory.local.key))
            .filter(|to| matches!(self, Self::Room(_)) || people.can_dm(to))
    }
}

fn ordered_threads(
    threads: BTreeSet<Thread>,
    history: &BTreeMap<Thread, Vec<Message>>,
) -> Vec<Thread> {
    let mut rows: Vec<_> = threads.into_iter().collect();
    // Keep rooms in their stable order. A new DM opened from the directory
    // has no messages yet, but its row still belongs above older threads.
    rows.sort_by_cached_key(|thread| match thread {
        Thread::Room(_) => None,
        Thread::Direct(..) => Some(
            history
                .get(thread)
                .and_then(|messages| messages.last())
                .map(|message| std::cmp::Reverse((message.time, message.sequence))),
        ),
    });
    rows
}

#[derive(Default)]
struct ChatDrafts(BTreeMap<Thread, SharedString>);

impl ChatDrafts {
    fn switch(&mut self, from: &Thread, text: SharedString, to: &Thread) -> SharedString {
        if !text.is_empty() {
            self.0.insert(from.clone(), text);
        }
        self.0.remove(to).unwrap_or_default()
    }

    // Return true only if the visible field still holds the sent draft.
    fn delivered(&mut self, thread: &Thread, sent: &str, active: &Thread, current: &str) -> bool {
        if active == thread {
            return sent == current;
        }
        if self.0.get(thread).is_some_and(|draft| draft == sent) {
            self.0.remove(thread);
        }
        false
    }
}

fn local_time(seconds: u64, zone: &TimeZone) -> Option<String> {
    let instant = Timestamp::from_second(i64::try_from(seconds).ok()?).ok()?;
    let local = zone.to_datetime(instant);
    Some(format!("{:02}:{:02}", local.hour(), local.minute()))
}

struct HistoryLink {
    link: Link,
    legacy: bool,
}

struct Page {
    link: HistoryLink,
    directory: Directory,
    messages: Vec<Message>,
    participants: Vec<Participant>,
}

fn refresh(
    previous: Option<HistoryLink>,
    clock: Clock,
    archived: usize,
    connect: impl Fn() -> anyhow::Result<Link>,
) -> anyhow::Result<Page> {
    let first = previous.is_none();
    let mut connection = match previous {
        Some(link) => link,
        None => HistoryLink {
            link: connect()?,
            legacy: false,
        },
    };
    loop {
        let directory = connection.link.directory()?;
        if connection.legacy {
            let Reply::Messages(messages) = connection.link.call(Command::History(clock))? else {
                bail!("expected conversation history")
            };
            return Ok(Page {
                link: connection,
                directory,
                messages,
                participants: Vec::new(),
            });
        }
        match connection.link.call(Command::HomeHistory {
            clock: clock.clone(),
            archived,
        }) {
            Ok(Reply::HomeHistory {
                messages,
                participants,
            }) => {
                return Ok(Page {
                    link: connection,
                    directory,
                    messages,
                    participants,
                });
            }
            Ok(_) => bail!("expected conversation history"),
            // Retry only the first history read, omitting archived labels.
            // A later disconnect starts a fresh negotiation.
            Err(error) if first => {
                tracing::warn!(%error, "retrying history without closed tab names");
                connection = HistoryLink {
                    link: connect()?,
                    legacy: true,
                };
            }
            Err(error) => return Err(error),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Machines,
    Chat,
    Projects,
    Source,
    Search,
    Quota,
}

struct Home {
    directory: Option<Directory>,
    people: People,
    threads: BTreeMap<Thread, Vec<Message>>,
    selected: Thread,
    tab: Tab,
    sidebar: Pixels,
    split: Entity<ResizableState>,
    search: search::Search,
    sources: sources::Sources,
    quota: quota::Quota,
    collapsed: BTreeSet<machines::Branch>,
    machine_scroll: ScrollHandle,
    conversation_scroll: ScrollHandle,
    project_scroll: ScrollHandle,
    scroll: ScrollHandle,
    /// The key of the only machine the overview shows, or None for all.
    overview_machine: Option<String>,
    overview_scroll: ScrollHandle,
    source: Entity<InputState>,
    name: Entity<InputState>,
    path: Entity<InputState>,
    remote: Entity<InputState>,
    peers: Entity<InputState>,
    composer: Entity<InputState>,
    mentions: Option<mentions::Picker>,
    drafts: ChatDrafts,
    busy: bool,
    status: String,
    error: Option<String>,
    _refresh: Task<()>,
    _on_submit: Subscription,
    _fleet: Subscription,
    _tracker: Option<Entity<crate::window_state::Tracker>>,
}

type Field = Entity<InputState>;
fn value(field: &Field, cx: &App) -> String {
    field.read(cx).value().trim().to_owned()
}
fn optional(field: &Field, cx: &App) -> Option<String> {
    let text = value(field, cx);
    (!text.is_empty()).then_some(text)
}
impl Home {
    fn new(
        placement: crate::window_state::Placement,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let weak = cx.entity().downgrade();
        cx.global_mut::<Handle>().home = Some(weak);
        let pending = cx.global_mut::<Handle>().pending.take();
        let search = search::Search::new(window, cx);
        let mut field =
            |hint: &'static str| cx.new(|cx| InputState::new(window, cx).placeholder(hint));
        let source = field("Absolute path to this machine's source folder");
        let name = field("Project name");
        let path = field("Local checkout override (optional)");
        let remote = field("Git origin, inferred for existing checkouts");
        let peers = field("Also register on these machines, separated by spaces");
        let composer = field("Write a message");
        let on_submit = cx.subscribe_in(
            &composer,
            window,
            |this, _, event, window, cx| match event {
                InputEvent::PressEnter { .. } => this.send(window, cx),
                InputEvent::Change => this.suggest_mentions(cx),
                InputEvent::Blur => this.dismiss_mentions(cx),
                InputEvent::Focus => {}
            },
        );
        let poll = cx.spawn_in(window, async move |this, cx| {
            let mut link = None;
            let mut clock = Clock::new();
            let mut archived = BTreeMap::new();
            let mut offset = 0;
            loop {
                let previous = link.take();
                let cursor = clock.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { refresh(previous, cursor, offset, Link::local) })
                    .await;
                let mut more = false;
                if this
                    .update(cx, |this, cx| match result {
                        Ok(Page {
                            link: connection,
                            directory,
                            messages,
                            participants,
                        }) => {
                            link = Some(connection);
                            more = messages.len() == 64 || participants.len() == 64;
                            let changed = this.directory.as_ref() != Some(&directory)
                                || !participants.is_empty();
                            if changed {
                                offset += participants.len();
                                for person in participants {
                                    archived.insert(person.address.clone(), person);
                                }
                                this.people = People::new(&directory, &archived);
                            }
                            let changed = changed || !messages.is_empty() || this.error.is_some();
                            this.error = None;
                            let first = this.directory.is_none();
                            this.directory = Some(directory);
                            if first && this.tab == Tab::Source {
                                this.find_source(cx);
                            }
                            if this.tab == Tab::Search && this.search.pending.is_some() {
                                this.search_now(false, cx);
                            }
                            for message in messages {
                                clock.insert(message.origin.clone(), message.sequence);
                                let thread = Thread::of(&message);
                                let history = this.threads.entry(thread).or_default();
                                let index = history.partition_point(|m| {
                                    (m.time, &m.origin, m.sequence)
                                        < (message.time, &message.origin, message.sequence)
                                });
                                history.insert(index, message);
                            }
                            if changed {
                                cx.notify();
                            }
                        }
                        Err(error) => {
                            this.error = Some(format!("Reconnecting to local host. {error:#}"));
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
                if !more {
                    cx.background_executor()
                        .timer(Duration::from_millis(1500))
                        .await;
                }
            }
        });
        let chat = cx.global_mut::<Handle>().pending_chat.take();
        let fleet = crate::fleet::shared(cx);
        let mut home = Self {
            directory: None,
            people: People::default(),
            threads: BTreeMap::new(),
            selected: chat
                .clone()
                .unwrap_or_else(|| Thread::Room("#global".into())),
            // Opened to show a message, Home starts at its thread.
            tab: if chat.is_some() {
                Tab::Chat
            } else {
                Tab::Machines
            },
            sidebar: paths::client_dir()
                .and_then(|folder| sidebar_width(&folder.join("home")))
                .unwrap_or_else(|error| {
                    tracing::warn!("reading the Home panel width: {error:#}");
                    SIDEBAR
                }),
            split: cx.new(|_| ResizableState::default()),
            search,
            sources: sources::Sources::new(window, cx),
            quota: quota::Quota::new(),
            collapsed: BTreeSet::new(),
            machine_scroll: ScrollHandle::new(),
            conversation_scroll: ScrollHandle::new(),
            project_scroll: ScrollHandle::new(),
            scroll: ScrollHandle::new(),
            overview_machine: None,
            overview_scroll: ScrollHandle::new(),
            source,
            name,
            path,
            remote,
            peers,
            composer,
            mentions: None,
            drafts: ChatDrafts::default(),
            busy: false,
            status: String::new(),
            error: None,
            _refresh: poll,
            _on_submit: on_submit,
            _fleet: cx.observe(&fleet, |this, _, cx| {
                if this.tab == Tab::Machines {
                    cx.notify();
                }
            }),
            _tracker: crate::window_state::Tracker::watch(placement, window, cx),
        };
        if let Some(scope) = pending {
            home.start_search(scope, window, cx);
        }
        home
    }
    fn select(&mut self, thread: Thread, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.dismiss_mentions(cx);
        if self.selected != thread {
            let text = self
                .drafts
                .switch(&self.selected, self.composer.read(cx).value(), &thread);
            self.composer
                .update(cx, |input, cx| input.set_value(text, window, cx));
            self.selected = thread;
        }
        self.tab = Tab::Chat;
        self.status.clear();
        self.scroll.scroll_to_bottom();
        cx.notify();
    }
    fn submit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
        sent: Option<(Thread, SharedString)>,
        operation: impl FnOnce() -> anyhow::Result<String> + Send + 'static,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status.clear();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { operation() })
                .await;
            let _closed = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.status = match result {
                    Ok(message) => {
                        if let Some((thread, text)) = sent
                            && this.drafts.delivered(
                                &thread,
                                &text,
                                &this.selected,
                                &this.composer.read(cx).value(),
                            )
                        {
                            this.composer
                                .update(cx, |input, cx| input.set_value("", window, cx));
                        }
                        message
                    }
                    Err(error) => format!("{error:#}"),
                };
                cx.notify();
            });
        })
        .detach();
    }
    fn send(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(directory) = &self.directory else {
            return;
        };
        let Some(to) = self.selected.reply_to(directory, &self.people) else {
            return;
        };
        let draft = self.composer.read(cx).value();
        let text = draft.trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.submit(
            window,
            cx,
            Some((self.selected.clone(), draft)),
            move || {
                Link::local()?.call(Command::Send {
                    session: None,
                    to,
                    text,
                })?;
                Ok(String::new())
            },
        );
    }
    fn register_project(&mut self, clone: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        let name = value(&self.name, cx);
        let path = optional(&self.path, cx);
        let remote = optional(&self.remote, cx);
        let peers: Vec<_> = value(&self.peers, cx)
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        self.submit(window, cx, None, move || {
            let mut link = Link::local()?;
            let directory = link.directory()?;
            let projects = link.register(&directory, name, path, remote, clone, &peers)?;
            Ok(format!("Registered {} checkout(s)", projects.len()))
        });
    }
    fn setup(&self, directory: &Directory, cx: &Context<'_, Self>) -> impl IntoElement {
        let muted = muted();
        let source = directory.local.source.as_deref().map_or_else(
            || "Choose a parent folder for new checkouts".into(),
            |path| paths::display_path(path).into_owned(),
        );
        let save = style::action("source")
            .label("Save folder")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                let source = value(&this.source, cx);
                this.submit(window, cx, None, move || {
                    Link::local()?.call(Command::SetSource(source))?;
                    Ok("Source folder saved".into())
                });
            }));
        let register = primary("register", cx)
            .label("Use existing")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.register_project(false, window, cx)));
        let clone = style::action("clone")
            .label("Clone missing checkouts")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.register_project(true, window, cx)));
        let mut form =
            v_flex()
                .max_w(px(680.))
                .p_4()
                .gap_3()
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("Source folder on {}", directory.local.name)),
                )
                .child(div().text_color(muted).child(source))
                .child(h_flex().gap_2().child(Input::new(&self.source)).child(save))
                .child(
                    div()
                        .mt_3()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Register a project"),
                )
                .child(div().text_color(muted).child(
                    "Checkouts default to the project name under each machine's source folder.",
                ))
                .child(div().text_color(muted).child(
                    "Only register projects you trust. Deck can run their commands automatically.",
                ))
                .child(Input::new(&self.name))
                .child(Input::new(&self.path))
                .child(Input::new(&self.remote))
                .child(Input::new(&self.peers))
                .child(h_flex().gap_2().child(register).child(clone));
        for machine in
            std::iter::once(&directory.local).chain(directory.peers.iter().map(|p| &p.machine))
        {
            for checkout in &machine.projects {
                let project = checkout.project.id.clone();
                form = form.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(paths::location(Some(&checkout.project.name), &machine.name))
                                .child(
                                    style::icon_button(
                                        cx,
                                        gpui_kit::SharedString::from(format!(
                                            "find-{}-{project}",
                                            machine.key
                                        )),
                                        gpui_kit::assets::IconName::Search,
                                        "Search project sessions",
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            this.start_search(
                                                search::Scope::Project(project.clone()),
                                                window,
                                                cx,
                                            );
                                        },
                                    )),
                                ),
                        )
                        .child(
                            div()
                                .text_color(muted)
                                .child(paths::display_path(&checkout.path).into_owned()),
                        ),
                );
            }
        }
        scrollable("setup", &self.project_scroll, form)
    }

    fn navigation(&self, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let mut tabs = header().gap_1();
        for (title, tab) in [
            ("Machines", Tab::Machines),
            ("Chat", Tab::Chat),
            ("Projects", Tab::Projects),
            ("History", Tab::Search),
            ("Source", Tab::Source),
            ("Quota", Tab::Quota),
        ] {
            let selected = self.tab == tab;
            tabs = tabs.child(style::tab(title, selected).on_click(cx.listener(
                move |this, _, window, cx| {
                    if tab == Tab::Source {
                        this.start_source(None, "local".into(), window, cx);
                        return;
                    }
                    if tab == Tab::Quota {
                        this.start_quota(cx);
                        return;
                    }
                    if tab == Tab::Search {
                        this.start_search(search::Scope::All, window, cx);
                        return;
                    }
                    this.tab = tab;
                    this.status.clear();
                    cx.notify();
                },
            )));
        }
        tabs
    }

    /// The tabs with a search field beside them, then its `controls`. History
    /// and Source share it, so the field stays put when switching tabs.
    fn search_header(
        &self,
        input: &Entity<InputState>,
        controls: impl IntoElement,
        cx: &Context<'_, Self>,
    ) -> gpui_kit::Div {
        self.navigation(cx)
            // Dictation can add a line above the field.
            .h_auto()
            .min_h(px(48.))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .ml_4()
                    .py_1()
                    .gap_1()
                    .child(search_box(input, cx))
                    .child(controls),
            )
    }

    fn conversations(&self, directory: &Directory, cx: &Context<'_, Self>) -> impl IntoElement {
        let mut list = v_flex().pl_2().pr_4().py_2().gap_1();
        let mut threads: BTreeSet<_> = self.threads.keys().cloned().collect();
        threads.insert(self.selected.clone());
        threads.insert(Thread::Room("#global".into()));
        for item in std::iter::once(&directory.local)
            .chain(directory.peers.iter().map(|p| &p.machine))
            .flat_map(|m| &m.projects)
        {
            if item.project.task().is_none() {
                threads.insert(Thread::Room(format!("#project/{}", item.project.id)));
            }
            threads.insert(Thread::Room(format!("#worktree/{}", item.project.worktree)));
        }
        let heading = |label: &'static str| {
            div()
                .text_xs()
                .px_2()
                .py_1()
                .text_color(muted())
                .child(label)
        };
        let mut direct = false;
        list = list.child(heading("Rooms"));
        for (index, thread) in ordered_threads(threads, &self.threads)
            .into_iter()
            .enumerate()
        {
            if !direct && matches!(thread, Thread::Direct(..)) {
                direct = true;
                list = list.child(heading("Direct messages").mt_3());
            }
            let selected = self.tab == Tab::Chat && thread == self.selected;
            let row = h_flex()
                .id(("conversation", index))
                .flex_none()
                .px_2()
                .map(|row| style::row(row, selected))
                .when(selected, |row| row.text_color(accent()));
            let row = match &thread {
                Thread::Room(room) => row
                    .py_1()
                    .child(div().min_w_0().truncate().child(directory.label(room))),
                Thread::Direct(a, b) => {
                    let owner = format!("{}/owner", directory.local.key);
                    let mut names = v_flex().min_w_0().flex_1().gap_2();
                    let participants = if a == b || b == &owner {
                        vec![a]
                    } else if a == &owner {
                        vec![b]
                    } else {
                        vec![a, b]
                    };
                    for address in participants {
                        names = names.child(self.people.label(
                            directory,
                            address,
                            format!("dm-{index}-{address}"),
                            Place::Sidebar,
                        ));
                    }
                    row.mb_1()
                        .py_2()
                        .border_1()
                        .border_color(if selected {
                            accent().opacity(0.55)
                        } else {
                            border()
                        })
                        .child(names)
                }
            };
            list = list.child(row.on_click(
                cx.listener(move |this, _, window, cx| this.select(thread.clone(), window, cx)),
            ));
        }
        scrollable("threads", &self.conversation_scroll, list)
    }

    /// Chat and Machines share the left panel and its width. The conversation
    /// is beside the one, the overview beside the other.
    fn split(
        &self,
        directory: &Directory,
        width: Pixels,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        // A width chosen in a wide window must not push the chat out of a
        // narrow one.
        let widest = (width - CHAT_MIN).max(SIDEBAR_MIN);
        let sidebar = v_flex()
            .size_full()
            .min_w_0()
            .child(self.navigation(cx))
            .map(|panel| {
                if self.tab == Tab::Machines {
                    panel.child(self.machines(directory, cx))
                } else {
                    panel.child(self.conversations(directory, cx))
                }
            });
        let wide = width - self.sidebar.min(widest) >= px(320.);
        let home = cx.entity().downgrade();
        let detail = if self.tab == Tab::Machines {
            self.overview(directory, width - self.sidebar.min(widest), cx)
                .into_any_element()
        } else {
            self.chat(directory, wide, window, cx).into_any_element()
        };
        h_resizable("home-split")
            .with_state(&self.split)
            .on_resize(move |split, _, cx| {
                let Some(width) = split.read(cx).sizes().first().copied() else {
                    return;
                };
                let saved = paths::client_dir()
                    .and_then(|folder| set_sidebar_width(&folder.join("home"), width));
                if let Err(error) = saved {
                    tracing::warn!("saving the Home panel width: {error:#}");
                }
                if home
                    .update(cx, |home, cx| {
                        home.sidebar = width;
                        cx.notify();
                    })
                    .is_err()
                {
                    tracing::debug!("Home closed while resizing");
                }
            })
            .child(
                resizable_panel()
                    .size(self.sidebar.min(widest))
                    .fixed()
                    .size_range(SIDEBAR_MIN..widest)
                    .child(sidebar),
            )
            .child(
                resizable_panel()
                    .size_range(CHAT_MIN..px(16384.))
                    .child(detail),
            )
    }

    fn chat(
        &self,
        directory: &Directory,
        wide: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let muted = muted();
        let messages = self
            .threads
            .get(&self.selected)
            .map_or(&[][..], Vec::as_slice);
        let mut history = v_flex().p_4().gap_4().when(messages.is_empty(), |list| {
            list.child(div().py_3().text_color(muted).child("No messages yet"))
        });
        let zone = TimeZone::try_system();
        let sender = match self.selected {
            Thread::Room(_) if wide => Place::RoomSender,
            _ => Place::ShortSender,
        };
        for message in messages {
            let stamp = zone
                .as_ref()
                .ok()
                .and_then(|zone| local_time(message.time, zone))
                .unwrap_or_else(|| "Time unavailable".into());
            history = history.child(
                v_flex()
                    .flex_none()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(self.people.label(
                                directory,
                                &message.sender,
                                format!("sender-{}", message.id()),
                                sender,
                            ))
                            .child(div().flex_none().text_color(muted).text_xs().child(stamp)),
                    )
                    .child(self.people.body(directory, message, window, cx)),
            );
        }
        let reply = self.selected.reply_to(directory, &self.people).is_some();
        let heading = match &self.selected {
            Thread::Room(room) => header()
                .px_4()
                .font_weight(FontWeight::SEMIBOLD)
                .child(div().min_w_0().truncate().child(directory.label(room))),
            Thread::Direct(a, b) => {
                let place = if wide {
                    Place::Heading
                } else {
                    Place::ShortHeading
                };
                header()
                    .px_4()
                    .gap_2()
                    .when(!wide, |row| {
                        row.flex_col().gap_0().items_start().justify_center()
                    })
                    .child(self.people.label(directory, a, "from".into(), place))
                    .when(a != b, |row| {
                        row.child(self.people.label(directory, b, "to".into(), place))
                    })
            }
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(heading)
            .child(style::follow_tail(&self.scroll))
            .child(scrollable("history", &self.scroll, history))
            .when(reply, |view| {
                view.child(
                    h_flex()
                        .flex_none()
                        .p_3()
                        .gap_2()
                        .border_t_1()
                        .border_color(border())
                        .child(self.chat_input(directory, cx))
                        .child(
                            primary("send", cx)
                                .label("Send")
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                        ),
                )
            })
            .when(!reply, |view| {
                view.child(
                    div()
                        .p_3()
                        .border_t_1()
                        .border_color(border())
                        .text_color(muted)
                        .child("Read-only conversation"),
                )
            })
    }
}

fn closed(cx: &mut App) {
    cx.global_mut::<Handle>().window = None;
    remember(false);
}

impl Render for Home {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let fleet = crate::fleet::shared(cx);
        self.people.set_badges(fleet.read(cx).badges());
        let status = self.error.clone().unwrap_or_else(|| {
            if self.busy {
                "Working...".into()
            } else {
                self.status.clone()
            }
        });
        let mut view = style::page();
        if !crate::workspace::system_title_bar(window) {
            let title = paths::window_title(paths::HOME_LABEL, paths::instance_name().as_deref());
            view = view.child(style::title_bar(title).on_close_window(|_, window, cx| {
                closed(cx);
                window.remove_window();
            }));
        }
        view = view
            .on_action(
                cx.listener(|this, _: &crate::workspace::FindSource, window, cx| {
                    this.start_source(None, "local".into(), window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::workspace::SearchProject, window, cx| {
                    this.start_search(search::Scope::All, window, cx);
                }),
            );
        if let Some(directory) = &self.directory {
            let width = window.viewport_size().width;
            let row = h_flex().flex_1().min_h_0().items_start();
            view = view.child(if self.tab == Tab::Search {
                row.child(self.search_panel(directory, width, cx))
            } else if self.tab == Tab::Source {
                row.child(self.source_panel(directory, cx))
            } else if self.tab == Tab::Quota {
                row.child(self.quota_panel(width, cx))
            } else if self.tab == Tab::Projects {
                row.child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.navigation(cx))
                        .child(self.setup(directory, cx)),
                )
            } else {
                row.child(self.split(directory, width, window, cx))
            });
        } else {
            view = view.child(div().p_4().child("Connecting to Deck..."));
        }
        view.child(crate::transfers::bar(window, cx))
            .when(!status.is_empty(), |view| {
                view.child(div().p_2().bg(hover()).child(status))
            })
    }
}

#[cfg(feature = "test-support")]
pub(crate) async fn test_chat(cx: &mut gpui_kit::AsyncApp) {
    use gpui_kit::{base::TextSelection, point};
    struct Chat;
    impl Render for Chat {
        fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
            let directory = Directory {
                local: deck_protocol::control::Machine {
                    key: "desktop".into(),
                    name: "desktop".into(),
                    ..Default::default()
                },
                peers: vec![],
            };
            let people = People::new(&directory, &BTreeMap::new());
            let mut page = style::page();
            for (sequence, text) in [
                (1, "Verify the build"),
                (2, "Ask desktop/owner about the build"),
            ] {
                let message = Message {
                    origin: "desktop".into(),
                    sequence,
                    time: 0,
                    sender: "desktop/39".into(),
                    to: "desktop/42".into(),
                    mentions: vec![],
                    broadcast: vec![],
                    text: text.into(),
                };
                page = page.child(
                    div()
                        .h(px(48.))
                        .child(people.body(&directory, &message, window, cx)),
                );
            }
            page
        }
    }
    let opened = cx.update(|cx| {
        crate::connection::test_ui::test_only_open(
            gpui_kit::WindowOptions::default(),
            cx,
            |_, cx| cx.new(|_| Chat),
        )
    });
    let (window, _) = opened.await.expect("opening chat");
    for (y, prefix) in [(10., "Verify"), (58., "Ask")] {
        let selection = window
            .update(cx, |_, window, cx| {
                window.draw(cx).clear(cx);
                let position = point(px(24.), px(y));
                let start = std::time::Instant::now();
                crate::connection::test_ui::drag(
                    point(px(0.), px(y)),
                    point(px(74.), px(y)),
                    window,
                    cx,
                );
                window.draw(cx).clear(cx);
                let selection = TextSelection::selected_text(window, cx);
                assert!(
                    selection.starts_with(prefix),
                    "chat selection {selection:?}"
                );
                crate::connection::test_ui::copy_and_open_menu(
                    selection.trim(),
                    position,
                    window,
                    cx,
                );
                window.draw(cx).clear(cx);
                if deck_protocol::profiling() {
                    tracing::info!(elapsed=?start.elapsed(),"chat selection and menu");
                }
                selection
            })
            .expect("selecting a chat message");
        window
            .update(cx, |_, window, cx| {
                crate::connection::test_ui::check_copy_menu(
                    selection.trim_end_matches('\n'),
                    window,
                    cx,
                );
            })
            .expect("checking the chat menu");
    }
    window
        .update(cx, |_, window, _| window.remove_window())
        .expect("closing chat");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_width_is_kept_and_never_below_the_minimum() {
        let folder = tempfile::tempdir().unwrap();
        assert_eq!(sidebar_width(folder.path()).unwrap(), SIDEBAR);
        set_sidebar_width(folder.path(), px(512.5)).unwrap();
        assert_eq!(sidebar_width(folder.path()).unwrap(), px(512.5));
        set_sidebar_width(folder.path(), px(10.)).unwrap();
        assert_eq!(sidebar_width(folder.path()).unwrap(), SIDEBAR_MIN);
    }

    #[test]
    fn home_reopens_only_on_the_client_that_left_it_open() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        assert!(!was_open(&first).unwrap());
        set_open(&first, true).unwrap();
        assert!(was_open(&first).unwrap());
        assert!(!was_open(&second).unwrap());
        set_open(&first, true).unwrap();
        set_open(&first, false).unwrap();
        assert!(!was_open(&first).unwrap());
    }

    #[test]
    fn home_retries_an_interrupted_first_read_without_participant_history() {
        use deck_protocol::{ClientMessage, HostMessage, control::Machine, secure};

        let folder = tempfile::tempdir().unwrap();
        let identity = || secure::Identity::load_or_create_at(&folder.path().join("key")).unwrap();
        let host = identity();
        let local = identity();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let connect = || Link::connect(address, &secure::key_to_hex(local.public_key()), &local);
        let server = std::thread::Builder::new()
            .name("old-home-host".into())
            .spawn(move || {
                for legacy in [false, true] {
                    let (mut reader, mut writer, stream) = crate::connection::tests::welcome_next(&listener, &host, || {});
                    stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                    stream.set_nodelay(true).unwrap();
                    for _ in 0..2 {
                        let mut answer = |expected, reply| {
                            let request = reader.read_frame::<ClientMessage>().unwrap().unwrap();
                            assert_eq!(request, ClientMessage::Command(Box::new(expected)));
                            writer.write_frame(&HostMessage::Reply(Box::new(Ok(reply)))).unwrap();
                        };
                        answer(Command::Directory, Reply::Directory(Directory {
                            local: Machine::default(),
                            peers: vec![],
                        }));
                        if !legacy {
                            assert!(matches!(
                                reader.read_frame::<ClientMessage>().unwrap(),
                                Some(ClientMessage::Command(request)) if matches!(*request, Command::HomeHistory { .. })
                            ));
                            // An older host closes on the unknown command.
                            break;
                        }
                        answer(Command::History(Clock::new()), Reply::Messages(vec![]));
                    }
                }
            }).unwrap();
        let page = refresh(None, Clock::new(), 0, connect).unwrap();
        let page = refresh(Some(page.link), Clock::new(), 0, connect).unwrap();
        assert_eq!(page.participants, Vec::new());
        server.join().unwrap();
    }

    #[test]
    fn local_timestamps_follow_the_viewers_zone_at_the_time_of_the_message() {
        let zone = TimeZone::get("America/New_York").unwrap();
        let before = "2026-03-08T06:59:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_second();
        let before = u64::try_from(before).unwrap();
        assert_eq!(local_time(before, &zone).as_deref(), Some("01:59"));
        assert_eq!(local_time(before + 60, &zone).as_deref(), Some("03:00"));
        let phoenix = TimeZone::get("America/Phoenix").unwrap();
        assert_eq!(local_time(before, &phoenix).as_deref(), Some("23:59"));
        assert_eq!(local_time(u64::MAX, &zone), None);
    }

    #[test]
    fn home_allows_direct_replies_only_to_agents_and_owners() {
        use deck_protocol::{
            SurfaceIcon, SurfaceId,
            control::{Machine, Session},
        };

        let session = |id, icon, state: &str| Session {
            awaits: Some(false),
            seen: false,
            id: SurfaceId(id),
            icon,
            title: "Claude Code".into(),
            directory: String::new(),
            project: None,
            state: state.into(),
        };
        let directory = Directory {
            local: Machine {
                key: "desktop".into(),
                sessions: vec![
                    session(1, SurfaceIcon::Terminal, "running"),
                    session(2, SurfaceIcon::Neovim, "running"),
                    session(3, SurfaceIcon::ClaudeCode, "working"),
                    session(4, SurfaceIcon::Codex, "waiting"),
                    session(5, SurfaceIcon::Codex, "ended"),
                ],
                ..Machine::default()
            },
            peers: vec![],
        };
        let people = People::new(&directory, &BTreeMap::new());
        let reply = |to| Thread::direct("desktop/owner", to).reply_to(&directory, &people);
        for address in ["desktop/1", "desktop/2", "desktop/5", "desktop/6"] {
            assert_eq!(reply(address), None, "{address}");
        }
        for address in ["desktop/3", "desktop/4", "desktop/owner"] {
            assert_eq!(reply(address).as_deref(), Some(address));
        }
        assert_eq!(
            Thread::Room("#global".into())
                .reply_to(&directory, &people)
                .as_deref(),
            Some("#global")
        );
    }

    #[test]
    fn chat_drafts_stay_in_their_own_conversation() {
        let room = Thread::Room("#global".into());
        let dm = Thread::direct("mac/owner", "wintermute/2");
        let mut drafts = ChatDrafts::default();
        assert!(drafts.switch(&dm, "private ".into(), &room).is_empty());
        assert_eq!(drafts.switch(&room, "public".into(), &dm), "private ");
        assert_eq!(drafts.switch(&dm, "ok".into(), &room), "public");
        assert!(!drafts.delivered(&dm, "ok", &room, "ok"));
        assert!(drafts.switch(&room, "ok".into(), &dm).is_empty());
        assert!(!drafts.delivered(&dm, "ok", &dm, "ok "));
        assert!(drafts.delivered(&dm, "ok", &dm, "ok"));
    }

    #[test]
    fn recent_local_dm_precedes_old_remote_threads_regardless_of_machine_keys() {
        let room = Thread::Room("#global".into());
        let unsent = Thread::direct("desktop/owner", "desktop/42");
        let message = |sender: &str, sequence| Message {
            origin: sender.split('/').next().unwrap().into(),
            sequence,
            time: sequence,
            sender: sender.into(),
            to: "desktop/39".into(),
            mentions: vec![],
            broadcast: vec![],
            text: "Hello".into(),
        };
        let older = message("another/25", 2);
        let remote = Thread::of(&older);
        let reply = message("desktop/42", 3);
        let local = Thread::of(&reply);
        let history = BTreeMap::from([
            (remote.clone(), vec![older]),
            (local.clone(), vec![message("desktop/42", 1), reply]),
        ]);
        let threads = BTreeSet::from([local.clone(), remote.clone(), unsent.clone(), room.clone()]);
        assert!(ordered_threads(threads, &history) == [room, unsent, local, remote]);
    }

    #[test]
    fn direct_history_is_bidirectional_but_only_a_participant_can_reply() {
        let thread = Thread::direct("mac/1", "wintermute/2");
        assert!(thread == Thread::direct("wintermute/2", "mac/1"));
        assert!(thread.destination("local/owner").is_none());
        assert_eq!(thread.destination("mac/1").as_deref(), Some("wintermute/2"));
        assert_eq!(thread.destination("wintermute/2").as_deref(), Some("mac/1"));
    }
}

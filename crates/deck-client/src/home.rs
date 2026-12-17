//! One overview per client. The local host owns the directory and message history.
mod machines;
mod participants;
mod style;

use anyhow::bail;
use deck_protocol::control::{Clock, Command, Directory, Link, Message, Participant, Reply};
use deck_protocol::paths;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, h_flex, v_flex};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, FontWeight, Global,
    InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Render, ScrollHandle,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, WindowBounds,
    WindowOptions, actions, div, prelude::FluentBuilder as _, px, size,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use participants::{People, Place};
use style::{accent, border, header, hover, muted, primary, scrollable};
actions!(deck, [OpenHome]);

#[derive(Default)]
struct Handle(Option<AnyWindowHandle>);
impl Global for Handle {}

pub(super) fn register(cx: &mut App) {
    cx.set_global(Handle::default());
    cx.bind_keys([KeyBinding::new("ctrl-alt-h", OpenHome, None)]);
    cx.on_action(|_: &OpenHome, cx| open(cx));
}

const OPEN_MARKER: &str = "home.open";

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

pub(super) fn restore(cx: &mut App) {
    match paths::client_dir().and_then(|folder| was_open(&folder)) {
        Ok(true) => open(cx),
        Ok(false) => {}
        Err(error) => tracing::warn!(%error, "could not read whether Deck Home was open"),
    }
}

fn open(cx: &mut App) {
    if let Some(handle) = cx.global::<Handle>().0
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1160.), px(740.)),
            cx,
        ))),
        app_id: cfg!(target_os = "linux").then(|| deck_protocol::paths::APP_ID.to_owned()),
        ..WindowOptions::default()
    };
    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        window.set_window_title(&format!("{} - Home", paths::window_title()));
        cx.global_mut::<Handle>().0 = Some(window.window_handle());
        // Record the open immediately so even a forced restart restores Home.
        // Only an explicit window close clears it. App teardown releases the
        // view too, but does not ask the window to close.
        remember(true);
        window.on_window_should_close(cx, |_, cx| {
            cx.global_mut::<Handle>().0 = None;
            remember(false);
            true
        });
        cx.new(|cx| Home::new(window, cx))
    });
    cx.spawn(async move |_| {
        if let Err(error) = opened.await {
            tracing::error!(%error,"could not open Deck Home");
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
            // Earlier protocol 11 hosts close the link on an unknown command.
            // Retry this read only on the first poll. A later disconnect
            // starts a fresh negotiation, including after a host upgrade.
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

struct Home {
    directory: Option<Directory>,
    people: People,
    threads: BTreeMap<Thread, Vec<Message>>,
    selected: Thread,
    projects: bool,
    collapsed: BTreeSet<machines::Branch>,
    machine_scroll: ScrollHandle,
    conversation_scroll: ScrollHandle,
    project_scroll: ScrollHandle,
    scroll: ScrollHandle,
    source: Entity<InputState>,
    name: Entity<InputState>,
    path: Entity<InputState>,
    remote: Entity<InputState>,
    peers: Entity<InputState>,
    destination: Entity<InputState>,
    composer: Entity<InputState>,
    busy: bool,
    status: String,
    error: Option<String>,
    _refresh: Task<()>,
    _subscriptions: Vec<Subscription>,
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
    fn new(window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        let mut field =
            |hint: &'static str| cx.new(|cx| InputState::new(window, cx).placeholder(hint));
        let source = field("Absolute path to this machine's source folder");
        let name = field("Project name");
        let path = field("Local checkout override (optional)");
        let remote = field("Git origin, inferred for existing checkouts");
        let peers = field("Also register on these machines, separated by spaces");
        let destination = field("machine/id or #room");
        let composer = field("Write a message");
        let subscriptions = vec![
            cx.subscribe_in(&composer, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.send(window, cx);
                }
            }),
            cx.subscribe_in(&destination, window, |this, _, event, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.go(cx);
                }
            }),
        ];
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
                            this.directory = Some(directory);
                            for message in messages {
                                clock.insert(message.origin.clone(), message.sequence);
                                let thread = Thread::of(&message);
                                if thread == this.selected {
                                    this.scroll.scroll_to_bottom();
                                }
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
        Self {
            directory: None,
            people: People::default(),
            threads: BTreeMap::new(),
            selected: Thread::Room("#global".into()),
            projects: false,
            collapsed: BTreeSet::new(),
            machine_scroll: ScrollHandle::new(),
            conversation_scroll: ScrollHandle::new(),
            project_scroll: ScrollHandle::new(),
            scroll: ScrollHandle::new(),
            source,
            name,
            path,
            remote,
            peers,
            destination,
            composer,
            busy: false,
            status: String::new(),
            error: None,
            _refresh: poll,
            _subscriptions: subscriptions,
        }
    }
    fn select(&mut self, thread: Thread, cx: &mut Context<'_, Self>) {
        self.selected = thread;
        self.projects = false;
        self.status.clear();
        self.scroll.scroll_to_bottom();
        cx.notify();
    }
    fn go(&mut self, cx: &mut Context<'_, Self>) {
        let Some(directory) = &self.directory else {
            return;
        };
        match directory.resolve(&value(&self.destination, cx)) {
            Ok(target) => {
                let thread = if target.starts_with('#') {
                    Thread::Room(target)
                } else if self.people.can_dm(&target) {
                    Thread::direct(&format!("{}/owner", directory.local.key), &target)
                } else {
                    self.status = "Choose a Claude Code or Codex tab, or a machine owner.".into();
                    cx.notify();
                    return;
                };
                self.select(thread, cx);
            }
            Err(error) => {
                self.status = error.to_string();
                cx.notify();
            }
        }
    }
    fn submit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
        sent: Option<String>,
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
                        if sent.is_some_and(|s| s == value(&this.composer, cx)) {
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
        let Some(text) = optional(&self.composer, cx) else {
            return;
        };
        self.submit(window, cx, Some(text.clone()), move || {
            Link::local()?.call(Command::Send {
                session: None,
                to,
                text,
            })?;
            Ok(String::new())
        });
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
        let source = directory
            .local
            .source
            .clone()
            .unwrap_or_else(|| "Choose a parent folder for new checkouts".into());
        let save = Button::new("source")
            .label("Save folder")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| {
                let source = value(&this.source, cx);
                this.submit(window, cx, None, move || {
                    Link::local()?.call(Command::SetSource(source))?;
                    Ok("Source folder saved".into())
                });
            }));
        let register = Button::new("register")
            .custom(primary(cx))
            .label("Use existing")
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, window, cx| this.register_project(false, window, cx)));
        let clone = Button::new("clone")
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
                .child(Input::new(&self.name))
                .child(Input::new(&self.path))
                .child(Input::new(&self.remote))
                .child(Input::new(&self.peers))
                .child(h_flex().gap_2().child(register).child(clone));
        for machine in
            std::iter::once(&directory.local).chain(directory.peers.iter().map(|p| &p.machine))
        {
            for checkout in &machine.projects {
                form = form.child(
                    v_flex()
                        .gap_1()
                        .child(format!("{} on {}", checkout.project.name, machine.name))
                        .child(div().text_color(muted).child(checkout.path.clone())),
                );
            }
        }
        scrollable("setup", &self.project_scroll, form)
    }

    fn navigation(&self, cx: &Context<'_, Self>) -> gpui_kit::Div {
        let mut tabs = header().gap_4();
        for (title, projects) in [("Chat", false), ("Projects", true)] {
            let selected = self.projects == projects;
            tabs = tabs.child(
                h_flex()
                    .id(title)
                    .h_full()
                    .px_1()
                    .cursor_pointer()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if selected {
                        style::foreground()
                    } else {
                        muted()
                    })
                    .border_b_2()
                    .border_color(if selected {
                        accent()
                    } else {
                        style::background()
                    })
                    .hover(|tab| tab.text_color(accent()))
                    .child(title)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.projects = projects;
                        this.status.clear();
                        cx.notify();
                    })),
            );
        }
        tabs
    }

    fn conversations(&self, directory: &Directory, cx: &Context<'_, Self>) -> impl IntoElement {
        let muted = muted();
        let mut list = v_flex().pl_2().pr_4().py_2().gap_1();
        let mut threads: BTreeSet<_> = self.threads.keys().cloned().collect();
        threads.insert(self.selected.clone());
        threads.insert(Thread::Room("#global".into()));
        for item in std::iter::once(&directory.local)
            .chain(directory.peers.iter().map(|p| &p.machine))
            .flat_map(|m| &m.projects)
        {
            threads.insert(Thread::Room(format!("#project/{}", item.project.id)));
            threads.insert(Thread::Room(format!("#worktree/{}", item.project.worktree)));
        }
        let mut direct = false;
        list = list.child(
            div()
                .text_xs()
                .px_2()
                .py_1()
                .text_color(muted)
                .child("Rooms"),
        );
        for (index, thread) in threads.into_iter().enumerate() {
            if !direct && matches!(thread, Thread::Direct(..)) {
                direct = true;
                list = list.child(
                    div()
                        .text_xs()
                        .mt_3()
                        .px_2()
                        .py_1()
                        .text_color(muted)
                        .child("Direct messages"),
                );
            }
            let selected = !self.projects && thread == self.selected;
            let row = h_flex()
                .id(("conversation", index))
                .flex_none()
                .gap_1()
                .px_2()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .hover(|row| row.bg(hover()))
                .when(selected, |row| {
                    row.bg(accent().opacity(0.17)).text_color(accent())
                });
            let row = match &thread {
                Thread::Room(room) => row.child(directory.label(room)),
                Thread::Direct(a, b) => {
                    let owner = format!("{}/owner", directory.local.key);
                    let mut names = v_flex().min_w_0().flex_1().gap_1();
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
                    let conversation = thread.clone();
                    row.child(names).child(
                        style::icon_button(
                            ("chat", index),
                            gpui_kit::assets::IconName::MessageSquare,
                            "Open conversation",
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.select(conversation.clone(), cx);
                        })),
                    )
                }
            };
            list = list.child(
                row.on_click(cx.listener(move |this, _, _, cx| this.select(thread.clone(), cx))),
            );
        }
        v_flex()
            .w(px(274.))
            .max_w(gpui_kit::relative(0.30))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(border())
            .child(self.navigation(cx))
            .child(scrollable("threads", &self.conversation_scroll, list))
            .child(
                h_flex()
                    .flex_none()
                    .p_3()
                    .gap_1()
                    .border_t_1()
                    .border_color(border())
                    .child(Input::new(&self.destination))
                    .child(
                        Button::new("go")
                            .ghost()
                            .icon(gpui_kit::assets::IconName::ArrowRight)
                            .tooltip("Open conversation")
                            .accessibility_label("Open conversation")
                            .on_click(cx.listener(|this, _, _, cx| this.go(cx))),
                    ),
            )
    }

    fn chat(&self, directory: &Directory, cx: &Context<'_, Self>) -> impl IntoElement {
        let muted = muted();
        let messages = self
            .threads
            .get(&self.selected)
            .map_or(&[][..], Vec::as_slice);
        let mut history = v_flex().p_4().gap_4().when(messages.is_empty(), |list| {
            list.child(div().py_3().text_color(muted).child("No messages yet"))
        });
        for message in messages {
            let minutes = message.time / 60;
            let stamp = format!("{:02}:{:02} UTC", minutes / 60 % 24, minutes % 60);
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
                                Place::Sender,
                            ))
                            .child(div().flex_none().text_color(muted).text_xs().child(stamp)),
                    )
                    .child(self.people.body(directory, message)),
            );
        }
        let reply = self.selected.reply_to(directory, &self.people).is_some();
        let heading = match &self.selected {
            Thread::Room(room) => header()
                .px_4()
                .font_weight(FontWeight::SEMIBOLD)
                .child(div().min_w_0().truncate().child(directory.label(room))),
            Thread::Direct(a, b) => header()
                .px_4()
                .gap_2()
                .child(
                    self.people
                        .label(directory, a, "from".into(), Place::Heading),
                )
                .when(a != b, |row| {
                    row.child(self.people.label(directory, b, "to".into(), Place::Heading))
                }),
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(heading)
            .child(scrollable("history", &self.scroll, history))
            .when(reply, |view| {
                view.child(
                    h_flex()
                        .flex_none()
                        .p_3()
                        .gap_2()
                        .border_t_1()
                        .border_color(border())
                        .child(Input::new(&self.composer))
                        .child(
                            Button::new("send")
                                .label("Send")
                                .custom(primary(cx))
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
                        .child("This conversation is read-only."),
                )
            })
    }
}
impl Render for Home {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let status = self.error.clone().unwrap_or_else(|| {
            if self.busy {
                "Working...".into()
            } else {
                self.status.clone()
            }
        });
        let mut view = v_flex()
            .size_full()
            .bg(style::background())
            .text_color(style::foreground())
            .text_sm();
        if let Some(directory) = &self.directory {
            let row = h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .child(self.machines(directory, cx));
            view = view.child(if self.projects {
                row.child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.navigation(cx))
                        .child(self.setup(directory, cx)),
                )
            } else {
                row.child(self.conversations(directory, cx))
                    .child(self.chat(directory, cx))
            });
        } else {
            view = view.child(div().p_4().child("Connecting to Deck..."));
        }
        view.when(!status.is_empty(), |view| {
            view.child(div().p_2().bg(hover()).child(status))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn home_reads_a_protocol_11_host_without_participant_history() {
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
    fn home_offers_direct_messages_only_to_agents_and_owners() {
        use deck_protocol::{
            SurfaceIcon, SurfaceId,
            control::{Machine, Session},
        };

        let session = |id, icon, state: &str| Session {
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
    fn direct_history_is_bidirectional_but_only_a_participant_can_reply() {
        let thread = Thread::direct("mac/1", "wintermute/2");
        assert!(thread == Thread::direct("wintermute/2", "mac/1"));
        assert!(thread.destination("local/owner").is_none());
        assert_eq!(thread.destination("mac/1").as_deref(), Some("wintermute/2"));
        assert_eq!(thread.destination("wintermute/2").as_deref(), Some("mac/1"));
    }
}

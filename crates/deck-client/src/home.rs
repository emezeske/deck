//! One overview per client. The local host owns the directory and message history.
use anyhow::bail;
use deck_protocol::control::{Clock, Command, Directory, Link, Message, Reply};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, Global,
    InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Render, ScrollHandle,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, WindowBounds,
    WindowOptions, actions, div, prelude::FluentBuilder as _, px, rgb, size,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::workspace::Target;
actions!(deck, [OpenHome]);

#[derive(Default)]
struct Handle(Option<AnyWindowHandle>);
impl Global for Handle {}

pub(super) fn register(cx: &mut App) {
    cx.set_global(Handle::default());
    cx.bind_keys([KeyBinding::new("ctrl-alt-h", OpenHome, None)]);
    cx.on_action(|_: &OpenHome, cx| open(cx));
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
        window.set_window_title(&format!("{} - Home", deck_protocol::paths::window_title()));
        cx.global_mut::<Handle>().0 = Some(window.window_handle());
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
    fn title(&self, directory: &Directory) -> String {
        match self {
            Self::Room(room) => directory.label(room),
            Self::Direct(a, b) => format!("{} / {}", directory.label(a), directory.label(b)),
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
}

fn refresh(
    previous: Option<Link>,
    clock: Clock,
) -> anyhow::Result<(Link, Directory, Vec<Message>)> {
    let mut link = match previous {
        Some(link) => link,
        None => Link::local()?,
    };
    let directory = link.directory()?;
    let Reply::Messages(messages) = link.call(Command::History(clock))? else {
        bail!("expected conversation history")
    };
    Ok((link, directory, messages))
}

struct Home {
    directory: Option<Directory>,
    threads: BTreeMap<Thread, Vec<Message>>,
    selected: Thread,
    projects: bool,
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
        let destination = field("machine/session or #room/name");
        let composer = field("Write as owner. Mention @machine/session to notify an agent.");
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
            loop {
                let previous = link.take();
                let cursor = clock.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { refresh(previous, cursor) })
                    .await;
                let mut more = false;
                if this
                    .update(cx, |this, cx| match result {
                        Ok((connection, directory, messages)) => {
                            link = Some(connection);
                            more = messages.len() == 64;
                            let changed = this.directory.as_ref() != Some(&directory)
                                || !messages.is_empty()
                                || this.error.is_some();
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
            threads: BTreeMap::new(),
            selected: Thread::Room("#global".into()),
            projects: false,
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
                } else {
                    Thread::direct(&format!("{}/owner", directory.local.key), &target)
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
        let Some(to) = self
            .selected
            .destination(&format!("{}/owner", directory.local.key))
        else {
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
        let muted = cx.theme().muted_foreground;
        let mut form=v_flex().id("setup").overflow_y_scroll().flex_1().min_w_0().p_5().gap_3()
            .child(div().text_lg().child("Projects"))
            .child(format!("Source folder on {}",directory.local.name))
            .child(div().text_color(muted).child(directory.local.source.clone().unwrap_or_else(||"Choose a parent folder for new checkouts".into())))
            .child(h_flex().gap_2().child(Input::new(&self.source))
                .child(Button::new("source").label("Save folder").disabled(self.busy).on_click(cx.listener(|this,_,window,cx|{
                    let source=value(&this.source,cx);
                    this.submit(window,cx,None,move||{
                        Link::local()?.call(Command::SetSource(source))?;
                        Ok("Source folder saved".into())
                    });
                }))))
            .child(div().mt_3().child("Register a project"))
            .child(div().text_color(muted).child("Each machine defaults to its source folder plus the project name. Choose a custom checkout on that machine."))
            .child(Input::new(&self.name)).child(Input::new(&self.path)).child(Input::new(&self.remote)).child(Input::new(&self.peers))
            .child(h_flex().gap_2()
                .child(Button::new("register").primary().label("Use existing").disabled(self.busy).on_click(cx.listener(|this,_,window,cx|this.register_project(false,window,cx))))
                .child(Button::new("clone").label("Clone missing checkouts").disabled(self.busy).on_click(cx.listener(|this,_,window,cx|this.register_project(true,window,cx)))));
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
        form
    }

    fn machines(directory: &Directory, cx: &Context<'_, Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mut list = v_flex()
            .id("machines")
            .overflow_y_scroll()
            .w(px(310.))
            .flex_none()
            .h_full()
            .p_3()
            .gap_2()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .justify_between()
                    .child(div().text_lg().child("Machines"))
                    .child(
                        Button::new("connect")
                            .small()
                            .ghost()
                            .label("Connect")
                            .on_click(|_, _, cx| crate::host_list::open(cx)),
                    ),
            );
        for (index, (machine, online, address)) in std::iter::once((&directory.local, true, None))
            .chain(
                directory
                    .peers
                    .iter()
                    .map(|p| (&p.machine, p.online, p.address)),
            )
            .enumerate()
        {
            let target = address.map_or(Target::Local, |address| Target::Remote {
                machine: machine.name.clone(),
                addresses: vec![address.to_string()],
                key: Some(machine.key.clone()),
            });
            let can_open = online && (index == 0 || address.is_some());
            let host = target.clone();
            let presence = if index == 0 {
                "Local"
            } else if online {
                "Online"
            } else {
                "Offline"
            };
            let mut group = v_flex().flex_none().gap_1().mt_2().child(
                h_flex()
                    .justify_between()
                    .child(
                        Button::new(("host", index))
                            .small()
                            .label(machine.name.clone())
                            .disabled(!can_open)
                            .on_click(move |_, _, cx| crate::open_host_window(host.clone(), cx)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if online {
                                rgb(0x0071_d6ad).into()
                            } else {
                                muted
                            })
                            .child(presence),
                    ),
            );
            if machine.sessions.is_empty() {
                group = group.child(div().pl_2().py_1().text_color(muted).child("No sessions"));
            }
            for session in &machine.sessions {
                let id = session.id;
                let open = target.clone();
                let key = format!("{}-{}", machine.key, id.0);
                let dm = Thread::direct(
                    &format!("{}/owner", directory.local.key),
                    &format!("{}/{}", machine.key, id.0),
                );
                let state = match session
                    .project
                    .as_ref()
                    .and_then(|p| directory.project(p).ok())
                {
                    Some(p) => format!("{}   {}   {}", id.0, p.name, session.state),
                    None => format!("{}   {}", id.0, session.state),
                };
                group = group.child(
                    h_flex()
                        .gap_1()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .hover(|row| row.bg(cx.theme().secondary))
                        .child(
                            v_flex()
                                .id(gpui_kit::SharedString::from(key.clone()))
                                .min_w_0()
                                .flex_1()
                                .when(can_open, |row| {
                                    row.cursor_pointer().on_click(move |_, _, cx| {
                                        crate::open_at(open.clone(), Some(id), cx);
                                    })
                                })
                                .child(div().truncate().child(session.title.clone()))
                                .child(div().text_xs().text_color(muted).child(state)),
                        )
                        .child(
                            Button::new(gpui_kit::SharedString::from(format!("dm-{key}")))
                                .ghost()
                                .small()
                                .label("DM")
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.select(dm.clone(), cx)),
                                ),
                        ),
                );
            }
            list = list.child(group);
        }
        list
    }

    fn conversations(&self, directory: &Directory, cx: &Context<'_, Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mut list = v_flex()
            .id("threads")
            .overflow_y_scroll()
            .w(px(250.))
            .h_full()
            .flex_none()
            .p_3()
            .gap_1()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(div().text_lg().mb_2().child("Conversations"))
            .child(Input::new(&self.destination).small())
            .child(
                Button::new("go")
                    .small()
                    .label("Open conversation")
                    .on_click(cx.listener(|this, _, _, cx| this.go(cx))),
            );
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
                .mt_3()
                .p_1()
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
                        .p_1()
                        .text_color(muted)
                        .child("Direct messages"),
                );
            }
            let selected = !self.projects && thread == self.selected;
            let hover = cx.theme().secondary;
            list = list.child(
                div()
                    .id(("conversation", index))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(move |row| row.bg(hover))
                    .when(selected, |row| row.bg(rgb(0x0026_435a)))
                    .child(thread.title(directory))
                    .on_click(cx.listener(move |this, _, _, cx| this.select(thread.clone(), cx))),
            );
        }
        list
    }

    fn chat(&self, directory: &Directory, cx: &Context<'_, Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let messages = self
            .threads
            .get(&self.selected)
            .map_or(&[][..], Vec::as_slice);
        let mut history = v_flex()
            .id("history")
            .track_scroll(&self.scroll)
            .overflow_y_scroll()
            .min_h_0()
            .flex_1()
            .gap_3()
            .when(messages.is_empty(), |list| {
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
                            .child(
                                div()
                                    .text_color(rgb(0x0085_c2f9))
                                    .child(directory.label(&message.sender)),
                            )
                            .child(div().text_color(muted).text_xs().child(stamp)),
                    )
                    .child(div().child(message.text.clone())),
            );
        }
        let reply = self
            .selected
            .destination(&format!("{}/owner", directory.local.key))
            .is_some();
        v_flex().flex_1().min_w_0().h_full().p_4().gap_3()
            .child(div().text_lg().child(self.selected.title(directory)))
            .child(history)
            .when(reply,|view|view.child(h_flex().gap_2().child(Input::new(&self.composer))
                .child(Button::new("send").label("Send").primary().disabled(self.busy)
                    .on_click(cx.listener(|this,_,window,cx|this.send(window,cx))))))
            .when(!reply,|view|view.child(div().text_color(muted).child("Viewing a conversation between other participants. Use DM to write to either one.")))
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
            .bg(cx.theme().background)
            .text_sm()
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(div().flex_1().text_lg().child("Deck Home"))
                    .child(
                        Button::new("chat")
                            .small()
                            .label("Chat")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.projects = false;
                                cx.notify();
                            })),
                    )
                    .child(Button::new("projects").small().label("Projects").on_click(
                        cx.listener(|this, _, _, cx| {
                            this.projects = true;
                            cx.notify();
                        }),
                    )),
            );
        if let Some(directory) = &self.directory {
            let row = h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .child(Self::machines(directory, cx));
            view = view.child(if self.projects {
                row.child(self.setup(directory, cx))
            } else {
                row.child(self.conversations(directory, cx))
                    .child(self.chat(directory, cx))
            });
        } else {
            view = view.child(div().p_4().child("Connecting to Deck..."));
        }
        view.when(!status.is_empty(), |view| {
            view.child(div().p_2().bg(cx.theme().secondary).child(status))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Thread;

    #[test]
    fn direct_history_is_bidirectional_but_only_a_participant_can_reply() {
        let thread = Thread::direct("mac/1", "wintermute/2");
        assert!(thread == Thread::direct("wintermute/2", "mac/1"));
        assert!(thread.destination("local/owner").is_none());
        assert_eq!(thread.destination("mac/1").as_deref(), Some("wintermute/2"));
        assert_eq!(thread.destination("wintermute/2").as_deref(), Some("mac/1"));
    }
}

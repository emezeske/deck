//! A focused draft or transcript advertises an opaque generation, never a pointer.
//! Keep the property even while offline so a lost pipe cannot turn a
//! Deck gesture into a clipboard paste in a different application.
mod local;
mod pipe;
pub(crate) use local::{Endpoint, Pending, bind, field};
pub(crate) use wire::Outcome;
mod target;
pub(crate) mod vocabulary;
mod wire;
use super::{Conversation, TextareaState};
use crate::style;
use futures::StreamExt as _;
use gpui_kit::InteractiveElement as _;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::{
    AnyWindowHandle, App, Context, Entity, Focusable as _, Global, IntoElement, ParentElement as _,
    Styled as _, WeakEntity, Window,
    assets::IconName,
    component::{Disableable as _, h_flex, v_flex},
    div, px,
};
use raw_window_handle::RawWindowHandle;
use std::{
    ops::Range,
    time::{Duration, Instant},
};
use target::Target;
use tokio::sync::mpsc::Sender;
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND},
        UI::WindowsAndMessaging::{GetPropW, RemovePropW, SetPropW},
    },
    core::w,
};
use wire::{Deck, Sotto};

#[derive(Default)]
struct Bus {
    sender: Option<Sender<Deck>>,
    panels: Vec<(AnyWindowHandle, WeakEntity<Conversation>)>,
    fields: Vec<(AnyWindowHandle, WeakEntity<local::Endpoint>)>,
    latest: u64,
    connection: Option<pipe::Connection>,
}
impl Global for Bus {}

fn install(cx: &mut App) {
    if cx.has_global::<Bus>() {
        return;
    }
    cx.set_global(Bus::default());
    let (tx, mut notices) = futures::channel::mpsc::channel(16);
    match pipe::Connection::start(tx) {
        Ok(connection) => cx.global_mut::<Bus>().connection = Some(connection),
        Err(error) => {
            tracing::warn!(%error, "starting Sotto connection");
            return;
        }
    }
    cx.spawn(async move |cx| {
        while let Some(notice) = notices.next().await {
            cx.update(|cx| dispatch(&notice, cx));
        }
    })
    .detach();
}

fn dispatch(notice: &pipe::Notice, cx: &mut App) {
    use pipe::Notice;
    let bus = cx.global_mut::<Bus>();
    match notice {
        Notice::Connected(sender) => {
            bus.sender = Some(sender.clone());
            bus.latest = 0;
        }
        Notice::Lost => bus.sender = None,
        Notice::Message(Sotto::Begin { id, .. }) => {
            if *id <= bus.latest {
                return;
            }
            bus.latest = *id;
        }
        Notice::Message(_) => {}
    }
    bus.panels.retain(|(_, weak)| weak.upgrade().is_some());
    bus.fields.retain(|(_, weak)| weak.upgrade().is_some());
    let fields = bus.fields.clone();
    for (handle, weak) in bus.panels.clone() {
        let _closed = handle.update(cx, |_, window, cx| {
            let _closed = weak.update(cx, |chat, cx| chat.receive(notice, window, cx));
        });
    }
    if !matches!(notice, Notice::Message(Sotto::Preview { .. })) {
        for (handle, weak) in fields {
            let _closed = handle.update(cx, |_, window, cx| {
                let _closed = weak.update(cx, |field, cx| field.receive(notice, window, cx));
            });
        }
    }
}

struct Preview {
    hwnd: isize,
    token: isize,
}
impl Drop for Preview {
    fn drop(&mut self) {
        let window = HWND(self.hwnd as _);
        // SAFETY: Do not remove another pane's property.
        unsafe {
            if GetPropW(window, w!("Sotto.Preview.v1")).0 as isize == self.token
                && let Err(error) = RemovePropW(window, w!("Sotto.Preview.v1"))
            {
                tracing::warn!(%error,"removing dictation preview");
            }
        }
    }
}

struct Recording {
    id: u64,
    route: isize,
    start: Instant,
    target: Target,
    stable: String,
    tentative: String,
}

struct Registration {
    hwnd: isize,
    hotkey: isize,
}

pub(super) struct Voice {
    registration: Registration,
    token: isize,
    range: Range<usize>,
    recording: Option<Recording>,
    requesting: Option<(isize, Instant, Target)>,
    project: Option<String>,
    label: String,
    terms: Vec<String>,
    loaded: Option<Instant>,
    preview: Option<Preview>,
    pub writing: bool,
}

fn token() -> isize {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let mut value = [0; size_of::<isize>()];
    value.copy_from_slice(&bytes[..size_of::<isize>()]);
    isize::from_ne_bytes(value) | 1
}

impl Voice {
    pub(super) fn new(
        input: &Entity<TextareaState>,
        reader: &Entity<super::Reader>,
        info: &deck_protocol::SurfaceInfo,
        window: &mut Window,
        cx: &mut Context<'_, Conversation>,
    ) -> Self {
        install(cx);
        let weak = cx.weak_entity();
        let bus = cx.global_mut::<Bus>();
        bus.panels.retain(|(_, weak)| weak.upgrade().is_some());
        bus.panels.push((window.window_handle(), weak));
        let handle = input.read(cx).focus_handle(cx);
        // Selecting Markdown focuses a child of the reader. The composer
        // and that reader share a destination, even in a split window.
        for scope in [handle, reader.read(cx).focus.clone()] {
            cx.on_focus_in(&scope, window, |chat, window, cx| {
                chat.voice.new_gesture();
                chat.voice_focus(window, cx);
                chat.load_terms(window, cx);
            })
            .detach();
            cx.on_focus_out(&scope, window, |chat, _, window, cx| {
                chat.voice_focus(window, cx);
            })
            .detach();
        }
        cx.observe_window_activation(window, Conversation::voice_focus)
            .detach();
        cx.observe_in(input, window, |chat, input, window, cx| {
            let field = input.read(cx);
            let range = field.selected_range();
            if range != chat.voice.range {
                chat.voice.range = range;
                chat.voice.invalidate();
            }
            chat.voice_focus(window, cx);
        })
        .detach();
        let folder = info
            .directory
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default();
        let name = if info.title.is_empty() {
            if info.kind == deck_protocol::SurfaceKind::Claude {
                "Claude"
            } else {
                "Codex"
            }
        } else {
            &info.title
        };
        let label = format!("{folder} / {name}")
            .chars()
            .filter(|c| !c.is_control())
            .take(40)
            .collect();
        Self {
            registration: Registration::new(window),
            token: token(),
            range: 0..0,
            recording: None,
            requesting: None,
            project: info.project.clone(),
            label,
            terms: vec![],
            loaded: None,
            preview: None,
            writing: false,
        }
    }

    pub(super) fn disconnected(&mut self) {
        self.loaded = None;
        self.terms.clear();
        self.invalidate();
    }

    pub(super) fn new_gesture(&mut self) {
        self.registration.new_gesture();
    }

    pub(super) fn invalidate(&mut self) {
        self.new_gesture();
        self.requesting = None;
        if let Some(recording) = &mut self.recording {
            recording.target.invalid = true;
        }
        self.token = token();
    }
}

impl Registration {
    fn new(window: &Window) -> Self {
        let hwnd = match raw_window_handle::HasWindowHandle::window_handle(window)
            .ok()
            .map(|handle| handle.as_raw())
        {
            Some(RawWindowHandle::Win32(value)) => value.hwnd.get(),
            _ => 0,
        };
        Self {
            hwnd,
            hotkey: token(),
        }
    }

    fn register(&self) {
        if self.hwnd == 0 || self.advertised() {
            return;
        }
        // SAFETY: The window owns no memory through this nonzero scalar.
        if let Err(error) = unsafe {
            SetPropW(
                HWND(self.hwnd as _),
                w!("Sotto.Composer.v1"),
                Some(HANDLE(self.hotkey as _)),
            )
        } {
            tracing::warn!(%error,"registering composer");
        }
    }

    fn advertised(&self) -> bool {
        if self.hwnd == 0 {
            return false;
        }
        // SAFETY: Only compare opaque scalar generations.
        let owner = unsafe { GetPropW(HWND(self.hwnd as _), w!("Sotto.Composer.v1")) };
        owner.0 as isize == self.hotkey
    }

    fn clear(&self) {
        // SAFETY: Another pane may already own the same window property.
        unsafe {
            let window = HWND(self.hwnd as _);
            if self.advertised()
                && let Err(error) = RemovePropW(window, w!("Sotto.Composer.v1"))
            {
                tracing::warn!(%error,"unregistering composer");
            }
        }
    }

    // A click can replace the selection before Sotto's Begin arrives.
    // A recording already bound to its own quote survives focus changes.
    pub(super) fn new_gesture(&mut self) {
        // Focus callbacks own the property. A background draft refresh
        // must never advertise itself over the newly focused composer.
        let advertised = self.advertised();
        self.hotkey = token();
        if advertised {
            self.register();
        }
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Conversation {
    fn voice_focus(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let input = self.input.read(cx).focus_handle(cx);
        if window.is_window_active()
            && input.is_rendered(window)
            && (input.is_focused(window) || self.reader.read(cx).focus.contains_focused(window, cx))
        {
            self.voice.registration.register();
        } else {
            self.voice.registration.clear();
        }
    }

    fn load_terms(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        use deck_protocol::control::{Command, Reply};
        let Some(project) = self.voice.project.clone() else {
            return;
        };
        if self
            .voice
            .loaded
            .is_some_and(|loaded| loaded.elapsed() < Duration::from_mins(1))
        {
            return;
        }
        let started = Instant::now();
        self.voice.loaded = Some(started);
        let peer = self.peer.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let Reply::Text(text) =
                        peer.connect()?.call(Command::Vocabulary { project })?
                    else {
                        anyhow::bail!("Expected project terms")
                    };
                    Ok::<_, anyhow::Error>(vocabulary::dictionary(&text))
                })
                .await;
            let _closed = this.update(cx, |chat, _| {
                if chat.voice.loaded != Some(started) {
                    return;
                }
                match result {
                    Ok(terms) => chat.voice.terms = terms,
                    Err(error) => {
                        chat.voice.terms.clear();
                        tracing::warn!(%error,"reading project dictionary");
                    }
                }
            });
        })
        .detach();
    }

    fn send_voice(&mut self, message: Deck, cx: &mut Context<'_, Self>) -> bool {
        if cx
            .global::<Bus>()
            .sender
            .as_ref()
            .is_some_and(|s| s.try_send(message).is_ok())
        {
            return true;
        }
        self.error = "Sotto disconnected".into();
        cx.notify();
        false
    }

    pub(super) fn finish_voice(&mut self, cx: &mut Context<'_, Self>) -> bool {
        if let Some(recording) = &self.voice.recording {
            self.send_voice(Deck::Finish { id: recording.id }, cx);
            return true;
        }
        self.voice
            .requesting
            .as_ref()
            .is_some_and(|(_, time, _)| time.elapsed() < Duration::from_secs(1))
    }

    fn microphone(&mut self, reply: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.finish_voice(cx) {
            return;
        }
        let Some(target) = self.capture(reply, window, cx) else {
            self.error = "Check the draft before dictating".into();
            cx.notify();
            return;
        };
        self.request(target, reply, window, cx);
    }

    fn request(
        &mut self,
        target: Target,
        reply: bool,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        if target.token != self.voice.token || self.recording() {
            return;
        }
        self.load_terms(window, cx);
        // A simultaneous hotkey cannot consume a microphone's explicit quote.
        let route = token();
        if self.send_voice(
            Deck::Start {
                window: self.voice.registration.hwnd,
                token: route,
                reply,
            },
            cx,
        ) {
            self.voice.requesting = Some((route, Instant::now(), target));
            cx.notify();
        }
    }

    fn track_preview(id: u64, window: &Window, cx: &mut Context<'_, Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                if !matches!(
                    this.update_in(cx, |chat, window, cx| {
                        let Some(r) = chat.voice.recording.as_ref().filter(|r| r.id == id) else {
                            return false;
                        };
                        let visible = window.is_visible()
                            && chat.input.read(cx).focus_handle(cx).is_rendered(window);
                        let marker = visible.then_some((chat.voice.registration.hwnd, r.route));
                        if chat.voice.preview.as_ref().map(|p| (p.hwnd, p.token)) != marker {
                            chat.voice.preview = None;
                            if let Some((hwnd, token)) = marker {
                                // SAFETY: The property is only a nonzero generation number.
                                match unsafe {
                                    SetPropW(
                                        HWND(hwnd as _),
                                        w!("Sotto.Preview.v1"),
                                        Some(HANDLE(token as _)),
                                    )
                                } {
                                    Ok(()) => chat.voice.preview = Some(Preview { hwnd, token }),
                                    Err(error) => {
                                        tracing::warn!(%error,"registering dictation preview");
                                    }
                                }
                            }
                        }
                        true
                    }),
                    Ok(true)
                ) {
                    break;
                }
            }
        })
        .detach();
    }

    fn receive(&mut self, notice: &pipe::Notice, window: &mut Window, cx: &mut Context<'_, Self>) {
        let recording = self.voice.recording.as_ref().map(|r| r.id);
        match notice {
            pipe::Notice::Connected(_) => self.load_terms(window, cx),
            pipe::Notice::Lost => {
                self.voice.requesting = None;
                self.voice.recording = None;
            }
            pipe::Notice::Message(message) => match message {
                Sotto::Begin {
                    id,
                    token,
                    window: handle,
                    reply,
                } if self.voice.registration.hwnd == *handle => {
                    let target = if self.voice.registration.hotkey == *token
                        && self.voice.registration.advertised()
                    {
                        self.capture(*reply, window, cx)
                    } else if self
                        .voice
                        .requesting
                        .as_ref()
                        .is_some_and(|(route, _, _)| route == token)
                    {
                        self.voice.requesting.take().and_then(|(_, start, target)| {
                            (start.elapsed() < Duration::from_millis(300)
                                && target.quote.is_some() == *reply)
                                .then_some(target)
                        })
                    } else {
                        return;
                    };
                    let Some(target) = target else {
                        return;
                    };
                    let label = format!("{} / {}", self.peer.machine, self.voice.label);
                    let terms = self.terms(&target, window, cx);
                    if self.send_voice(
                        Deck::Context {
                            id: *id,
                            label,
                            terms,
                        },
                        cx,
                    ) {
                        self.voice.recording = Some(Recording {
                            id: *id,
                            route: *token,
                            start: Instant::now(),
                            target,
                            stable: String::new(),
                            tentative: String::new(),
                        });
                        Self::track_preview(*id, window, cx);
                    }
                }
                Sotto::Refused { token }
                    if self
                        .voice
                        .requesting
                        .as_ref()
                        .is_some_and(|(route, _, _)| route == token) =>
                {
                    self.voice.requesting = None;
                    self.error = "Sotto is busy, paused or unavailable".into();
                }
                Sotto::Preview {
                    id,
                    stable,
                    tentative,
                } if recording == Some(*id) => {
                    if let Some(r) = &mut self.voice.recording {
                        r.stable.clone_from(stable);
                        r.tentative.clone_from(tentative);
                    }
                    cx.notify();
                    return;
                }
                Sotto::Cancel { id } if recording == Some(*id) => {
                    self.voice.recording = None;
                }
                Sotto::Commit { id, text } if recording == Some(*id) => {
                    if let Some(r) = self.voice.recording.take()
                        && (r.start.elapsed() > Duration::from_mins(31)
                            || !self.dictate(r.target, *id, text, window, cx))
                    {
                        self.send_voice(
                            Deck::Result {
                                id: *id,
                                outcome: Outcome::Held,
                            },
                            cx,
                        );
                    }
                }
                _ => return,
            },
        }
        if !self.recording() {
            self.voice.preview = None;
        }
        let _closed = self.panel.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    pub(in crate::surface_panel) fn recording(&self) -> bool {
        self.voice.recording.is_some()
    }

    pub(super) fn voice_controls(
        &self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let mut preview = v_flex().gap_1();
        if let Some(r) = &self.voice.recording {
            let id = r.id;
            let words = v_flex()
                .child(if r.stable.is_empty() && r.tentative.is_empty() {
                    "Listening…".to_owned()
                } else {
                    r.stable.clone()
                })
                .child(div().text_color(style::muted()).child(r.tentative.clone()));
            preview = preview.child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(style::capped(
                        "sotto-preview",
                        px(94.),
                        words,
                        window,
                        cx,
                    )))
                    .child(
                        style::icon_button(cx, "cancel-dictation", IconName::X, "Cancel dictation")
                            .on_click(cx.listener(move |chat, _, _, cx| {
                                chat.send_voice(Deck::Cancel { id }, cx);
                            })),
                    ),
            );
        }
        preview
    }

    pub(super) fn mic_button(&self, cx: &mut Context<'_, Self>) -> Option<impl IntoElement> {
        (self.voice.registration.hwnd != 0 && cx.global::<Bus>().sender.is_some()).then(|| {
            let recording = self.recording();
            let weak = cx.weak_entity();
            let button = style::icon_button(
                cx,
                "dictate",
                if recording {
                    IconName::Square
                } else {
                    IconName::Mic
                },
                if recording {
                    "Finish dictation"
                } else {
                    "Dictate with Sotto (Right Ctrl)"
                },
            )
            .disabled(self.voice.writing || self.sending)
            .on_click(cx.listener(|chat, _, window, cx| chat.microphone(false, window, cx)));
            div()
                .id("microphone-actions")
                .child(button)
                .context_menu(move |menu, window, cx| {
                    let Some(chat) = weak.upgrade() else {
                        return menu;
                    };
                    if let Some(r) = &chat.read(cx).voice.recording {
                        let id = r.id;
                        return menu.item(PopupMenuItem::new("Cancel dictation").on_click(
                            move |_, _, cx| {
                                chat.update(cx, |chat, cx| {
                                    chat.send_voice(Deck::Cancel { id }, cx);
                                });
                            },
                        ));
                    }
                    let mut menu = menu;
                    if let Some((name, source)) =
                        crate::surface_panel::EditorQuote::selected(window, cx)
                        && let Some(mut target) = chat.read(cx).capture(false, window, cx)
                    {
                        target.quote = Some(source);
                        let destination = chat.clone();
                        menu = menu.item(
                            PopupMenuItem::new(format!("Reply with selection from {name}"))
                                .on_click(move |_, window, cx| {
                                    destination.update(cx, |chat, cx| {
                                        chat.request(target.clone(), true, window, cx);
                                    });
                                }),
                        );
                    }
                    let target = chat.read(cx).capture(true, window, cx);
                    menu.item(
                        PopupMenuItem::new("Reply with selection")
                            .disabled(target.is_none())
                            .on_click(move |_, window, cx| {
                                if let Some(target) = &target {
                                    chat.update(cx, |chat, cx| {
                                        chat.request(target.clone(), true, window, cx);
                                    });
                                }
                            }),
                    )
                })
        })
    }
}

//! The session owner controls the turn. The client holds only a bounded
//! reading window and unsent edits. Reconnects retry reads exclusively.
mod activity;
mod attachments;
mod drafts;
mod questions;
mod scrollback;
mod usage;
pub(super) use drafts::DraftTarget;
#[cfg(windows)]
pub(crate) mod sotto;
use crate::{file_ops::Peer, home::search::reader::Reader, style};
use deck_protocol::{
    SurfaceId, SurfaceInfo,
    archive::{self, Summary},
    control::{Command, Link, Reply},
    live::{Action, AgentAction, Decision, Question, Selection, State, Viewer, newer_version},
};
use futures::{FutureExt as _, future::Shared};
use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, Styled as _, Subscription, Task, Window,
    assets::IconName,
    component::{
        Disableable as _, h_flex,
        input::{Enter, InputEvent, MoveDown, MoveUp, Textarea, TextareaState},
        menu::{DropdownMenu as _, PopupMenuItem},
        v_flex,
    },
    div, px,
};
use std::time::Duration;

pub(super) struct Conversation {
    project: Option<String>,
    panel: gpui_kit::WeakEntity<super::SurfacePanel>,
    sync: drafts::Sync,
    #[cfg(windows)]
    voice: sotto::Voice,
    peer: Peer,
    surface: SurfaceId,
    claude: bool,
    usage: usage::Usage,
    session_jobs: Entity<crate::session_jobs::SessionJobs>,
    _session_jobs: Subscription,
    reader: Entity<Reader>,
    pictures: crate::pictures::Pictures,
    supports_thumbnails: bool,
    input: Entity<TextareaState>,
    reply: Entity<TextareaState>,
    answering: Option<(String, u64)>,
    /// The form for a pending questions request, rebuilt with `reply`.
    questions: Option<(Entity<questions::Form>, Subscription)>,
    _enter: Subscription,
    viewer: Viewer,
    scrollback: scrollback::Scrollback,
    link: Option<Link>,
    poll: Option<Task<()>>,
    sending: bool,
    error: String,
    connection_error: String,
    selection: Option<Selection>,
    saving_selection: Option<Shared<Task<Result<(), String>>>>,
}

fn composer(
    window: &mut Window,
    cx: &mut Context<'_, TextareaState>,
    placeholder: &'static str,
    submit: bool,
) -> TextareaState {
    TextareaState::new(window, cx)
        .auto_grow(1, 6)
        .submit_on_enter(submit)
        .placeholder(placeholder)
}

fn editor(input: &Entity<TextareaState>, disabled: bool) -> impl IntoElement + use<> {
    let up = input.clone();
    let down = input.clone();
    // Submit-on-enter propagates the key for a parent dialog. Consume it
    // here to keep the platform from also inserting it into the draft.
    div()
        .w_full()
        .capture_action(move |_: &MoveUp, _, cx| move_past_row(&up, false, cx))
        .capture_action(move |_: &MoveDown, _, cx| move_past_row(&down, true, cx))
        .on_action(|_: &Enter, _, cx| cx.stop_propagation())
        .child(Textarea::new(input).disabled(disabled))
}

// Plain vertical movement stops on the outer visual rows on Windows and
// Linux. Leave movement between rows, Shift-selection and IME to the field.
fn move_past_row(input: &Entity<TextareaState>, down: bool, cx: &mut gpui_kit::App) {
    let field = input.read(cx);
    if field.is_composing() || !field.selected_range().is_empty() {
        return;
    }
    let map = field.display_map();
    let cursor = field.cursor();
    // A soft wrap shares one byte offset between two rows. Only the
    // painted caret knows which side of the break the user clicked.
    let trailing = map.offset_to_display_row(cursor, true)
        != map.offset_to_display_row(cursor, false)
        && field.prepaint_caret_geometry().is_some_and(|caret| {
            field.index_for_mouse_position(caret.cursor_bounds().center()) == (cursor, true)
        });
    let row = map.offset_to_display_row(cursor, trailing);
    let edge = if down { field.text().len() } else { 0 };
    if row == map.offset_to_display_row(edge, false) && cursor != edge {
        input.update(cx, |field, cx| field.set_selected_range(edge..edge, cx));
        cx.stop_propagation();
    }
}

fn submit_key(event: &InputEvent) -> bool {
    matches!(event, InputEvent::PressEnter { shift: false, .. })
}

fn poll_delay(state: Option<&State>) -> u64 {
    // The last rendered question can lag a reply from another viewer.
    if state.is_some_and(|state| !state.pending.is_empty()) {
        250
    } else if state
        .and_then(|state| state.agent.as_ref())
        .is_some_and(|agent| agent.turn.is_some() || agent.submitting)
    {
        24
    } else {
        750
    }
}

/// Whether nothing but background work can be left. An agent that failed
/// still lists the commands it had, but waits for none of them.
fn idle(state: Option<&State>) -> bool {
    state.is_some_and(|state| {
        state.pending.is_empty()
            && state.agent.as_ref().is_some_and(|agent| {
                agent.turn.is_none() && !agent.submitting && agent.failure.is_none()
            })
    })
}

impl Conversation {
    pub(super) fn new(
        panel: gpui_kit::WeakEntity<super::SurfacePanel>,
        peer: Peer,
        info: &SurfaceInfo,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let claude = info.kind == deck_protocol::SurfaceKind::Claude;
        let input = cx.new(|cx| {
            composer(
                window,
                cx,
                if claude {
                    "Message Claude"
                } else {
                    "Message Codex"
                },
                true,
            )
        });
        let reply = cx.new(|cx| composer(window, cx, "Your answer", false));
        let enter = cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::Change) {
                this.edited(window, cx);
            }
            if submit_key(event) {
                this.submit(window, cx);
            }
        });
        let summary = Summary {
            key: String::new(),
            title: info.title.clone(),
            directory: info.directory.clone(),
            project: info.project.clone(),
            icon: info.icon,
            updated: 0,
            open: Some(info.id),
            imported: false,
            available: true,
            excerpt: String::new(),
            hit: 0,
        };
        let page = archive::Conversation {
            messages: vec![],
            earlier: false,
            later: false,
            parent: None,
            children: vec![],
            summary,
            working: None,
        };
        let reader =
            cx.new(|cx| Reader::new(peer.key.clone(), Some(peer.target()), page, false, cx));
        reader.update(cx, |reader, cx| {
            reader.loading(Some(scrollback::loading_label(None, claude, 0)), cx);
        });
        let session_jobs = crate::session_jobs::shared(cx);
        let sync = drafts::Sync::new(&peer.key, info.id, cx);
        input.update(cx, |input, cx| {
            input.set_value(sync.buffer.local.text.clone(), window, cx);
        });
        Self {
            panel,
            project: info.project.clone(),
            sync,
            #[cfg(windows)]
            voice: sotto::Voice::new(&input, &reader, info, window, cx),
            peer,
            surface: info.id,
            claude,
            usage: usage::Usage::default(),
            _session_jobs: cx.observe(&session_jobs, |_, _, cx| cx.notify()),
            session_jobs,
            reader,
            pictures: crate::pictures::Pictures::default(),
            supports_thumbnails: false,
            input,
            reply,
            answering: None,
            questions: None,
            _enter: enter,
            viewer: Viewer::default(),
            scrollback: scrollback::Scrollback::default(),
            link: None,
            poll: None,
            sending: false,
            error: String::new(),
            connection_error: "Starting agent…".into(),
            selection: None,
            saving_selection: None,
        }
    }

    pub(super) fn disconnected(&mut self, cx: &mut Context<'_, Self>) {
        #[cfg(windows)]
        self.voice.disconnected();
        self.link = None;
        self.finish_startup(cx);
        self.refresh(cx);
    }

    pub(super) fn reconnect(&mut self, peer: Peer, cx: &mut Context<'_, Self>) {
        self.pictures.reconnect();
        self.reader
            .update(cx, |reader, cx| reader.reconnect(peer.target(), cx));
        self.peer = peer;
        self.usage = usage::Usage::default();
        self.disconnected(cx);
    }

    fn refresh(&mut self, cx: &mut Context<'_, Self>) {
        self.poll = None;
        cx.notify();
    }

    fn select(&mut self, selection: Selection, cx: &mut Context<'_, Self>) {
        let Some(cursor) = self.viewer.cursor() else {
            return;
        };
        let command = Command::SelectAgentModel {
            surface: self.surface,
            launch: cursor.launch.clone(),
            selection: selection.clone(),
        };
        self.selection = Some(selection);
        self.error.clear();
        cx.notify();
        // A model click followed immediately by an effort click must reach
        // the host in order, even when the window closes during the writes.
        let previous = self.saving_selection.take();
        let peer = self.peer.clone();
        let save = cx
            .background_executor()
            .spawn(async move {
                if let Some(previous) = previous {
                    let _reported = previous.await;
                }
                match peer.connect().and_then(|mut link| link.call(command)) {
                    Ok(Reply::Done) => Ok(()),
                    Ok(_) => Err("Unexpected model selection reply".to_owned()),
                    Err(error) => Err(format!("Could not save model and effort. {error:#}")),
                }
            })
            .shared();
        self.saving_selection = Some(save.clone());
        cx.spawn(async move |this, cx| {
            let result = save.clone().await;
            if let Err(error) = &result {
                tracing::warn!(%error);
            }
            let _closed = this.update(cx, |chat, cx| {
                if chat
                    .saving_selection
                    .as_ref()
                    .is_some_and(|pending| pending.ptr_eq(&save))
                {
                    chat.saving_selection = None;
                    if let Err(error) = result {
                        chat.error = error;
                    }
                    chat.refresh(cx);
                }
            });
        })
        .detach();
    }

    fn poll(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.poll.is_some() {
            return;
        }
        let surface = self.surface;
        let after = self.viewer.cursor().cloned();
        let peer = self.peer.clone();
        let connection = self.link.take();
        self.poll = Some(cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut link = match connection {
                        Some(link) => link,
                        None => peer.connect()?,
                    };
                    let page = link.conversation(surface, after)?;
                    Ok::<_, anyhow::Error>((link, page))
                })
                .await;
            let delay = this.update_in(cx, |this, window, cx| match result {
                Ok((link, (page, selection))) => {
                    this.finish_startup(cx);
                    this.link = Some(link);
                    this.supports_thumbnails = page
                        .first()
                        .is_some_and(|p| p.version >= deck_protocol::live::PICTURE_VERSION);
                    let elapsed = page.first().and_then(|p| p.turn_seconds);
                    if let (Some(cursor), Some(first)) = (this.viewer.cursor(), page.first())
                        && cursor.launch != first.launch
                    {
                        this.saving_selection = None;
                    }
                    let state_changed = page.first().is_some_and(|p| p.state.is_some());
                    let changed = page
                        .first()
                        .is_some_and(|p| p.reset || !p.entries.is_empty())
                        || !this.connection_error.is_empty();
                    if !this.viewer.attach(page) {
                        #[cfg(windows)]
                        this.voice.disconnected();
                        this.viewer = Viewer::default();
                        this.connection_error = "Lost conversation position. Reconnecting…".into();
                        cx.notify();
                        return 500;
                    }
                    let selection_changed =
                        this.saving_selection.is_none() && this.selection != selection;
                    if selection_changed {
                        this.selection = selection;
                    }
                    // With no turn open, sub-agents can still be at work and
                    // the agent continues once they finish.
                    let progress = elapsed
                        .map(|seconds| (this.viewer.phase(), seconds))
                        .or_else(|| {
                            let (phase, started) = this.viewer.status()?.progress()?;
                            let seconds = started
                                .map_or(0, |started| activity::now().saturating_sub(started));
                            Some((phase, seconds))
                        })
                        .filter(|_| this.viewer.state().is_some_and(|s| s.pending.is_empty()));
                    let waiting = this.awaited(cx);
                    this.reader.update(cx, |reader, cx| {
                        reader.working(progress, cx);
                        reader.waiting(waiting, cx);
                    });
                    this.connection_error.clear();
                    this.sync_draft(window, cx);
                    if changed {
                        this.update_scrollback(cx);
                    }
                    if changed || state_changed || selection_changed {
                        cx.notify();
                    }
                    poll_delay(this.viewer.state())
                }
                Err(error) => {
                    #[cfg(windows)]
                    if this.connection_error.is_empty() {
                        this.voice.disconnected();
                    }
                    let message = format!("{error:#}");
                    if this.connection_error != message {
                        this.connection_error = message;
                        cx.notify();
                    }
                    if this.connection_error.ends_with("Starting agent…") {
                        this.starting(cx);
                        300
                    } else {
                        this.finish_startup(cx);
                        2000
                    }
                }
            });
            if let Ok(delay) = delay {
                cx.background_executor()
                    .timer(Duration::from_millis(delay))
                    .await;
                let _closed = this.update_in(cx, |this, window, cx| {
                    this.poll = None;
                    // The panel stays rendered when a question replaces the
                    // composer. Hidden tabs resume polling from render.
                    if this
                        .panel
                        .upgrade()
                        .is_some_and(|panel| panel.read(cx).focus_handle.is_rendered(window))
                    {
                        this.poll(window, cx);
                    }
                });
            }
        }));
    }

    fn stop(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(status) = self.viewer.state().and_then(|s| s.agent.as_ref()) else {
            return;
        };
        let Some(cursor) = self.viewer.cursor() else {
            return;
        };
        self.dispatch(
            Action::Control {
                launch: cursor.launch.clone(),
                revision: status.revision,
                command: AgentAction::Stop,
            },
            None,
            window,
            cx,
        );
    }

    fn answer(
        &mut self,
        ticket: u64,
        decision: Decision,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(cursor) = self.viewer.cursor() else {
            return;
        };
        let field = matches!(decision, Decision::CodexReply(_) | Decision::ClaudeReply(_))
            .then(|| self.reply.clone());
        self.dispatch(
            Action::Answer {
                launch: cursor.launch.clone(),
                ticket,
                decision,
            },
            field,
            window,
            cx,
        );
    }

    fn dispatch(
        &mut self,
        action: Action,
        field: Option<Entity<TextareaState>>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.sending || !self.connection_error.is_empty() {
            return;
        }
        let sent = field.map(|field| {
            let value = field.read(cx).value();
            (field, value)
        });
        self.sending = true;
        self.error.clear();
        cx.notify();
        let peer = self.peer.clone();
        let surface = self.surface;
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { peer.connect()?.live(surface, action) })
                .await;
            let _closed = this.update_in(cx, |this, window, cx| {
                this.sending = false;
                match result {
                    Ok(_) => {
                        if let Some((field, value)) = sent
                            && value == field.read(cx).value()
                        {
                            field.update(cx, |input, cx| input.set_value("", window, cx));
                        }
                    }
                    Err(error) => {
                        this.error = format!("Check the conversation before retrying. {error:#}");
                    }
                }
                this.refresh(cx);
            });
        })
        .detach();
    }
}

impl Render for Conversation {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.poll(window, cx);
        self.usage.refresh(&self.peer, self.claude, cx);
        // A hidden tab does not draw, so it stops asking.
        self.session_jobs
            .update(cx, crate::session_jobs::SessionJobs::want);
        // Older hosts cannot decode the thumbnail request.
        if self.supports_thumbnails
            && let Some(cursor) = self.viewer.cursor()
        {
            self.pictures.sync(
                &cursor.launch.archive_key(),
                &self.peer.target(),
                self.sync.buffer.local.images.iter().map(|p| p.hash),
                |chat| &mut chat.pictures,
                cx,
            );
        }
        let state = self.viewer.state();
        let status = state.and_then(|s| s.agent.as_ref());
        let active = status.is_some_and(|s| s.turn.is_some());
        let pending = state.and_then(|s| s.pending.first());
        let answering = pending
            .zip(self.viewer.cursor())
            .map(|(p, cursor)| (cursor.launch.generation.clone(), p.ticket));
        let form_wanted = pending.is_some_and(|p| matches!(p.question, Question::Questions(_)));
        // The same ticket can change form when a reconnect negotiates
        // another schema, which shows it as one text prompt or as the form.
        if self.answering != answering || self.questions.is_some() != form_wanted {
            self.answering = answering;
            self.reply = cx.new(|cx| composer(window, cx, "Your answer", false));
            // Take the focus only from this conversation, never from
            // another pane the Captain is typing in.
            let focus = self
                .panel
                .upgrade()
                .is_some_and(|panel| panel.read(cx).focus_handle.contains_focused(window, cx));
            self.questions = match pending.map(|p| (p.ticket, &p.question)) {
                Some((ticket, Question::Questions(asks))) => {
                    let asks = asks.clone();
                    let form = cx.new(|cx| questions::Form::new(asks, focus, window, cx));
                    let submit =
                        cx.subscribe_in(&form, window, move |this, _, reply, window, cx| {
                            let decision = match reply {
                                questions::Reply::Answers(answers) => {
                                    Decision::Answers(answers.clone())
                                }
                                questions::Reply::Cancel if this.claude => Decision::ClaudeDeny,
                                questions::Reply::Cancel => Decision::CodexDecline,
                            };
                            this.answer(ticket, decision, window, cx);
                        });
                    Some((form, submit))
                }
                _ => None,
            };
        }
        let busy = self.sending
            || !self.connection_error.is_empty()
            || status.is_none_or(|s| s.submitting || s.failure.is_some());
        if let Some((form, _)) = &self.questions
            && form.read(cx).busy != busy
        {
            form.update(cx, |form, cx| {
                form.busy = busy;
                cx.notify();
            });
        }
        let mut page = style::page().py_2().gap_2();
        #[cfg(windows)]
        {
            page = page.capture_any_mouse_down(cx.listener(
                |chat, event: &gpui_kit::MouseDownEvent, _, _| {
                    if event.button == gpui_kit::MouseButton::Left {
                        chat.voice.new_gesture();
                    }
                },
            ));
        }
        page = page.child(self.reader.clone());
        let mut controls = v_flex().px_3().gap_2().flex_none();
        if let Some((form, _)) = &self.questions {
            controls = controls.child(form.clone());
        } else if let Some(request) = pending {
            let ticket = request.ticket;
            let mut buttons = h_flex().gap_2();
            let description = match &request.question {
                Question::CodexCommand { .. } | Question::ClaudeTool { .. } => {
                    let (description, allow, deny) = match &request.question {
                        Question::ClaudeTool { name, description } => (
                            format!("{name}\n{description}"),
                            Decision::ClaudeAllowOnce,
                            Decision::ClaudeDeny,
                        ),
                        Question::CodexCommand { command } => (
                            command.clone(),
                            Decision::CodexAccept,
                            Decision::CodexDecline,
                        ),
                        _ => unreachable!("tool approval"),
                    };
                    for (label, decision) in [("Allow", allow), ("Decline", deny)] {
                        buttons = buttons.child(
                            style::outlined(cx, label)
                                .label(label)
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.answer(ticket, decision.clone(), window, cx);
                                })),
                        );
                    }
                    description
                }
                Question::CodexInput { prompt } | Question::ClaudeInput { prompt } => {
                    buttons = buttons
                        .child(div().flex_1().child(Textarea::new(&self.reply)))
                        .child(
                            style::primary("answer", cx)
                                .label("Answer")
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let answer = this.reply.read(cx).value().to_string();
                                    let decision = if this.claude {
                                        Decision::ClaudeReply(answer)
                                    } else {
                                        Decision::CodexReply(answer)
                                    };
                                    this.answer(ticket, decision, window, cx);
                                })),
                        );
                    prompt.clone()
                }
                // `form_wanted` above builds the form for every one.
                Question::Questions(_) => unreachable!("the questions form shows this request"),
            };
            controls = controls.child(
                v_flex()
                    .gap_2()
                    .child(style::capped(
                        "question",
                        // Claude's reason must not hide the command under it.
                        px(240.),
                        crate::reading::copyable(div().id("question-text").child(
                            gpui_kit::base::SelectableText::new("question-lines", description),
                        )),
                        window,
                        cx,
                    ))
                    .child(buttons),
            );
        }
        for message in std::iter::once(&self.connection_error)
            .filter(|message| !message.ends_with("Starting agent…"))
            .chain(std::iter::once(&self.error))
            .chain(status.and_then(|s| s.failure.as_ref()))
            .chain(status.and_then(|s| s.model_error.as_ref()))
        {
            if !message.is_empty() {
                controls = controls.child(
                    div()
                        .text_color(if message.starts_with("Starting") {
                            style::muted()
                        } else {
                            style::error()
                        })
                        .child(message.clone()),
                );
            }
        }
        #[cfg(windows)]
        {
            controls = controls.children(self.voice_preview());
        }
        if pending.is_none() {
            if self.sync.buffer.conflict.is_some()
                || self.sync.decoding
                || !self.sync.buffer.local.images.is_empty()
                || self.sync.problem.is_some()
            {
                controls = controls.child(self.attachments(window, cx));
            }
            controls = controls.child(
                div()
                    .capture_action(cx.listener(Self::paste))
                    .child(editor(&self.input, self.sending)),
            );
        }
        let mut row = h_flex().gap_1().flex_wrap().justify_end();
        if pending.is_none() {
            #[cfg(windows)]
            {
                row = row.children(self.mic_button(cx));
            }
            row = row.child(
                style::icon_button(
                    cx,
                    "attach",
                    IconName::FilePlus,
                    "Attach images or reference files",
                )
                .disabled(self.sending || self.sync.decoding)
                .on_click(cx.listener(|this, _, window, cx| this.pick(window, cx))),
            );
        }
        row = row.children(self.activity_buttons(cx));
        row = row.children(self.usage.buttons(self.claude, cx));
        if let Some(status) = status {
            let selected = self.selection.as_ref().unwrap_or(&status.selected);
            let current = selected.offered(&status.models);
            let label = current.map_or_else(|| selected.model.clone(), |model| model.label.clone());
            let name = current.map_or(&selected.model, |model| &model.name);
            let (selector, tooltip) = match newer_version(name, &status.models) {
                Some(newer) => (
                    style::warning_selector(cx, "model"),
                    format!("{label} is an older version. {} is available.", newer.label),
                ),
                None => (
                    style::icon_selector(cx, "model"),
                    "Model for the next Send".into(),
                ),
            };
            let weak = cx.weak_entity();
            row = row.child(
                selector
                    .label(label)
                    .tooltip(tooltip)
                    .disabled(busy || status.models.is_empty())
                    .dropdown_menu(move |mut menu, _, cx| {
                        let Some(chat) = weak.upgrade() else {
                            return menu;
                        };
                        let chat = chat.read(cx);
                        let Some(state) = chat.viewer.state().and_then(|s| s.agent.as_ref()) else {
                            return menu;
                        };
                        let selected = chat.selection.as_ref().unwrap_or(&state.selected);
                        let current = selected.offered(&state.models);
                        let (older, latest): (Vec<_>, Vec<_>) = state
                            .models
                            .iter()
                            .partition(|model| newer_version(&model.name, &state.models).is_some());
                        let first_older = older.first().copied();
                        for model in latest.into_iter().chain(older) {
                            if first_older == Some(model) {
                                menu = menu.separator();
                            }
                            let weak = weak.clone();
                            let choice = Selection {
                                model: model.name.clone(),
                                effort: selected
                                    .effort
                                    .clone()
                                    .filter(|e| model.efforts.contains(e))
                                    .or_else(|| model.default_effort.clone()),
                            };
                            menu = menu.item(
                                PopupMenuItem::new(model.label.clone())
                                    .checked(current == Some(model))
                                    .on_click(move |_, _, cx| {
                                        let _closed = weak.update(cx, |chat, cx| {
                                            chat.select(choice.clone(), cx);
                                        });
                                    }),
                            );
                        }
                        menu.scrollable(true).max_h(px(320.))
                    }),
            );
            if let Some(model) = current.filter(|m| !m.efforts.is_empty()) {
                let weak = cx.weak_entity();
                let name = model.name.clone();
                let efforts = model.efforts.clone();
                let effort = selected
                    .effort
                    .clone()
                    .or_else(|| model.default_effort.clone())
                    .unwrap_or_default();
                row = row.child(
                    style::icon_selector(cx, "effort")
                        .label(effort_label(&effort))
                        .tooltip("Thinking effort for the next Send")
                        .disabled(busy)
                        .dropdown_menu(move |mut menu, _, _| {
                            for item in &efforts {
                                let weak = weak.clone();
                                let choice = Selection {
                                    model: name.clone(),
                                    effort: Some(item.clone()),
                                };
                                menu = menu.item(
                                    PopupMenuItem::new(effort_label(item))
                                        .checked(*item == effort)
                                        .on_click(move |_, _, cx| {
                                            let _closed = weak.update(cx, |chat, cx| {
                                                chat.select(choice.clone(), cx);
                                            });
                                        }),
                                );
                            }
                            menu
                        }),
                );
            }
        }
        row = row.child(div().flex_1());
        if active {
            row = row.child(
                style::icon_button(cx, "stop", IconName::Square, "Stop")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.stop(window, cx);
                    })),
            );
        }
        if pending.is_none() {
            row = row.child(
                style::primary("send", cx)
                    .label(if !active {
                        "Send"
                    } else if self.claude {
                        "Queue"
                    } else {
                        "Steer"
                    })
                    .disabled(
                        busy || self.sync.problem.is_some()
                            || self.sync.buffer.conflict.is_some()
                            || self.sync.decoding,
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            );
        }
        page.child(controls.child(row))
    }
}

fn effort_label(effort: &str) -> String {
    if effort.is_empty() {
        return "Default effort".into();
    }
    if effort == "xhigh" {
        return "Extra high".into();
    }
    let mut label = effort.to_owned();
    if let Some(first) = label.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    label
}

#[cfg(feature = "test-support")]
pub(crate) async fn test_composer(cx: &mut gpui_kit::AsyncApp) {
    struct Editor {
        input: Entity<TextareaState>,
        #[cfg(windows)]
        transcript: gpui_kit::FocusHandle,
        #[cfg(windows)]
        selection: gpui_kit::FocusHandle,
        #[cfg(windows)]
        other: gpui_kit::FocusHandle,
        sends: usize,
        _enter: Subscription,
    }
    impl Render for Editor {
        fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
            let page = style::page();
            #[cfg(windows)]
            let page = page
                .child(
                    gpui_kit::div()
                        .track_focus(&self.transcript)
                        .child(gpui_kit::div().track_focus(&self.selection)),
                )
                .child(gpui_kit::div().track_focus(&self.other));
            page.child(editor(&self.input, false))
        }
    }
    let opened = cx.update(|cx| {
        crate::connection::test_ui::test_only_open(
            gpui_kit::WindowOptions::default(),
            cx,
            |window, cx| {
                cx.new(|cx: &mut Context<'_, Editor>| {
                    let input = cx.new(|cx| composer(window, cx, "Message", true));
                    let enter = cx.subscribe(&input, |this, _, event, _| {
                        if submit_key(event) {
                            this.sends += 1;
                        }
                    });
                    Editor {
                        input,
                        #[cfg(windows)]
                        transcript: cx.focus_handle(),
                        #[cfg(windows)]
                        selection: cx.focus_handle(),
                        #[cfg(windows)]
                        other: cx.focus_handle(),
                        sends: 0,
                        _enter: enter,
                    }
                })
            },
        )
    });
    let (window, editor) = opened.await.expect("opening composer");
    window
        .update(cx, |_, window, cx| {
            let input = editor.read(cx).input.clone();
            input.update(cx, |field, cx| field.focus(window, cx));
            window.draw(cx).clear(cx);
            for key in ["a", "shift-enter", "b", "enter"] {
                window
                    .dispatch_keystroke(gpui_kit::Keystroke::parse(key).expect("composer key"), cx);
                window.draw(cx).clear(cx);
            }
            assert_eq!(input.read(cx).value().as_ref(), "a\nb");
            let mut frames = Vec::new();
            for (key, expected) in [
                ("left", 2),
                ("down", 3),
                ("left", 2),
                ("right", 3),
                ("up", 1),
                ("up", 0),
            ] {
                let start = std::time::Instant::now();
                window.dispatch_keystroke(gpui_kit::Keystroke::parse(key).expect("arrow"), cx);
                window.draw(cx).clear(cx);
                frames.push(start.elapsed().as_micros());
                assert_eq!(input.read(cx).cursor(), expected, "{key}");
            }
            if deck_protocol::profiling() {
                tracing::info!(?frames, "composer arrows");
            }
            let [select, undo, redo] = if cfg!(target_os = "macos") {
                ["cmd-a", "cmd-z", "cmd-shift-z"]
            } else {
                ["ctrl-a", "ctrl-z", "ctrl-y"]
            };
            for (key, expected) in [(select, "a\nb"), (undo, "a\nb"), (redo, "file.rs")] {
                if key == undo {
                    input.update(cx, |field, cx| field.replace("file.rs", window, cx));
                    assert_eq!(input.read(cx).value().as_ref(), "file.rs");
                }
                window.dispatch_keystroke(
                    gpui_kit::Keystroke::parse(key).expect("editor shortcut"),
                    cx,
                );
                window.draw(cx).clear(cx);
                assert_eq!(input.read(cx).value().as_ref(), expected, "{key}");
            }
            if cfg!(target_os = "linux") && std::env::var("DISPLAY").as_deref() == Ok(":7712") {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
                    "pasted\nmultiline".into(),
                ));
                for key in [select, "ctrl-v"] {
                    window.dispatch_keystroke(
                        gpui_kit::Keystroke::parse(key).expect("paste shortcut"),
                        cx,
                    );
                    window.draw(cx).clear(cx);
                }
                assert_eq!(input.read(cx).value().as_ref(), "pasted\nmultiline");
            }
            let long = "Wide draft with several soft wraps. ".repeat(16);
            input.update(cx, |field, cx| {
                field.set_value(long.clone(), window, cx);
                field.set_selected_range(2..2, cx);
            });
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let rows = input.read(cx).display_map().display_row_count();
            assert!(rows > 1);
            for row in 1..rows {
                window.dispatch_keystroke(gpui_kit::Keystroke::parse("down").expect("Down"), cx);
                window.draw(cx).clear(cx);
                let field = input.read(cx);
                assert_eq!(
                    field
                        .display_map()
                        .offset_to_display_row(field.cursor(), false),
                    row
                );
            }
            window.dispatch_keystroke(gpui_kit::Keystroke::parse("down").expect("Down"), cx);
            assert_eq!(input.read(cx).cursor(), long.len());
        })
        .expect("editing a multiline prompt");
    #[cfg(windows)]
    for (text, send) in [
        ("dictated", true),
        ("> quote\n\nreply", true),
        ("background", false),
    ] {
        window.update(cx, |_, window, cx| {
            use gpui_kit::Focusable as _;
            let editor = editor.read(cx);
            let input = editor.input.clone();
            let transcript = editor.transcript.clone();
            let other = editor.other.clone();
            let selection = editor.selection.clone();
            let target = if !send {
                &other
            } else if text.starts_with('>') {
                &selection
            } else {
                &transcript
            };
            window.focus(target, cx);
            window.draw(cx).clear(cx);
            let start = std::time::Instant::now();
            input.update(cx, |field, cx| {
                sotto::insert_dictation(field, &transcript, text.to_owned(), window, cx);
            });
            window.draw(cx).clear(cx);
            if deck_protocol::profiling() {
                tracing::info!(elapsed = ?start.elapsed(), send, "dictation receipt to drawn draft");
            }
            assert!(input.read(cx).value().ends_with(text));
            assert_eq!(input.read(cx).focus_handle(cx).is_focused(window), send, "after dictating {text}");
            assert_eq!(other.is_focused(window), !send);
            window.dispatch_keystroke(gpui_kit::Keystroke::parse("enter").expect("Enter"), cx);
            window.draw(cx).clear(cx);
        }).expect("Enter after dictation");
    }
    window
        .update(cx, |_, window, cx| {
            assert_eq!(editor.read(cx).sends, if cfg!(windows) { 3 } else { 1 });
            window.remove_window();
        })
        .expect("checking submit");
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::live::{AgentState, Draft, Entry, Event, ItemKind, Pending, messages};

    #[test]
    fn resolving_a_question_resumes_stream_polling_before_the_next_render() {
        let mut state = State {
            draft: Draft::default(),
            pending: vec![Pending {
                ticket: 1,
                question: Question::CodexCommand {
                    command: "echo".into(),
                },
            }],
            interactive: true,
            agent: Some(AgentState {
                turn: Some("turn".into()),
                ..AgentState::default()
            }),
        };
        let waiting = poll_delay(Some(&state));
        state.pending.clear();
        assert!(poll_delay(Some(&state)) < waiting);
        state.agent = Some(AgentState::default());
        assert!(poll_delay(Some(&state)) > waiting);
    }

    #[test]
    fn an_agent_that_asks_works_or_failed_does_not_wait_for_background_work() {
        let state = |agent| State {
            draft: Draft::default(),
            pending: Vec::new(),
            interactive: true,
            agent: Some(agent),
        };
        assert!(!idle(None));
        assert!(idle(Some(&state(AgentState::default()))));
        let mut asking = state(AgentState::default());
        asking.pending.push(Pending {
            ticket: 1,
            question: Question::ClaudeInput {
                prompt: "Continue?".into(),
            },
        });
        assert!(!idle(Some(&asking)));
        for agent in [
            AgentState {
                turn: Some("turn".into()),
                ..AgentState::default()
            },
            AgentState {
                submitting: true,
                ..AgentState::default()
            },
            AgentState {
                failure: Some("pipe closed".into()),
                ..AgentState::default()
            },
        ] {
            assert!(!idle(Some(&state(agent))));
        }
    }

    #[test]
    fn identical_review_and_assistant_results_display_once() {
        let entries = [ItemKind::Review, ItemKind::Assistant, ItemKind::User]
            .into_iter()
            .zip(1..)
            .map(|(kind, sequence)| Entry {
                sequence,
                event: Event::Item {
                    id: sequence.to_string(),
                    kind,
                    text: "No issues".into(),
                },
            })
            .collect::<Vec<_>>();
        let result = messages(&entries);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].role, "Review");
        assert_eq!(result[1].role, "You");
    }

    #[test]
    fn authoritative_items_replace_fragments_without_reordering_tools() {
        let events = [
            Event::Item {
                id: "input".into(),
                kind: ItemKind::User,
                text: "Ask".into(),
            },
            Event::Item {
                id: "input".into(),
                kind: ItemKind::User,
                text: "Ask".into(),
            },
            Event::Text {
                item: "reply".into(),
                delta: "pre".into(),
            },
            Event::Item {
                id: "tool".into(),
                kind: ItemKind::Tool,
                text: "test".into(),
            },
            Event::Text {
                item: "reply".into(),
                delta: "fix".into(),
            },
            Event::Item {
                id: "reply".into(),
                kind: ItemKind::Assistant,
                text: "prefix!".into(),
            },
        ];
        let entries = events
            .into_iter()
            .zip(1..)
            .map(|(event, sequence)| Entry { event, sequence })
            .collect::<Vec<_>>();
        assert_eq!(messages(&entries[..5])[1].text, "prefix");
        let result = messages(&entries);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].role, "You");
        assert_eq!(result[1].text, "prefix!");
        assert_eq!(result[2].role, "Tool");
    }
}

//! The session owner controls the turn. The client holds only a bounded
//! reading window and unsent edits. Reconnects retry reads exclusively.
use crate::{file_ops::Peer, home::search::reader::Reader, style};
use deck_protocol::{
    SurfaceId, SurfaceInfo,
    archive::{self, Summary},
    control::Link,
    live::{Action, CodexAction, Decision, Question, Viewer, messages},
};
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
    Subscription, Task, Window,
    component::{
        Disableable as _, h_flex,
        input::{Input, InputEvent, InputState},
        v_flex,
    },
    div, px,
};
use std::time::Duration;

pub(super) struct Conversation {
    peer: Peer,
    surface: SurfaceId,
    reader: Entity<Reader>,
    input: Entity<InputState>,
    reply: Entity<InputState>,
    answering: Option<(String, u64)>,
    _enter: Subscription,
    viewer: Viewer,
    link: Option<Link>,
    poll: Option<Task<()>>,
    sending: bool,
    error: String,
    connection_error: String,
    plan: bool,
    empty: bool,
}

impl Conversation {
    pub(super) fn new(
        peer: Peer,
        info: &SurfaceInfo,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Message Codex"));
        let reply = cx.new(|cx| InputState::new(window, cx).placeholder("Your answer"));
        let enter = cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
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
        };
        let reader =
            cx.new(|cx| Reader::new(peer.key.clone(), Some(peer.target()), page, false, cx));
        Self {
            peer,
            surface: info.id,
            reader,
            input,
            reply,
            answering: None,
            _enter: enter,
            viewer: Viewer::default(),
            link: None,
            poll: None,
            sending: false,
            error: String::new(),
            connection_error: "Starting Codex…".into(),
            plan: false,
            empty: true,
        }
    }

    pub(super) fn reconnect(&mut self, peer: Peer, cx: &mut Context<'_, Self>) {
        self.peer = peer;
        self.link = None;
        self.refresh(cx);
    }

    fn refresh(&mut self, cx: &mut Context<'_, Self>) {
        self.poll = None;
        cx.notify();
    }

    fn poll(&mut self, cx: &mut Context<'_, Self>) {
        if self.poll.is_some() {
            return;
        }
        let surface = self.surface;
        let after = self.viewer.cursor().cloned();
        let peer = self.peer.clone();
        let connection = self.link.take();
        self.poll = Some(cx.spawn(async move |this, cx| {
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
            let delay = this.update(cx, |this, cx| match result {
                Ok((link, page)) => {
                    this.link = Some(link);
                    let changed = page
                        .first()
                        .is_some_and(|p| p.reset || !p.entries.is_empty())
                        || !this.connection_error.is_empty();
                    if !this.viewer.attach(page) {
                        this.viewer = Viewer::default();
                        this.connection_error = "Lost conversation position. Reconnecting…".into();
                        cx.notify();
                        return 500;
                    }
                    if changed {
                        this.connection_error.clear();
                        let rows = messages(this.viewer.entries());
                        this.empty = rows.is_empty();
                        this.reader.update(cx, |reader, cx| reader.stream(rows, cx));
                        cx.notify();
                    }
                    if this
                        .viewer
                        .state()
                        .and_then(|state| state.codex.as_ref())
                        .is_some_and(|s| s.turn.is_some() || s.submitting)
                    {
                        24
                    } else {
                        750
                    }
                }
                Err(error) => {
                    this.connection_error = format!("{error:#}");
                    cx.notify();
                    if this.connection_error.contains("Starting Codex") {
                        120
                    } else {
                        2000
                    }
                }
            });
            if let Ok(delay) = delay {
                cx.background_executor()
                    .timer(Duration::from_millis(delay))
                    .await;
                let _closed = this.update(cx, Self::refresh);
            }
        }));
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let text = self.input.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let Some(state) = self.viewer.state() else {
            return;
        };
        if !state.pending.is_empty() {
            return;
        }
        let active = state.codex.as_ref().is_some_and(|s| s.turn.is_some());
        let command = if active {
            CodexAction::Steer(text)
        } else {
            CodexAction::Send {
                text,
                plan: self.plan,
            }
        };
        self.control(command, window, cx);
    }

    fn control(&mut self, command: CodexAction, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(state) = self.viewer.state().and_then(|s| s.codex.as_ref()) else {
            return;
        };
        let Some(cursor) = self.viewer.cursor() else {
            return;
        };
        if state.submitting || state.failure.is_some() {
            return;
        }
        let field = matches!(command, CodexAction::Send { .. } | CodexAction::Steer(_))
            .then(|| self.input.clone());
        self.dispatch(
            Action::Codex {
                launch: cursor.launch.clone(),
                revision: state.revision,
                command,
            },
            field,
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
        let field = matches!(decision, Decision::CodexReply(_)).then(|| self.reply.clone());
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
        field: Option<Entity<InputState>>,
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
        self.poll(cx);
        let state = self.viewer.state();
        let status = state.and_then(|s| s.codex.as_ref());
        let active = status.is_some_and(|s| s.turn.is_some());
        let pending = state.and_then(|s| s.pending.first());
        let answering = pending
            .zip(self.viewer.cursor())
            .map(|(p, cursor)| (cursor.launch.generation.clone(), p.ticket));
        if self.answering != answering {
            self.answering = answering;
            self.reply = cx.new(|cx| InputState::new(window, cx).placeholder("Your answer"));
        }
        let busy = self.sending
            || !self.connection_error.is_empty()
            || status.is_none_or(|s| s.submitting || s.failure.is_some());
        let mut page = style::page().px_3().py_2().gap_2();
        if self
            .viewer
            .entries()
            .first()
            .is_some_and(|entry| entry.sequence > 1)
        {
            page = page.child(
                div()
                    .text_color(style::muted())
                    .child("Earlier messages are in History"),
            );
        }
        if self.empty {
            page = page.child(div().flex_1());
        } else {
            page = page.child(self.reader.clone());
        }
        if let Some(request) = pending {
            let ticket = request.ticket;
            let mut buttons = h_flex().gap_2();
            let description = match &request.question {
                Question::CodexCommand { command } => {
                    for (label, decision) in [
                        ("Allow", Decision::CodexAccept),
                        ("Decline", Decision::CodexDecline),
                    ] {
                        buttons = buttons.child(
                            style::outlined(label).label(label).disabled(busy).on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.answer(ticket, decision.clone(), window, cx);
                                }),
                            ),
                        );
                    }
                    command.clone()
                }
                Question::CodexInput { prompt } => {
                    buttons = buttons
                        .child(div().flex_1().child(Input::new(&self.reply)))
                        .child(
                            style::primary("answer", cx)
                                .label("Answer")
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let answer = this.reply.read(cx).value().to_string();
                                    this.answer(ticket, Decision::CodexReply(answer), window, cx);
                                })),
                        );
                    prompt.clone()
                }
                Question::ClaudeTool { .. } => "Unexpected Claude request".into(),
            };
            page = page.child(
                v_flex()
                    .gap_2()
                    .child(style::capped(
                        "question",
                        px(160.),
                        div().child(description),
                        window,
                        cx,
                    ))
                    .child(buttons),
            );
        }
        for message in [&self.connection_error, &self.error]
            .into_iter()
            .chain(status.and_then(|s| s.failure.as_ref()))
        {
            if !message.is_empty() {
                page = page.child(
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
        if pending.is_none() {
            page = page.child(Input::new(&self.input));
        }
        let mut row = h_flex().gap_1();
        if active {
            row = row.child(
                div()
                    .text_color(style::muted())
                    .child(if pending.is_some() {
                        "Waiting for you"
                    } else {
                        "Working…"
                    }),
            );
        } else {
            row = row.child(
                style::toggle("plan", self.plan, cx)
                    .label("Plan")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.plan = !this.plan;
                        cx.notify();
                    })),
            );
            for (label, action) in [
                ("Review", CodexAction::Review),
                ("Skills", CodexAction::Skills),
            ] {
                row = row.child(style::quiet(label).label(label).disabled(busy).on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.control(action.clone(), window, cx);
                    }),
                ));
            }
        }
        row = row.child(div().flex_1());
        if let Some(tokens) = status.and_then(|s| s.tokens) {
            row = row.child(
                div()
                    .text_color(style::muted())
                    .child(format!("{tokens} tokens")),
            );
        }
        if active {
            row = row.child(
                style::outlined("stop")
                    .label("Stop")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.control(CodexAction::Stop, window, cx);
                    })),
            );
        }
        if pending.is_none() {
            row = row.child(
                style::primary("send", cx)
                    .label(if active { "Steer" } else { "Send" })
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            );
        }
        page.child(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::live::{Entry, Event, ItemKind};

    #[test]
    fn identical_review_and_assistant_results_display_once() {
        let entries = [ItemKind::Review, ItemKind::Assistant, ItemKind::User]
            .into_iter()
            .zip(1..)
            .map(|(kind, sequence)| Entry {
                sequence,
                event: Event::CodexItem {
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
            Event::CodexItem {
                id: "input".into(),
                kind: ItemKind::User,
                text: "Ask".into(),
            },
            Event::CodexItem {
                id: "input".into(),
                kind: ItemKind::User,
                text: "Ask".into(),
            },
            Event::Text {
                item: "reply".into(),
                delta: "pre".into(),
            },
            Event::CodexItem {
                id: "tool".into(),
                kind: ItemKind::Tool,
                text: "test".into(),
            },
            Event::Text {
                item: "reply".into(),
                delta: "fix".into(),
            },
            Event::CodexItem {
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

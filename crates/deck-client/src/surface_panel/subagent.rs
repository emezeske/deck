//! A read-only view of one sub-agent. The host reads its transcript; this
//! view asks again every few seconds while it is visible, so a running
//! sub-agent's latest turns appear without a live connection of their own.
use crate::{file_ops::Peer, home::search::reader::Reader, style};
use deck_protocol::{
    SurfaceInfo, SurfaceKind,
    archive::{Conversation, Request, Summary},
    control::{Command, Reply},
    live::Phase,
};
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _, Task,
    Window, component::v_flex, div,
};
use std::time::Duration;

/// Fast while the sub-agent works, slower once it settles, so a
/// finished sub-agent left open costs little.
const ACTIVE: Duration = Duration::from_secs(2);
const SETTLED: Duration = Duration::from_secs(10);

pub(super) struct SubagentView {
    peer: Peer,
    parent: String,
    agent: String,
    reader: Entity<Reader>,
    poll: Option<Task<()>>,
    delay: Duration,
    error: Option<String>,
}

impl SubagentView {
    pub(super) fn new(peer: Peer, info: &SurfaceInfo, cx: &mut Context<'_, Self>) -> Self {
        let (parent, agent) = match &info.kind {
            SurfaceKind::Subagent { parent, agent, .. } => (parent.clone(), agent.clone()),
            _ => (String::new(), String::new()),
        };
        let page = Conversation {
            messages: Vec::new(),
            earlier: false,
            later: false,
            parent: Some(parent.clone()),
            children: Vec::new(),
            summary: Summary {
                key: format!("{parent}/{agent}"),
                title: info.title.clone(),
                directory: info.directory.clone(),
                project: info.project.clone(),
                // The tab wears its own icon, but the reader classifies
                // tool calls by agent: Claude's Bash and Codex's
                // exec_command render as commands only under their agent.
                icon: if parent.starts_with("claude:") {
                    deck_protocol::SurfaceIcon::ClaudeCode
                } else {
                    deck_protocol::SurfaceIcon::Codex
                },
                updated: 0,
                open: None,
                imported: false,
                available: true,
                excerpt: String::new(),
                hit: 0,
            },
            working: None,
        };
        let reader =
            cx.new(|cx| Reader::new(peer.key.clone(), Some(peer.target()), page, false, cx));
        reader.update(cx, |reader, cx| {
            reader.loading(Some("Reading sub-agent…".into()), cx);
        });
        Self {
            peer,
            parent,
            agent,
            reader,
            poll: None,
            delay: ACTIVE,
            error: None,
        }
    }

    pub(super) fn reconnect(&mut self, peer: Peer, cx: &mut Context<'_, Self>) {
        let target = peer.target();
        self.peer = peer;
        self.poll = None;
        self.reader
            .update(cx, |reader, cx| reader.reconnect(target, cx));
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<'_, Self>) {
        if self.poll.is_some() {
            return;
        }
        let peer = self.peer.clone();
        let request = Request::Subagent {
            parent: self.parent.clone(),
            agent: self.agent.clone(),
        };
        self.poll = Some(cx.spawn(async move |this, cx| {
            let reply = cx
                .background_executor()
                .spawn(async move {
                    let Reply::Conversation(page) =
                        peer.connect()?.call(Command::Archive(request))?
                    else {
                        anyhow::bail!("expected a sub-agent conversation");
                    };
                    Ok(page)
                })
                .await;
            let Ok(delay) = this.update(cx, |view, cx| {
                match reply {
                    Ok(page) => {
                        view.error = None;
                        let working = page.working.map(|seconds| (Phase::Working, seconds));
                        let changed = view.reader.update(cx, |reader, cx| {
                            reader.loading(None, cx);
                            let changed = reader.page.messages != page.messages;
                            reader.stream(page.messages, cx);
                            reader.working(working, cx);
                            changed
                        });
                        view.delay = if changed || working.is_some() {
                            ACTIVE
                        } else {
                            (view.delay * 2).min(SETTLED)
                        };
                    }
                    Err(error) => {
                        let message = format!("{error:#}");
                        if view.error.as_ref() != Some(&message) {
                            tracing::warn!(%error, "reading sub-agent transcript");
                        }
                        view.error = Some(message);
                        view.reader
                            .update(cx, |reader, cx| reader.working(None, cx));
                        view.delay = SETTLED;
                    }
                }
                cx.notify();
                view.delay
            }) else {
                return;
            };
            cx.background_executor().timer(delay).await;
            // Invalidate only: a hidden tab is not rendered, so it stops asking.
            let _closed = this.update(cx, |view, cx| {
                view.poll = None;
                cx.notify();
            });
        }));
    }
}

impl Render for SubagentView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.refresh(cx);
        let mut view = v_flex().size_full();
        if let Some(error) = &self.error {
            view = view.child(
                div()
                    .px_2()
                    .py_1()
                    .text_sm()
                    .text_color(style::muted())
                    .child(error.clone()),
            );
        }
        // The reader sizes itself as a flex item. Inside anything but this
        // column it grows to its content and neither scrolls nor follows
        // new output.
        view.child(self.reader.clone())
    }
}

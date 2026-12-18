//! Serialized by the session owner. The provider publishes here and owns the
//! mapping from a Deck ticket to its own request ID. Viewers only see pages.
use super::{
    Action, Cursor, Decision, Draft, Entry, Event, Launch, MAX_DRAFT, Outcome, PAGE, Page, Pending,
    Provider, Question, Request, State, VERSION,
};
use super::{AgentAction, AgentState};
use anyhow::{Context as _, ensure};
use std::collections::VecDeque;
use std::time::Instant;

pub(super) const RETAIN: usize = 16 * PAGE;
const MAX_ITEM: usize = 8192;
const MAX_PENDING: usize = 16;

pub struct Driver {
    launch: Launch,
    state: State,
    turn_started: Option<Instant>,
    events: VecDeque<Entry>,
    // Fragments can merge until a viewer has seen them. Once published,
    // a sequence number must identify immutable text for every viewer.
    published: u64,
}

impl Driver {
    #[must_use]
    pub fn activity(&self) -> &'static str {
        if !self.state.pending.is_empty() {
            "approval"
        } else if self
            .state
            .agent
            .as_ref()
            .is_some_and(|s| s.turn.is_some() || s.submitting)
        {
            "working"
        } else {
            "idle"
        }
    }
    #[must_use]
    pub fn new(launch: Launch, draft: Draft, interactive: bool) -> Self {
        let agent = interactive.then(AgentState::default);
        Self {
            launch,
            state: State {
                draft,
                pending: vec![],
                interactive,
                agent,
            },
            events: VecDeque::new(),
            turn_started: None,
            published: 0,
        }
    }

    fn sequence(&self) -> u64 {
        self.events.back().map_or(0, |entry| entry.sequence)
    }

    fn push(&mut self, event: Event) -> u64 {
        let sequence = self.sequence() + 1;
        if self.events.len() == RETAIN {
            self.events.pop_front();
        }
        self.events.push_back(Entry { sequence, event });
        sequence
    }

    /// Only provider observations enter here. Decisions and draft changes
    /// have separate transitions and cannot be fabricated by a text event.
    pub fn publish(&mut self, event: Event) -> anyhow::Result<()> {
        match &event {
            Event::Text { item, delta } => {
                ensure!(
                    item.len() <= 256 && delta.len() <= MAX_ITEM,
                    "oversized fragment"
                );
                if let Some(Entry {
                    sequence,
                    event:
                        Event::Text {
                            item: previous,
                            delta: text,
                        },
                }) = self.events.back_mut()
                    && *sequence > self.published
                    && item == previous
                    && text.len() + delta.len() <= MAX_ITEM
                {
                    text.push_str(delta);
                    return Ok(());
                }
            }
            Event::ClaudeTask { task, status } => ensure!(
                self.launch.provider == Provider::Claude
                    && task.len() <= 256
                    && status.len() <= MAX_ITEM,
                "invalid Claude task"
            ),
            Event::CodexPlan { turn, plan } => ensure!(
                self.launch.provider == Provider::Codex
                    && turn.len() <= 256
                    && plan.len() <= MAX_ITEM,
                "invalid Codex plan"
            ),
            Event::Item { id, text, .. } => ensure!(
                id.len() <= 256 && text.len() <= MAX_ITEM,
                "invalid agent item"
            ),
            Event::Unsupported(name) => ensure!(
                name.len() <= 128
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c)),
                "invalid event name"
            ),
            _ => anyhow::bail!("invalid provider observation"),
        }
        self.push(event);
        Ok(())
    }

    /// On refusal the adapter must explicitly reject the vendor request.
    pub fn ask(&mut self, question: Question) -> anyhow::Result<u64> {
        ensure!(
            self.state.interactive && self.state.pending.len() < MAX_PENDING,
            "requests unavailable"
        );
        ensure!(
            match &question {
                Question::ClaudeInput { prompt } =>
                    self.launch.provider == Provider::Claude
                        && !prompt.is_empty()
                        && prompt.len() <= MAX_ITEM,
                Question::ClaudeTool { name, description } =>
                    self.launch.provider == Provider::Claude
                        && !name.is_empty()
                        && name.len() <= 256
                        && description.len() <= MAX_ITEM,
                Question::CodexCommand { command } | Question::CodexInput { prompt: command } =>
                    self.launch.provider == Provider::Codex
                        && !command.is_empty()
                        && command.len() <= MAX_ITEM,
            },
            "unsupported request"
        );
        let ticket = self.push(Event::Requested(question.clone()));
        self.state.pending.push(Pending { ticket, question });
        Ok(ticket)
    }

    pub fn cancel_all(&mut self) {
        while let Some(item) = self.state.pending.last() {
            self.cancel(item.ticket);
        }
    }

    pub fn cancel(&mut self, ticket: u64) {
        let pending = &mut self.state.pending;
        if let Some(index) = pending.iter().position(|request| request.ticket == ticket) {
            pending.remove(index);
            self.push(Event::Resolved {
                ticket,
                outcome: Outcome::Cancelled,
            });
        }
    }

    pub fn update_agent(&mut self, update: impl FnOnce(&mut AgentState)) -> anyhow::Result<()> {
        let state = self
            .state
            .agent
            .as_mut()
            .context("no native agent session")?;
        let previous = state.turn.clone();
        let submitting = state.submitting;
        update(state);
        if previous != state.turn {
            self.turn_started = state.turn.as_ref().map(|_| Instant::now());
        }
        if previous != state.turn || submitting != state.submitting || state.failure.is_some() {
            state.revision += 1;
        }
        self.push(Event::AgentChanged);
        Ok(())
    }

    /// A control revision fences duplicate submissions without racing streamed text.
    pub fn control(
        &mut self,
        launch: &Launch,
        revision: u64,
        command: AgentAction,
        dispatch: impl FnOnce(AgentAction, Option<String>) -> anyhow::Result<()>,
    ) -> anyhow::Result<Page> {
        self.verify(launch)?;
        let state = self
            .state
            .agent
            .as_ref()
            .context("no native agent session")?;
        ensure!(
            revision == state.revision && !state.submitting && state.failure.is_none(),
            "Agent state changed, check the conversation"
        );
        if let AgentAction::Send {
            selection: Some(choice),
            ..
        } = &command
        {
            ensure!(
                state.models.iter().any(|model| {
                    model.name == choice.model
                        && match &choice.effort {
                            Some(effort) => model.efforts.contains(effort),
                            None => model.efforts.is_empty() || launch.provider == Provider::Claude,
                        }
                }),
                "model or reasoning effort is unavailable"
            );
        }
        ensure!(
            match command {
                AgentAction::Queue(_) => launch.provider == Provider::Claude,
                AgentAction::Steer(_) => launch.provider == Provider::Codex,
                _ => true,
            },
            "control unavailable for this agent"
        );
        if let AgentAction::Send { text, .. }
        | AgentAction::Steer(text)
        | AgentAction::Queue(text) = &command
        {
            ensure!(
                !text.trim().is_empty() && text.len() <= MAX_DRAFT,
                "expected a message up to 128 KiB"
            );
        }
        ensure!(
            matches!(
                command,
                AgentAction::Stop | AgentAction::Steer(_) | AgentAction::Queue(_)
            ) == state.turn.is_some(),
            "turn changed"
        );
        ensure!(
            self.state.pending.is_empty() || command == AgentAction::Stop,
            "answer the pending request first"
        );
        dispatch(command, state.turn.clone())?;
        self.update_agent(|state| state.submitting = true)?;
        Ok(self.read(None))
    }

    /// Persist before acknowledging edits. Retire an answer before dispatch,
    /// including on a lost provider acknowledgement. Dispatch must enqueue
    /// or fail promptly, never wait for the provider to finish a turn.
    pub fn transact(
        &mut self,
        request: Request,
        persist: impl FnOnce(&Draft) -> anyhow::Result<()>,
        dispatch: impl FnOnce(u64, Decision) -> anyhow::Result<()>,
    ) -> anyhow::Result<Page> {
        super::check_version(request.version)?;
        match request.action {
            Action::Control { .. } => anyhow::bail!("native command requires an agent adapter"),
            Action::Read { after } => return Ok(self.read(after.as_ref())),
            Action::Older { before } => {
                self.verify(&before.launch)?;
                ensure!(
                    before.sequence > 0 && before.sequence <= self.sequence(),
                    "invalid history cursor"
                );
                let end = self
                    .events
                    .partition_point(|e| e.sequence < before.sequence);
                return Ok(self.page(end.saturating_sub(PAGE), end, false, false));
            }
            Action::Save { launch, mut draft } => {
                self.verify(&launch)?;
                ensure!(draft.text.len() <= MAX_DRAFT, "draft too large");
                ensure!(
                    draft.revision == self.state.draft.revision,
                    "draft changed elsewhere, keep your text and refresh before merging"
                );
                draft.revision = draft
                    .revision
                    .checked_add(1)
                    .context("draft revision exhausted")?;
                persist(&draft)?;
                self.state.draft = draft;
                self.push(Event::DraftChanged);
            }
            Action::Answer {
                launch,
                ticket,
                decision,
            } => {
                self.verify(&launch)?;
                let pending = &mut self.state.pending;
                let index = pending
                    .iter()
                    .position(|item| item.ticket == ticket)
                    .context("request already answered or no longer available")?;
                ensure!(
                    matches!(
                        (&pending[index].question, &decision),
                        (
                            Question::ClaudeTool { .. },
                            Decision::ClaudeAllowOnce | Decision::ClaudeDeny
                        ) | (
                            Question::CodexCommand { .. },
                            Decision::CodexAccept | Decision::CodexDecline
                        ) | (Question::CodexInput { .. }, Decision::CodexReply(_))
                            | (Question::ClaudeInput { .. }, Decision::ClaudeReply(_))
                    ) && !matches!(&decision,Decision::CodexReply(text)|Decision::ClaudeReply(text) if text.trim().is_empty() || text.len()>MAX_ITEM),
                    "decision does not match provider"
                );
                let result = dispatch(ticket, decision.clone());
                // A full bounded queue proves the adapter never received
                // this decision. An ambiguous transport failure does not.
                if let Err(error) = &result
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
                {
                    anyhow::bail!("answer was not queued, try again");
                }
                pending.remove(index);
                self.push(Event::Resolved {
                    ticket,
                    outcome: if result.is_ok() {
                        Outcome::Answered(decision)
                    } else {
                        Outcome::Unconfirmed
                    },
                });
                ensure!(
                    result.is_ok(),
                    "answer delivery unconfirmed, check the agent before continuing"
                );
            }
        }
        Ok(self.read(None))
    }

    fn verify(&self, launch: &Launch) -> anyhow::Result<()> {
        ensure!(
            launch == &self.launch,
            "this conversation changed or restarted, reconnect"
        );
        Ok(())
    }

    fn read(&mut self, after: Option<&Cursor>) -> Page {
        let end = self.events.len();
        if let Some(cursor) = after
            && cursor.launch == self.launch
            && let Some(count) = self.sequence().checked_sub(cursor.sequence)
            && let Ok(count) = usize::try_from(count)
            && count <= PAGE.min(end)
        {
            let start = end - count;
            let changed = self.events.range(start..).any(|e| {
                matches!(
                    e.event,
                    Event::DraftChanged
                        | Event::Requested(_)
                        | Event::Resolved { .. }
                        | Event::AgentChanged
                )
            });
            return self.page(start, end, false, changed);
        }
        self.page(end.saturating_sub(PAGE), end, true, true)
    }

    fn page(&mut self, start: usize, end: usize, reset: bool, state: bool) -> Page {
        self.published = self.sequence();
        Page {
            version: VERSION,
            launch: self.launch.clone(),
            turn_seconds: self.turn_started.map(|start| start.elapsed().as_secs()),
            entries: self.events.range(start..end).cloned().collect(),
            reset,
            older: start > 0,
            truncated: self.events.front().is_some_and(|entry| entry.sequence > 1),
            state: state.then(|| self.state.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn elapsed_time_survives_reattachment_and_unchanged_polls() {
        let launch = Launch {
            provider: Provider::Codex,
            conversation: "thread".into(),
            generation: "owner".into(),
        };
        let mut driver = Driver::new(launch.clone(), Draft::default(), true);
        assert_eq!(driver.read(None).turn_seconds, None);
        driver
            .update_agent(|state| state.turn = Some("first".into()))
            .unwrap();
        assert!(driver.read(None).turn_seconds.is_some());
        driver.turn_started = Some(Instant::now().checked_sub(Duration::from_secs(15)).unwrap());
        driver
            .update_agent(|state| state.submitting = false)
            .unwrap();
        let snapshot = driver.read(None);
        assert!(snapshot.turn_seconds.unwrap() >= 15);
        let poll = driver.read(Some(&Cursor {
            launch,
            sequence: snapshot.entries.last().unwrap().sequence,
        }));
        assert!(poll.state.is_none() && poll.entries.is_empty());
        assert!(poll.turn_seconds.unwrap() >= 15);
        driver.update_agent(|state| state.turn = None).unwrap();
        assert_eq!(driver.read(None).turn_seconds, None);
    }
}

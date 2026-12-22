//! Serialized by the session owner. The provider publishes here and owns the
//! mapping from a Deck ticket to its own request ID. Viewers only see pages.
use super::{
    Action, Cursor, Decision, Draft, Entry, Event, Launch, MAX_DRAFT, Outcome, PAGE, Page, Pending,
    Provider, Question, Request, State, VERSION,
};
use super::{AgentAction, AgentState, MAX_WORK, Phase, Status};
use anyhow::{Context as _, ensure};
use std::collections::VecDeque;
use std::time::Instant;

pub(super) const RETAIN: usize = 16 * PAGE;
pub(super) const MAX_ITEM: usize = 8192;
const MAX_PENDING: usize = 16;

/// Bounds a questions request so every viewer can show it whole: within
/// the counts, with text on each question and option, and no larger in
/// total than one item.
fn valid_questions(asks: &[super::Ask]) -> bool {
    let mut total = 0;
    !asks.is_empty()
        && asks.len() <= super::MAX_QUESTIONS
        && asks.iter().all(|ask| {
            total += ask.header.len() + ask.question.len();
            !ask.question.trim().is_empty()
                && ask.header.len() <= 256
                && ask.options.len() <= super::MAX_CHOICES
                && ask.options.iter().all(|choice| {
                    total += choice.label.len() + choice.description.len();
                    !choice.label.trim().is_empty() && choice.label.len() <= 1024
                })
        })
        && total <= MAX_ITEM
}

/// One answer per question, each naming at least one choice or typed text,
/// with a single choice where only one may be chosen. Each answer is
/// bounded alone, as each text reply was: an older viewer's one reply is
/// repeated for every question, so a bound on the whole set would refuse a
/// reply of a few hundred bytes to a full set.
fn valid_answers(asks: &[super::Ask], answers: &[Vec<String>]) -> bool {
    answers.len() == asks.len()
        && asks.iter().zip(answers).all(|(ask, answer)| {
            !answer.is_empty()
                && (ask.multiple || answer.len() == 1)
                && answer.iter().all(|text| !text.trim().is_empty())
                && answer.iter().map(String::len).sum::<usize>() <= MAX_ITEM
        })
}

pub struct Driver {
    launch: Launch,
    state: State,
    submission: Option<PendingSubmission>,
    turn_started: Option<Instant>,
    phase: Phase,
    tools: Vec<(String, Phase)>,
    events: VecDeque<Entry>,
    // Fragments can merge until a viewer has seen them. Once published,
    // a sequence number must identify immutable text for every viewer.
    published: u64,
    last_question: u64,
    status: Option<Status>,
}

/// The cleared editor can also mean a rollback to an empty draft. Only
/// provider acceptance makes the submitted attachments part of history.
#[derive(PartialEq, Eq)]
pub enum DraftWrite {
    Save,
    Unconfirmed,
    Accepted,
}

type Settle = Box<dyn FnOnce(&Draft, DraftWrite) -> anyhow::Result<()> + Send>;

struct PendingSubmission {
    recovery: Draft,
    settle: Settle,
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
            || self
                .status
                .as_ref()
                .is_some_and(|status| status.progress().is_some())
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
            submission: None,
            state: State {
                draft,
                pending: vec![],
                interactive,
                agent,
            },
            events: VecDeque::new(),
            turn_started: None,
            phase: Phase::Working,
            tools: Vec::new(),
            published: 0,
            last_question: 0,
            status: None,
        }
    }

    fn sequence(&self) -> u64 {
        self.events.back().map_or(0, |entry| entry.sequence)
    }

    fn push(&mut self, event: Event) -> u64 {
        // Keep one phase in the latest page even during a long stream.
        // A fresh viewer may have missed the original transition entirely.
        if self.phase != Phase::Working
            && !matches!(event, Event::Phase(_))
            && !self
                .events
                .iter()
                .rev()
                .take(PAGE - 1)
                .any(|entry| matches!(entry.event, Event::Phase(_)))
        {
            self.append(Event::Phase(self.phase));
        }
        self.append(event)
    }

    fn append(&mut self, event: Event) -> u64 {
        let sequence = self.sequence() + 1;
        let evicted = if self.events.len() == RETAIN {
            self.events.pop_front()
        } else {
            None
        };
        self.events.push_back(Entry { sequence, event });
        // A status is a snapshot, not a change, and a fresh viewer sees only
        // the retained journal. A long stream must not push the latest one
        // out, or a new viewer would show no sub-agents or context at all.
        if evicted.is_some_and(|entry| matches!(entry.event, Event::Status(_)))
            && !self
                .events
                .iter()
                .any(|entry| matches!(entry.event, Event::Status(_)))
            && let Some(status) = self.status.clone()
        {
            self.append(Event::Status(Box::new(status)));
        }
        sequence
    }

    /// Publishes a provider's snapshot when it differs from the last one.
    pub fn status(&mut self, status: Status) -> anyhow::Result<()> {
        ensure!(
            status.subagents.len() <= MAX_WORK
                && status.commands.len() <= MAX_WORK
                && status
                    .subagents
                    .iter()
                    .chain(&status.commands)
                    .all(|work| !work.id.is_empty()
                        && work.id.len() <= 256
                        && work.title.len() <= 512)
                && status.context.is_none_or(|context| context.window > 0),
            "invalid agent status"
        );
        if self.status.as_ref() == Some(&status) {
            return Ok(());
        }
        self.status = Some(status.clone());
        self.push(Event::Status(Box::new(status)));
        Ok(())
    }

    /// Only provider observations enter here. Decisions and draft changes
    /// have separate transitions and cannot be fabricated by a text event.
    pub fn publish(&mut self, mut event: Event) -> anyhow::Result<()> {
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
            Event::ClaudeTask { task, status } | Event::BackgroundTask { task, status, .. } => {
                ensure!(
                    self.launch.provider == Provider::Claude
                        && task.len() <= 256
                        && status.len() <= MAX_ITEM,
                    "invalid Claude task"
                );
            }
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
            Event::Unsupported(name) => {
                // Unknown provider names can contain arbitrary text. Never
                // disconnect the session just to display a diagnostic.
                if name.is_empty()
                    || name.len() > 128
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._/-".contains(&c))
                {
                    event = Event::Unsupported("unknown".into());
                }
            }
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
                Question::Questions(asks) => valid_questions(asks),
            },
            "unsupported request"
        );
        let ticket = self.push(Event::Requested(question.clone()));
        self.last_question = ticket;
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

    #[must_use]
    pub fn current_turn(&self, id: &str) -> bool {
        self.state.agent.as_ref().and_then(|s| s.turn.as_deref()) == Some(id)
    }

    pub fn phase(&mut self, phase: Phase) {
        if self.turn_started.is_some() && self.phase != phase {
            self.phase = phase;
            self.push(Event::Phase(phase));
        }
    }

    pub fn start_tool(&mut self, id: &str, phase: Phase) {
        if self.turn_started.is_none()
            || id.is_empty()
            || id.len() > 256
            || self.tools.len() >= 256
            || self.tools.iter().any(|(key, _)| key == id)
        {
            return;
        }
        self.tools.push((id.into(), phase));
        self.phase(phase);
    }

    pub fn finish_tool(&mut self, id: &str) {
        if let Some(index) = self.tools.iter().position(|(key, _)| key == id) {
            self.tools.remove(index);
            self.phase(
                self.tools
                    .last()
                    .map_or(Phase::WaitingForResponse, |(_, phase)| *phase),
            );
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
            self.tools.clear();
            self.phase = Phase::Working;
        }
        if previous != state.turn || submitting != state.submitting || state.failure.is_some() {
            state.revision += 1;
        }
        let started = previous != state.turn && state.turn.is_some();
        self.push(Event::AgentChanged);
        if started {
            self.phase(Phase::WaitingForResponse);
        }
        Ok(())
    }

    #[must_use]
    pub fn draft(&self) -> &Draft {
        &self.state.draft
    }

    /// The adapter can identify an upload without decoding its wire data.
    #[must_use]
    pub fn submitted_images(&self) -> &[super::Picture] {
        self.submission
            .as_ref()
            .map_or(&[], |submission| &submission.recovery.images)
    }

    pub fn verify_edit(&self, launch: &Launch, draft: &Draft) -> anyhow::Result<()> {
        self.verify(launch)?;
        ensure!(
            self.submission.is_none(),
            "Waiting for agent acknowledgement"
        );
        ensure!(
            draft.revision == self.state.draft.revision,
            "Draft changed on another machine"
        );
        ensure!(draft.revision <= u64::MAX - 2, "draft revision exhausted");
        ensure!(draft.text.len() <= MAX_DRAFT, "Draft exceeds 128 KiB");
        ensure!(
            draft.images.len() <= super::MAX_IMAGES
                && draft.images.iter().all(|image| !image.name.is_empty()
                    && image.name.len() <= 256
                    && !image.name.chars().any(char::is_control)),
            "Invalid draft images"
        );
        Ok(())
    }

    /// Submit exactly the displayed edit, including keystrokes newer than
    /// the last autosave. A second viewer cannot consume this revision.
    /// Persist gets an unconfirmed draft until the provider accepts the edit.
    pub fn compose(
        &mut self,
        edit: super::Edit,
        mut persist: impl FnMut(&Draft, DraftWrite) -> anyhow::Result<()> + Send + 'static,
        dispatch: impl FnOnce(AgentAction, Option<String>) -> anyhow::Result<()>,
    ) -> anyhow::Result<Page> {
        let super::Edit {
            launch,
            mut draft,
            submit,
            ..
        } = edit;
        self.verify_edit(&launch, &draft)?;
        draft.revision += 1;
        if let Some(submit) = submit {
            let active = self.state.agent.as_ref().is_some_and(|s| s.turn.is_some());
            let text = if draft.text.trim().is_empty() && !draft.images.is_empty() {
                "[Image]".to_owned()
            } else {
                draft.text.clone()
            };
            let command = if !active {
                AgentAction::Send {
                    text,
                    selection: submit.selection,
                }
            } else if launch.provider == Provider::Claude {
                AgentAction::Queue(text)
            } else {
                AgentAction::Steer(text)
            };
            let original = self.state.draft.clone();
            let cleared = Draft {
                revision: draft.revision,
                ..Draft::default()
            };
            // An interrupted owner reopens the submitted text and pictures
            // at a revision newer than any receipt for the temporary clear.
            draft.revision += 1;
            let mut staged = false;
            let result =
                self.dispatch_control(&launch, submit.revision, command, |command, turn| {
                    // A failed write must never send the message. On enqueue
                    // failure the old revision is still current.
                    persist(&draft, DraftWrite::Unconfirmed)?;
                    if let Err(error) = dispatch(command, turn) {
                        staged = true;
                        persist(&original, DraftWrite::Save)
                            .context("failed to restore rejected message")?;
                        staged = false;
                        return Err(error);
                    }
                    Ok(())
                });
            if let Err(error) = result {
                // If rollback also failed, retain the edit that is actually
                // on disk. Cleanup must not unlink its image files.
                if staged {
                    self.state.draft = draft;
                    self.push(Event::DraftChanged);
                }
                return Err(error);
            }
            self.submission = Some(PendingSubmission {
                recovery: draft,
                settle: Box::new(persist),
            });
            self.state.draft = cleared;
        } else {
            persist(&draft, DraftWrite::Save)?;
            self.state.draft = draft;
        }
        // A receipt does not advance the viewer's separate event cursor.
        let end = self.events.len();
        Ok(self.page(end, end, false, true))
    }

    /// Only a positive provider acknowledgement consumes the saved draft.
    /// A refusal or lost connection restores it without retrying the message.
    pub fn finish_submission(&mut self, accepted: bool) -> anyhow::Result<()> {
        let Some(submission) = self.submission.take() else {
            return Ok(());
        };
        let result = if accepted {
            (submission.settle)(&self.state.draft, DraftWrite::Accepted)
        } else {
            (submission.settle)(&submission.recovery, DraftWrite::Save)
        };
        if !accepted || result.is_err() {
            self.state.draft = submission.recovery;
            self.push(Event::DraftChanged);
        }
        result.context("recording agent acknowledgement, check delivery before resending")
    }

    /// A control revision fences duplicate submissions without racing streamed text.
    pub fn control(
        &mut self,
        launch: &Launch,
        revision: u64,
        command: AgentAction,
        dispatch: impl FnOnce(AgentAction, Option<String>) -> anyhow::Result<()>,
    ) -> anyhow::Result<Page> {
        self.dispatch_control(launch, revision, command, dispatch)?;
        Ok(self.read(None))
    }

    fn dispatch_control(
        &mut self,
        launch: &Launch,
        revision: u64,
        command: AgentAction,
        dispatch: impl FnOnce(AgentAction, Option<String>) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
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
        if let Some(choice) = command.selection() {
            ensure!(
                choice.available(launch.provider, &state.models),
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
        self.update_agent(|state| state.submitting = true)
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
            Action::Compose(_) | Action::Control { .. } => {
                anyhow::bail!("native command requires an agent adapter")
            }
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
            Action::Dictate { cursor, draft } => {
                ensure!(
                    self.state.pending.is_empty()
                        && cursor.sequence >= self.last_question
                        && cursor.sequence <= self.sequence()
                        && cursor.draft_revision == draft.revision
                        && self
                            .state
                            .agent
                            .as_ref()
                            .is_some_and(|agent| !agent.submitting && agent.failure.is_none()),
                    "The agent prompt changed during dictation"
                );
                self.save(&cursor.launch, draft, persist)?;
                // As with Compose, the revision alone notifies other viewers.
                // Keep the transcript out of the receipt and the edit out of
                // the limited replay journal.
                let end = self.events.len();
                return Ok(self.page(end, end, false, true));
            }
            Action::Save { launch, draft } => {
                self.save(&launch, draft, persist)?;
                self.push(Event::DraftChanged);
            }
            Action::Answer {
                launch,
                ticket,
                decision,
            } => {
                self.verify(&launch)?;
                let provider = self.launch.provider;
                let pending = &mut self.state.pending;
                let index = pending
                    .iter()
                    .position(|item| item.ticket == ticket)
                    .context("request already answered or no longer available")?;
                let decision = match (&pending[index].question, decision) {
                    // A viewer older than the questions form saw one text
                    // prompt and sent one reply: it answers every question.
                    (Question::Questions(asks), Decision::ClaudeReply(text))
                        if provider == Provider::Claude =>
                    {
                        Decision::Answers(vec![vec![text]; asks.len()])
                    }
                    (Question::Questions(asks), Decision::CodexReply(text))
                        if provider == Provider::Codex =>
                    {
                        Decision::Answers(vec![vec![text]; asks.len()])
                    }
                    (_, decision) => decision,
                };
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
                    ) && !matches!(&decision,Decision::CodexReply(text)|Decision::ClaudeReply(text) if text.trim().is_empty() || text.len()>MAX_ITEM)
                        || matches!(
                            (&pending[index].question, &decision),
                            (Question::Questions(asks), Decision::Answers(answers))
                                if valid_answers(asks, answers)
                        )
                        // Cancel declines the whole set with the provider's
                        // own decline.
                        || matches!(
                            (&pending[index].question, &decision, provider),
                            (Question::Questions(_), Decision::ClaudeDeny, Provider::Claude)
                                | (Question::Questions(_), Decision::CodexDecline, Provider::Codex)
                        ),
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

    fn save(
        &mut self,
        launch: &Launch,
        mut draft: Draft,
        persist: impl FnOnce(&Draft) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.verify_edit(launch, &draft)?;
        ensure!(
            draft.images == self.state.draft.images,
            "attachments require a composer edit"
        );
        draft.revision += 1;
        persist(&draft)?;
        self.state.draft = draft;
        Ok(())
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
            let changed = cursor.draft_revision != self.state.draft.revision
                || self.events.range(start..).any(|e| {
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
    use crate::live::{OWN_TURN, Work};
    use std::time::Duration;

    #[test]
    fn sub_agents_and_self_started_turns_count_as_working_but_a_server_does_not() {
        let launch = Launch {
            provider: Provider::Claude,
            conversation: "thread".into(),
            generation: "owner".into(),
        };
        let mut driver = Driver::new(launch, Draft::default(), true);
        let work = |id: &str, running, started| Work {
            id: id.into(),
            title: id.into(),
            running,
            started: Some(started),
            finished: None,
        };
        let mut status = Status {
            commands: vec![work("server", true, 1)],
            subagents: vec![work("old", false, 2)],
            ..Status::default()
        };
        driver.status(status.clone()).unwrap();
        assert_eq!((status.progress(), driver.activity()), (None, "idle"));
        assert!(status.commands[0].awaited());
        assert!(!work(OWN_TURN, true, 1).awaited());
        assert!(!work("build", false, 1).awaited());
        for service in [
            "Service: web server",
            "/bin/zsh -lc '# service: web server npm run dev'",
        ] {
            assert!(!work(service, true, 1).awaited(), "{service}");
        }
        assert!(work("Restart the service: wait for it", true, 1).awaited());
        status.subagents.push(work("later", true, 9));
        status.subagents.push(work("review", true, 5));
        driver.status(status.clone()).unwrap();
        assert_eq!(
            (status.progress(), driver.activity()),
            (Some((Phase::WaitingForAgent, Some(5))), "working")
        );
        status.commands.push(work(OWN_TURN, true, 7));
        assert_eq!(status.progress(), Some((Phase::Working, Some(7))));
    }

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
            draft_revision: 0,
            launch,
            sequence: snapshot.entries.last().unwrap().sequence,
        }));
        assert!(poll.state.is_none() && poll.entries.is_empty());
        assert!(poll.turn_seconds.unwrap() >= 15);
        driver.update_agent(|state| state.turn = None).unwrap();
        assert_eq!(driver.read(None).turn_seconds, None);
    }
}

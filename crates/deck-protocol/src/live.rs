//! Reconnectable, read-mostly views of a detached agent. A cursor describes
//! observed events, never permission to retry an unacknowledged action.
use crate::archive::Message;
use crate::{
    SurfaceId,
    control::{Command, Link, Reply},
};
use anyhow::{bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

mod driver;
pub use driver::{DraftWrite, Driver};
#[cfg(test)]
mod tests;

pub const VERSION: u16 = 5;
// Version 6 is reserved for inbox delivery with a saved model selection.
pub const ACTIVITY_VERSION: u16 = 7;
pub const PICTURE_VERSION: u16 = 8;
/// Adds [`Event::Status`]: sub-agents, background commands and context use.
pub const STATUS_VERSION: u16 = 9;
/// Adds [`Question::Questions`] and [`Decision::Answers`].
pub const QUESTIONS_VERSION: u16 = 10;
pub const MAX_DRAFT: usize = 128 * 1024;
/// Entries per list in a [`Status`]. Older finished work is dropped first.
pub const MAX_WORK: usize = 64;
pub const MAX_IMAGES: usize = 4;
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const PAGE: usize = 32;

/// Both the forwarding host and the detached owner check the schema.
pub fn check_version(version: u16) -> anyhow::Result<()> {
    // Viewers downgrade on a refusal containing "expected 5", so the
    // message keeps that prefix.
    ensure!(
        matches!(
            version,
            VERSION | ACTIVITY_VERSION | PICTURE_VERSION | STATUS_VERSION | QUESTIONS_VERSION
        ),
        "conversation version {version}, expected {VERSION}, {ACTIVITY_VERSION}, {PICTURE_VERSION}, {STATUS_VERSION} or {QUESTIONS_VERSION}"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Provider {
    Claude,
    Codex,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launch {
    pub provider: Provider,
    pub conversation: String,
    pub generation: String,
}

impl Launch {
    #[must_use]
    pub fn archive_key(&self) -> String {
        let provider = match self.provider {
            Provider::Codex => "codex",
            Provider::Claude => "claude",
        };
        format!("{provider}:{}", self.conversation)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// Autosaving must not consume the conversation replay budget.
    pub draft_revision: u64,
    pub launch: Launch,
    pub sequence: u64,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub revision: u64,
    pub text: String,
    #[serde(default)]
    pub images: Vec<Picture>,
}

/// Lightweight references are safe to repeat in snapshots. Bytes travel
/// once, on the edit which introduces a new image.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picture {
    pub hash: [u8; 32],
    pub name: String,
}

/// Requested separately so normal polling never resends pixels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thumbnail {
    pub picture: Picture,
    pub png: Vec<u8>,
}

pub const THUMBNAIL_EDGE: u32 = 80;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    pub revision: u64,
    pub selection: Option<Selection>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    pub launch: Launch,
    pub draft: Draft,
    pub uploads: Vec<Vec<u8>>,
    pub submit: Option<Submission>,
}

/// Keep each provider's decisions distinct even when their buttons look alike.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Question {
    ClaudeTool {
        name: String,
        description: String,
    },
    CodexCommand {
        command: String,
    },
    CodexInput {
        prompt: String,
    },
    ClaudeInput {
        prompt: String,
    },
    /// Every question of one request, so a viewer can show them together
    /// and take the answers in any order. Viewers below
    /// [`QUESTIONS_VERSION`] see one text prompt instead.
    Questions(Vec<Ask>),
}

/// One question of a [`Question::Questions`] request, as the agent asked it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    /// A short label for the question; may be empty.
    pub header: String,
    pub question: String,
    pub options: Vec<Choice>,
    /// Whether more than one option may be chosen.
    pub multiple: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub label: String,
    pub description: String,
}

pub const MAX_QUESTIONS: usize = 16;
pub const MAX_CHOICES: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    ClaudeAllowOnce,
    ClaudeDeny,
    CodexAccept,
    CodexDecline,
    CodexReply(String),
    ClaudeReply(String),
    /// Answers to a [`Question::Questions`], one list per question in the
    /// same order: the chosen option labels, then any typed answer.
    Answers(Vec<Vec<String>>),
}

impl Question {
    /// The request as one text prompt, for viewers that predate
    /// [`Question::Questions`].
    fn legacy(&self, provider: Provider) -> Self {
        let Self::Questions(asks) = self else {
            return self.clone();
        };
        let mut lines = Vec::new();
        for ask in asks {
            lines.push(ask.question.clone());
            for choice in &ask.options {
                lines.push(format!("{}  {}", choice.label, choice.description));
            }
        }
        let mut prompt = lines.join("\n");
        if prompt.len() > driver::MAX_ITEM {
            let mut end = driver::MAX_ITEM;
            while !prompt.is_char_boundary(end) {
                end -= 1;
            }
            prompt.truncate(end);
        }
        match provider {
            Provider::Claude => Self::ClaudeInput { prompt },
            Provider::Codex => Self::CodexInput { prompt },
        }
    }
}

impl Decision {
    /// Answers as one text reply, for viewers that predate
    /// [`Decision::Answers`].
    fn legacy(&self, provider: Provider) -> Self {
        let Self::Answers(answers) = self else {
            return self.clone();
        };
        let text = answers
            .iter()
            .map(|answer| answer.join(", "))
            .collect::<Vec<_>>()
            .join("\n");
        match provider {
            Provider::Claude => Self::ClaudeReply(text),
            Provider::Codex => Self::CodexReply(text),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    /// Unique within a launch even if a provider reuses a request ID.
    pub ticket: u64,
    pub question: Question,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Answered(Decision),
    Cancelled,
    Unconfirmed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Text {
        item: String,
        delta: String,
    },
    ClaudeTask {
        task: String,
        status: String,
    },
    CodexPlan {
        turn: String,
        plan: String,
    },
    Requested(Question),
    Resolved {
        ticket: u64,
        outcome: Outcome,
    },
    DraftChanged,
    Unsupported(String),
    Item {
        id: String,
        kind: ItemKind,
        text: String,
    },
    AgentChanged,
    Phase(Phase),
    BackgroundTask {
        task: String,
        kind: TaskKind,
        status: String,
    },
    /// A complete snapshot, replacing any earlier one. Schema 9 only.
    Status(Box<Status>),
}

/// What a conversation runs beside its main turn, and how full its context
/// is. Providers report these differently; the owner merges them into one
/// snapshot and publishes it whenever any part changes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub context: Option<ContextUse>,
    pub subagents: Vec<Work>,
    /// The agent's own background shells, not Deck jobs.
    pub commands: Vec<Work>,
}

/// The ID of the entry for a turn Claude starts by itself, such as when a
/// background command finishes or a scheduled task fires.
pub const OWN_TURN: &str = "own-turn";

impl Status {
    /// What the agent is still doing with no turn open, and since when in
    /// Unix seconds. A background command alone does not count, since the
    /// agent itself is idle: see [`Work::awaited`].
    #[must_use]
    pub fn progress(&self) -> Option<(Phase, Option<u64>)> {
        if let Some(own) = self
            .commands
            .iter()
            .find(|work| work.running && work.id == OWN_TURN)
        {
            return Some((Phase::Working, own.started));
        }
        let mut agents = self.subagents.iter().filter(|work| work.running).peekable();
        agents.peek()?;
        Some((
            Phase::WaitingForAgent,
            agents.filter_map(|work| work.started).min(),
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUse {
    pub used: u64,
    pub window: u64,
}

impl ContextUse {
    #[must_use]
    pub fn percent(&self) -> u8 {
        let percent = self.used.saturating_mul(100) / self.window.max(1);
        u8::try_from(percent.min(100)).unwrap_or(100)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    /// The provider's ID: a Claude task or tool call, or a Codex thread.
    pub id: String,
    pub title: String,
    pub running: bool,
    /// Unix seconds on the owner's clock. Unknown for work the owner only
    /// learned about from replayed history, such as after a resume.
    pub started: Option<u64>,
    pub finished: Option<u64>,
}

impl Work {
    /// Whether this is a background command the agent waits for, rather than
    /// a service, such as a dev server, that is meant to keep running. The
    /// launch prompt asks agents to mark a service in the text that becomes
    /// its title: Claude's description of the command, or a shell comment for
    /// Codex, which reports only the command. Neither age nor an open port
    /// tells them apart: a build can take hours, and tests start servers.
    #[must_use]
    pub fn awaited(&self) -> bool {
        let title = self.title.to_ascii_lowercase();
        let service = title.starts_with("service:") || title.contains("# service:");
        self.running && self.id != OWN_TURN && !service
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskKind {
    Command,
    Agent,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    #[default]
    Working,
    Waiting,
    Thinking,
    Writing,
    Command,
    Reading,
    Editing,
    Searching,
    Tool,
    Agent,
    WaitingForAgent,
    Compacting,
    WaitingForResponse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemKind {
    User,
    Assistant,
    Tool,
    Subagent,
    Review,
    Notice,
    Command,
    Changes,
    Reasoning,
    Output,
    Image,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentAction {
    Send {
        text: String,
        selection: Option<Selection>,
    },
    Steer(String),
    Stop,
    // Only the digest travels on the wire. The detached owner reads the
    // current preference on wake, including after a host replacement.
    Inbox([u8; 32], #[serde(skip)] Option<Selection>),
    Queue(String),
}

impl AgentAction {
    #[must_use]
    pub fn selection(&self) -> Option<&Selection> {
        match self {
            Self::Send { selection, .. } | Self::Inbox(_, selection) => selection.as_ref(),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub model: String,
    pub effort: Option<String>,
}

impl Selection {
    #[must_use]
    pub fn available(&self, provider: Provider, models: &[Model]) -> bool {
        self.offered(models)
            .is_some_and(|model| match &self.effort {
                Some(effort) => model.efforts.contains(effort),
                None => model.efforts.is_empty() || provider == Provider::Claude,
            })
    }

    /// The list entry for this model. Claude choices saved by older versions
    /// can hold a short name (`opus`), which stands for the first model of
    /// that family: Claude lists the current one ahead of earlier ones.
    #[must_use]
    pub fn offered<'a>(&self, models: &'a [Model]) -> Option<&'a Model> {
        models
            .iter()
            .find(|model| model.name == self.model)
            .or_else(|| {
                models.iter().find(|model| {
                    model
                        .name
                        .strip_prefix("claude-")
                        .and_then(|name| name.strip_prefix(self.model.as_str()))
                        .is_some_and(|version| version.starts_with('-'))
                })
            })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub name: String,
    pub label: String,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
}

/// The newest offered version of the model `name`, when `name` is older.
/// A name without a version, such as Claude's `opus`, stands for the current
/// model and is never older.
#[must_use]
pub fn newer_version<'a>(name: &str, models: &'a [Model]) -> Option<&'a Model> {
    let (family, version) = family_and_version(name)?;
    models
        .iter()
        .filter_map(|model| {
            let (other, newer) = family_and_version(&model.name)?;
            (other == family && newer > version).then_some((newer, model))
        })
        .max_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, model)| model)
}

/// Splits `gpt-6.3-astra` into `[gpt, astra]` and `[6, 3]`, and
/// `claude-haiku-4-5-20251001` into `[claude, haiku]` and `[4, 5]`.
fn family_and_version(name: &str) -> Option<(Vec<&str>, Vec<u32>)> {
    // `[1m]` marks a larger context window of the same model.
    let name = name.split_once('[').map_or(name, |(name, _)| name);
    let mut family = Vec::new();
    let mut version = Vec::new();
    for part in name.split('-') {
        let numbers: Result<Vec<u32>, _> = part.split('.').map(str::parse).collect();
        match numbers {
            // A release date says nothing about which version is newer:
            // Claude dates only some of its names.
            Ok(_) if part.len() == 8 => {}
            Ok(numbers) => version.extend(numbers),
            Err(_) => family.push(part),
        }
    }
    (!version.is_empty()).then_some((family, version))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentState {
    pub selected: Selection,
    pub models: Vec<Model>,
    pub model_error: Option<String>,
    pub revision: u64,
    pub turn: Option<String>,
    pub submitting: bool,
    pub tokens: Option<u64>,
    pub failure: Option<String>,
    pub inbox_ack: Option<[u8; 32]>,
}

impl AgentState {
    /// The displayed preference may differ from the new agent process's defaults.
    pub fn submission(
        &self,
        provider: Provider,
        preference: Option<&Selection>,
    ) -> anyhow::Result<Submission> {
        // Queue and Steer belong to the active turn, with its existing settings.
        let preference = preference.filter(|_| self.turn.is_none());
        if let Some(choice) = preference {
            ensure!(!self.models.is_empty(), "Waiting for available models");
            ensure!(
                choice.available(provider, &self.models),
                "Saved model or thinking effort unavailable. Choose another before sending."
            );
        }
        Ok(Submission {
            revision: self.revision,
            // A native command such as Claude's /model can change the
            // process without changing Deck's last acknowledged selection.
            selection: preference.cloned(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub sequence: u64,
    pub event: Event,
}

/// The native tab and a CLI screen snapshot fold the same event sequence.
#[must_use]
pub fn messages(entries: &[Entry]) -> Vec<Message> {
    let mut rows = Vec::new();
    fold(entries, &mut rows, &mut HashMap::new());
    deduplicate_reviews(rows.into_iter().map(|row| row.message).collect())
}

struct Row {
    message: Message,
    // Keep the original ID for the reader, even if a later completion
    // outlives the start event in the journal.
    latest: u64,
}

fn fold(entries: &[Entry], rows: &mut Vec<Row>, indices: &mut HashMap<String, usize>) -> bool {
    let mut changed = false;
    for entry in entries {
        let (key, role, text, append) = match &entry.event {
            Event::Text { item, delta } => (item.clone(), "Agent", delta.clone(), true),
            Event::Item { id, kind, text } => {
                let role = match kind {
                    ItemKind::Assistant => "Agent",
                    ItemKind::User => "You",
                    ItemKind::Tool => "Tool",
                    ItemKind::Subagent => "Subagent",
                    ItemKind::Review => "Review",
                    ItemKind::Notice => "Deck",
                    ItemKind::Command => "Command",
                    ItemKind::Changes => "File changes",
                    ItemKind::Reasoning => "Reasoning summary",
                    ItemKind::Output => "Tool output",
                    ItemKind::Image => "Image",
                };
                (id.clone(), role, text.clone(), false)
            }
            Event::ClaudeTask { task, status } | Event::BackgroundTask { task, status, .. } => {
                let key = format!("task-{task}");
                let role = match &entry.event {
                    Event::BackgroundTask {
                        kind: TaskKind::Agent,
                        ..
                    } => "Background agent",
                    Event::BackgroundTask {
                        kind: TaskKind::Command,
                        ..
                    } => "Background command",
                    _ => "Background task",
                };
                (key, role, status.clone(), false)
            }
            Event::CodexPlan { turn, plan } => {
                (format!("plan-{turn}"), "Plan", plan.clone(), false)
            }
            Event::Unsupported(name) => (
                entry.sequence.to_string(),
                "Deck",
                format!("Unsupported agent event `{name}`"),
                false,
            ),
            _ => continue,
        };
        changed = true;
        if let Some(index) = indices.get(&key) {
            rows[*index].latest = entry.sequence;
            let row = &mut rows[*index].message;
            if append {
                row.text.push_str(&text);
            } else {
                // Claude's completion often omits the type from task_started.
                if role != "Background task" {
                    row.role = role.into();
                }
                row.text = text;
            }
        } else {
            indices.insert(key, rows.len());
            rows.push(Row {
                latest: entry.sequence,
                message: Message {
                    id: i64::try_from(entry.sequence).unwrap_or(i64::MAX),
                    role: role.into(),
                    text,
                },
            });
        }
    }
    changed
}

fn deduplicate_reviews(mut rows: Vec<Message>) -> Vec<Message> {
    // Codex can repeat the review result as a separate assistant item.
    rows.dedup_by(|next, previous| {
        previous.role == "Review" && next.role == "Agent" && previous.text == next.text
    });
    rows
}

/// Live readers retain dialogue separately from the transport journal.
/// Fold only new events so evicting the first delta or tool start cannot
/// turn a completed reply back into a fragment or a duplicate.
#[derive(Default)]
pub struct Transcript {
    cursor: Option<Cursor>,
    rows: Vec<Row>,
    indices: HashMap<String, usize>,
    changed: bool,
}

impl Transcript {
    /// Budget for dialogue outside the journal, including any indexed
    /// history a reader loads on a fresh attachment.
    pub const OLDER_ROWS: usize = 64;
    pub const OLDER_BYTES: usize = 96 * 1024;

    /// Returns true for a new launch or a gap beyond the replay window.
    pub fn update(&mut self, viewer: &Viewer) -> bool {
        self.changed = false;
        let Some(cursor) = viewer.cursor() else {
            return false;
        };
        let entries = viewer.entries();
        let first = entries.first().map_or(0, |entry| entry.sequence);
        let after = self
            .cursor
            .as_ref()
            .filter(|previous| {
                previous.launch == cursor.launch
                    && previous.sequence <= cursor.sequence
                    && previous.sequence.saturating_add(1) >= first
            })
            .map(|previous| previous.sequence);
        let start = if let Some(sequence) = after {
            entries.partition_point(|entry| entry.sequence <= sequence)
        } else {
            self.rows.clear();
            self.indices.clear();
            self.changed = true;
            0
        };
        self.changed |= fold(&entries[start..], &mut self.rows, &mut self.indices);
        self.cursor = Some(cursor.clone());
        self.trim(first, entries);
        after.is_none()
    }

    fn trim(&mut self, first: u64, entries: &[Entry]) {
        // Activity stays detailed for the journal's lifetime. Beyond
        // that, keep only recent conversation, bounded by rows and bytes.
        let mut budget = Self::OLDER_BYTES;
        let mut remaining = Self::OLDER_ROWS;
        let mut removed = Vec::new();
        let mut active_bytes = 0;
        for (index, row) in self.rows.iter().enumerate().rev() {
            if row.latest >= first {
                active_bytes += row.message.text.len();
                continue;
            }
            if matches!(row.message.role.as_str(), "You" | "Agent" | "Image") && remaining > 0 {
                if let Some(left) = budget.checked_sub(row.message.text.len()) {
                    budget = left;
                    remaining -= 1;
                    continue;
                }
                remaining = 0;
            }
            removed.push(index);
        }
        // A single item can stream indefinitely. Once active text exceeds
        // a full journal of 8 KiB fragments, keep just the fragments still
        // in the journal, preserving each row's original role and ID.
        if active_bytes > driver::RETAIN * 8192 {
            let mut replay = Vec::new();
            let mut indices = HashMap::new();
            fold(entries, &mut replay, &mut indices);
            for (key, source) in indices {
                if let Some(index) = self.indices.get(&key) {
                    self.rows[*index].message.text =
                        std::mem::take(&mut replay[source].message.text);
                }
            }
        }
        if removed.is_empty() {
            return;
        }
        self.changed = true;
        removed.reverse();
        let mut index = 0;
        let mut discard = removed.iter().copied().peekable();
        self.rows.retain(|_| {
            let keep = discard.next_if_eq(&index).is_none();
            index += 1;
            keep
        });
        self.indices.retain(|_, index| {
            let Err(before) = removed.binary_search(index) else {
                return false;
            };
            *index -= before;
            true
        });
    }

    /// A phase or state update alone doesn't require copying the text.
    #[must_use]
    pub fn changed(&self) -> bool {
        self.changed
    }

    #[must_use]
    pub fn messages(&self) -> Vec<Message> {
        deduplicate_reviews(self.rows.iter().map(|row| row.message.clone()).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub version: u16,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    Read {
        after: Option<Cursor>,
    },
    Older {
        before: Cursor,
    },
    Save {
        launch: Launch,
        draft: Draft,
    },
    Answer {
        launch: Launch,
        ticket: u64,
        decision: Decision,
    },
    Control {
        launch: Launch,
        revision: u64,
        command: AgentAction,
    },
    Compose(Box<Edit>),
    Dictate {
        cursor: Cursor,
        draft: Draft,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub version: u16,
    pub launch: Launch,
    pub entries: Vec<Entry>,
    /// Owner clock, also sent on an unchanged poll so a second viewer and
    /// a reconnected viewer see the same elapsed time without clock sync.
    pub turn_seconds: Option<u64>,
    /// Discard the previous window on first attachment, relaunch or a gap.
    pub reset: bool,
    pub older: bool,
    pub truncated: bool,
    /// Present on a reset or state change. An unchanged read transfers no draft.
    pub state: Option<State>,
}

impl Page {
    // Keep sequence numbers contiguous for old viewers and detached hosts.
    pub fn for_viewer(&mut self, version: u16) {
        self.version = version;
        if version < QUESTIONS_VERSION {
            // An older viewer answers the text prompt with one reply, which
            // the driver applies to every question.
            let provider = self.launch.provider;
            for entry in &mut self.entries {
                match &mut entry.event {
                    Event::Requested(question) => *question = question.legacy(provider),
                    Event::Resolved {
                        outcome: Outcome::Answered(decision),
                        ..
                    } => *decision = decision.legacy(provider),
                    _ => {}
                }
            }
            for pending in self.state.iter_mut().flat_map(|state| &mut state.pending) {
                pending.question = pending.question.legacy(provider);
            }
        }
        if version < STATUS_VERSION {
            // Every schema has AgentChanged, and a viewer only rereads state
            // on it, so the replacement is harmless.
            for entry in &mut self.entries {
                if matches!(entry.event, Event::Status(_)) {
                    entry.event = Event::AgentChanged;
                }
            }
        }
        if version < PICTURE_VERSION {
            for entry in &mut self.entries {
                if let Event::Item { kind, text, .. } = &mut entry.event
                    && *kind == ItemKind::Image
                {
                    *kind = ItemKind::User;
                    *text = "[Attachment]".into();
                }
            }
        }
        if version == VERSION {
            for entry in &mut self.entries {
                match &mut entry.event {
                    Event::Phase(_) => entry.event = Event::AgentChanged,
                    Event::Item { kind, .. }
                        if matches!(
                            kind,
                            ItemKind::Command
                                | ItemKind::Changes
                                | ItemKind::Reasoning
                                | ItemKind::Output
                        ) =>
                    {
                        *kind = ItemKind::Tool;
                    }
                    Event::BackgroundTask { task, status, .. } => {
                        entry.event = Event::ClaudeTask {
                            task: std::mem::take(task),
                            status: std::mem::take(status),
                        };
                    }
                    _ => {}
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub draft: Draft,
    pub pending: Vec<Pending>,
    pub interactive: bool,
    pub agent: Option<AgentState>,
}

impl Link {
    /// A fresh attachment may start halfway through a streamed message.
    /// Retrieve preceding pages without moving the live cursor backwards.
    pub fn conversation(
        &mut self,
        surface: SurfaceId,
        after: Option<Cursor>,
    ) -> anyhow::Result<(Vec<Page>, Option<Selection>)> {
        let (first, selection) = self.live_with_selection(surface, Action::Read { after })?;
        let mut older = first.reset && first.older;
        let mut pages = vec![first];
        while older && pages.len() < driver::RETAIN / PAGE {
            let Some(last) = pages.last() else { break };
            let Some(entry) = last.entries.first() else {
                break;
            };
            let before = Cursor {
                draft_revision: 0,
                launch: last.launch.clone(),
                sequence: entry.sequence,
            };
            let page = self.live(
                surface,
                Action::Older {
                    before: before.clone(),
                },
            )?;
            ensure!(
                page.launch == before.launch && !page.reset && page.entries.len() <= PAGE,
                "conversation changed during replay"
            );
            if page.entries.is_empty() {
                break;
            }
            ensure!(
                page.entries
                    .last()
                    .is_some_and(|entry| entry.sequence.checked_add(1) == Some(before.sequence)),
                "conversation replay gap"
            );
            older = page.older;
            pages.push(page);
        }
        Ok((pages, selection))
    }
    /// The caller owns both reconnect and ambiguous-result handling.
    pub fn live(&mut self, surface: SurfaceId, action: Action) -> anyhow::Result<Page> {
        Ok(self.live_with_selection(surface, action)?.0)
    }

    fn live_with_selection(
        &mut self,
        surface: SurfaceId,
        action: Action,
    ) -> anyhow::Result<(Page, Option<Selection>)> {
        let mut legacy = self.legacy_live.take();
        let result = live_request(&mut legacy, action, |version, action| {
            let reply = self.call(Command::Live {
                surface,
                request: Box::new(Request { version, action }),
            })?;
            let Reply::Live(page, selection) = reply else {
                bail!("expected a conversation update");
            };
            check_version(page.version)?;
            Ok((*page, selection))
        });
        self.legacy_live = legacy;
        result
    }
}

fn live_request(
    legacy: &mut Option<(Launch, u16)>,
    action: Action,
    mut call: impl FnMut(u16, Action) -> anyhow::Result<(Page, Option<Selection>)>,
) -> anyhow::Result<(Page, Option<Selection>)> {
    // A host can have both old and new owners. A restart can replace one
    // without closing this link. Get the new launch's full activity on reset.
    let cursor = match &action {
        Action::Read { after } => after.as_ref(),
        Action::Older { before } => Some(before),
        _ => return call(VERSION, action),
    };
    if let Some(cursor) = cursor
        && let Some((launch, version)) = legacy.as_ref()
        && launch == &cursor.launch
    {
        let reply = call(*version, action.clone())?;
        if reply.0.launch == cursor.launch {
            return Ok(reply);
        }
    }
    // Only downgrade on an explicit refusal. An old owner returns this
    // diagnostic through the forwarding host's restart instructions.
    for version in [
        QUESTIONS_VERSION,
        STATUS_VERSION,
        PICTURE_VERSION,
        ACTIVITY_VERSION,
        VERSION,
    ] {
        match call(version, action.clone()) {
            Err(error)
                if version != VERSION
                    && error
                        .to_string()
                        .contains(&format!("conversation version {version}, expected 5")) => {}
            result => {
                let reply = result?;
                *legacy = (version != QUESTIONS_VERSION).then(|| (reply.0.launch.clone(), version));
                return Ok(reply);
            }
        }
    }
    bail!("no compatible conversation version")
}

/// One viewer per machine and surface. Keep the latest window here.
/// Older pages are separate so history navigation cannot rewind live state.
#[derive(Default)]
pub struct Viewer {
    cursor: Option<Cursor>,
    state: Option<State>,
    entries: Vec<Entry>,
}

impl Viewer {
    #[must_use]
    pub fn phase(&self) -> Phase {
        self.entries
            .iter()
            .rev()
            .find_map(|entry| match entry.event {
                Event::Phase(phase) => Some(phase),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// The latest snapshot. The owner keeps one in its retained journal.
    #[must_use]
    pub fn status(&self) -> Option<&Status> {
        self.entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.event {
                Event::Status(status) => Some(status.as_ref()),
                _ => None,
            })
    }

    pub fn attach(&mut self, mut pages: Vec<Page>) -> bool {
        pages.reverse();
        let Some(latest) = pages.pop() else {
            return false;
        };
        if !self.apply(latest) {
            return false;
        }
        if !pages.is_empty() {
            let mut older: Vec<_> = pages.into_iter().flat_map(|page| page.entries).collect();
            older.append(&mut self.entries);
            self.entries = older;
        }
        true
    }
    #[must_use]
    pub fn cursor(&self) -> Option<&Cursor> {
        self.cursor.as_ref()
    }

    #[must_use]
    pub fn state(&self) -> Option<&State> {
        self.state.as_ref()
    }

    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn refresh(&mut self, link: &mut Link, surface: SurfaceId) -> anyhow::Result<()> {
        let page = link.live(
            surface,
            Action::Read {
                after: self.cursor.clone(),
            },
        )?;
        if !self.apply(page) {
            // Only a read may be retried. A discontinuity must never
            // duplicate an answer or a draft edit.
            let page = link.live(surface, Action::Read { after: None })?;
            ensure!(
                page.reset && self.apply(page),
                "invalid conversation snapshot"
            );
        }
        Ok(())
    }

    pub fn apply(&mut self, page: Page) -> bool {
        let mut sequence = if page.reset {
            if page.state.is_none() {
                return false;
            }
            page.entries
                .first()
                .map_or(0, |entry| entry.sequence.saturating_sub(1))
        } else if let Some(cursor) = &self.cursor
            && cursor.launch == page.launch
        {
            cursor.sequence
        } else {
            return false;
        };
        if page.entries.len() > PAGE {
            return false;
        }
        for entry in &page.entries {
            if sequence.checked_add(1) != Some(entry.sequence) {
                return false;
            }
            sequence = entry.sequence;
        }
        if page.reset {
            self.entries.clear();
        }
        if let Some(state) = page.state {
            self.state = Some(state);
        }
        self.entries.extend(page.entries);
        let excess = self.entries.len().saturating_sub(driver::RETAIN);
        self.entries.drain(..excess);
        self.cursor = Some(Cursor {
            draft_revision: self.state.as_ref().map_or(0, |s| s.draft.revision),
            launch: page.launch,
            sequence,
        });
        true
    }
}

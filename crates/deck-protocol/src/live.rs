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
pub use driver::Driver;
#[cfg(test)]
mod tests;

pub const VERSION: u16 = 5;
pub const MAX_DRAFT: usize = 128 * 1024;
pub const MAX_IMAGES: usize = 4;
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
pub const PAGE: usize = 32;

/// Both the forwarding host and the detached owner check the schema.
pub fn check_version(version: u16) -> anyhow::Result<()> {
    ensure!(
        version == VERSION,
        "conversation version {version}, expected {VERSION}"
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
    ClaudeTool { name: String, description: String },
    CodexCommand { command: String },
    CodexInput { prompt: String },
    ClaudeInput { prompt: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    ClaudeAllowOnce,
    ClaudeDeny,
    CodexAccept,
    CodexDecline,
    CodexReply(String),
    ClaudeReply(String),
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemKind {
    User,
    Assistant,
    Tool,
    Subagent,
    Review,
    Notice,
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
        models.iter().any(|model| {
            model.name == self.model
                && match &self.effort {
                    Some(effort) => model.efforts.contains(effort),
                    None => model.efforts.is_empty() || provider == Provider::Claude,
                }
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
    let mut rows = Vec::<Message>::new();
    let mut indices = HashMap::<String, usize>::new();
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
                };
                (id.clone(), role, text.clone(), false)
            }
            Event::ClaudeTask { task, status } => {
                (format!("task-{task}"), "Subagent", status.clone(), false)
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
        if let Some(index) = indices.get(&key) {
            let row = &mut rows[*index];
            if append {
                row.text.push_str(&text);
            } else {
                row.role = role.into();
                row.text = text;
            }
        } else {
            indices.insert(key, rows.len());
            rows.push(Message {
                id: i64::try_from(entry.sequence).unwrap_or(i64::MAX),
                role: role.into(),
                text,
            });
        }
    }
    // Codex can repeat the review result as a separate assistant item.
    rows.dedup_by(|next, previous| {
        previous.role == "Review" && next.role == "Agent" && previous.text == next.text
    });
    rows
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
        let request = Box::new(Request {
            version: VERSION,
            action,
        });
        let Reply::Live(page, selection) = self.call(Command::Live { surface, request })? else {
            bail!("expected a conversation update");
        };
        check_version(page.version)?;
        Ok((*page, selection))
    }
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

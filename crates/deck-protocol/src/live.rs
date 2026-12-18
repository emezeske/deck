//! Reconnectable, read-mostly views of a detached agent. A cursor describes
//! observed events, never permission to retry an unacknowledged action.
use crate::{
    SurfaceId,
    control::{Command, Link, Reply},
};
use anyhow::{bail, ensure};
use serde::{Deserialize, Serialize};

mod driver;
pub use driver::Driver;
#[cfg(test)]
mod tests;

pub const VERSION: u16 = 1;
pub const MAX_DRAFT: usize = 128 * 1024;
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
    pub launch: Launch,
    pub sequence: u64,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub revision: u64,
    pub text: String,
}

/// Keep each provider's decisions distinct even when their buttons look alike.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Question {
    ClaudeTool { name: String, description: String },
    CodexCommand { command: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    ClaudeAllowOnce,
    ClaudeDeny,
    CodexAccept,
    CodexDecline,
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
    Text { item: String, delta: String },
    ClaudeTask { task: String, status: String },
    CodexPlan { turn: String, plan: String },
    Requested(Question),
    Resolved { ticket: u64, outcome: Outcome },
    DraftChanged,
    Unsupported(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub sequence: u64,
    pub event: Event,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    pub version: u16,
    pub launch: Launch,
    pub entries: Vec<Entry>,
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
}

impl Link {
    /// The caller owns both reconnect and ambiguous-result handling.
    pub fn live(&mut self, surface: SurfaceId, action: Action) -> anyhow::Result<Page> {
        let request = Box::new(Request {
            version: VERSION,
            action,
        });
        let Reply::Live(page) = self.call(Command::Live { surface, request })? else {
            bail!("expected a conversation update");
        };
        check_version(page.version)?;
        Ok(*page)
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

    fn apply(&mut self, page: Page) -> bool {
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
        let excess = self.entries.len().saturating_sub(PAGE);
        self.entries.drain(..excess);
        self.cursor = Some(Cursor {
            launch: page.launch,
            sequence,
        });
        true
    }
}

//! Endpoints are object ids, never user-authored revision expressions.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// May return a read-only file list with an empty revision on large checkouts.
    Overview,
    Status,
    History(u32),
    Worktree,
    Commit(String),
    Compare {
        base: Option<String>,
        head: String,
    },
    Diff {
        range: Range,
        path: String,
        original: Option<String>,
        context: u16,
    },
    Apply {
        revision: String,
        change: Change,
    },
    OpenDiff {
        range: Range,
        path: String,
        original: Option<String>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Range {
    Since(String),
    Work,
    Index,
    Untracked,
    Trees { base: Option<String>, head: String },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    Stage(String),
    Unstage(String),
    Commit {
        all: bool,
        message: String,
    },
    Switch {
        branch: String,
        remote: bool,
    },
    Pull,
    Push,
    Sync,
    StageAll,
    /// None restores only tracked, unstaged changes. Deleting an untracked
    /// file always requires a separate, explicit path.
    Discard(Option<String>),
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum View {
    Status(Box<Status>),
    History(Vec<Commit>),
    Commit(Commit),
    Comparison(Vec<File>),
    Worktree {
        base: String,
        files: Vec<File>,
    },
    Diff(String),
    Editor(crate::SurfaceId),
    Updated {
        message: String,
        /// The exact state observed after fetching a divergent branch.
        diverged: Option<String>,
    },
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub secondary: bool,
    pub root: String,
    pub revision: String,
    pub branch: String,
    pub head: Option<String>,
    pub upstream: Option<String>,
    /// The actual remote and full destination ref from the tracking configuration.
    pub tracking: Option<(String, String)>,
    pub upstream_id: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub branches: Vec<String>,
    pub remotes: Vec<String>,
    pub files: Vec<File>,
    /// Small local worktree patches, valid only until the next change event.
    pub patches: std::collections::BTreeMap<String, String>,
    pub modules: Vec<Module>,
    pub unsaved: Vec<String>,
    pub operation: Option<String>,
    pub watch_error: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    pub path: String,
    pub original: Option<String>,
    pub index: char,
    pub work: char,
    pub conflict: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Module {
    pub path: String,
    pub recorded: String,
    pub checked_out: Option<String>,
    pub branch: Option<String>,
    pub dirty: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub id: String,
    pub parents: Vec<String>,
    pub graph: String,
    pub author: String,
    pub time: i64,
    pub message: String,
    pub refs: String,
}

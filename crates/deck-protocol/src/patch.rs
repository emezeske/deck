//! A patch carries a checked binary Git diff. Its ID covers the metadata
//! too, so changing scope or baseline cannot reuse a delivery receipt.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Patch {
    pub project: String,
    pub worktree: String,
    pub head: String,
    pub since: Option<String>,
    pub scope: Vec<String>,
    pub paths: Vec<String>,
    /// Changed paths whose preimage depends on work at the mark.
    pub prerequisites: Vec<(String, Option<String>)>,
    pub diff: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Mark {
        name: String,
    },
    Create {
        since: Option<String>,
        scope: Vec<String>,
    },
    Load {
        id: String,
    },
    Deliver {
        id: String,
        patch: Patch,
        reverse: bool,
        dry_run: bool,
    },
}

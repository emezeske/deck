//! Search is a bounded, on-demand request to each owning host. Keys are
//! host-local. Only a host can turn one into a native agent launch.
use crate::{SurfaceIcon, SurfaceId};
use serde::{Deserialize, Serialize};

pub const PAGE: usize = 30;
/// A synthetic row in scrollback only. Its ID is the first indexed Tool
/// in the run. Short chat exchanges retain their original records
/// instead so older sessions can show the CLI's delivery receipt.
pub const ACTIVITY: &str = "Archived activity";
pub const ACTIVITY_PAGE: usize = 12;

/// Reserved history scope outside the project UUID namespace. Matches
/// sessions without a registered checkout. An absent filter matches all.
pub const GENERAL: &str = "@general";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub text: String,
    pub project: Option<String>,
    pub agent: Option<SurfaceIcon>,
    pub state: Filter,
    pub tools: bool,
    pub offset: usize,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Filter {
    #[default]
    All,
    Open,
    Archived,
    RecentlyClosed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub key: String,
    pub title: String,
    pub directory: String,
    pub project: Option<String>,
    pub icon: SurfaceIcon,
    pub updated: u64,
    pub open: Option<SurfaceId>,
    pub imported: bool,
    pub available: bool,
    pub excerpt: String,
    pub hit: i64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Results {
    pub rows: Vec<Summary>,
    pub more: bool,
    pub indexing: bool,
    pub errors: usize,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub role: String,
    pub text: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    pub messages: Vec<Message>,
    pub earlier: bool,
    pub later: bool,
    pub parent: Option<String>,
    pub children: Vec<String>,
    pub summary: Summary,
    /// For a sub-agent that is running now, the seconds since it started.
    pub working: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Startup {
    /// The source conversation, which is the parent for a new fork.
    pub key: String,
    pub fork: bool,
    pub bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Search(Query),
    Read {
        key: String,
        from: i64,
        backwards: bool,
        tools: bool,
    },
    Launch {
        key: String,
        fork: bool,
        directory: Option<String>,
    },
    Fork(SurfaceId),
    ForkInto {
        surface: SurfaceId,
        project: String,
    },
    Scrollback {
        key: String,
    },
    /// Forward includes `from`; backward excludes it. The extra record
    /// indicates another page without crossing a conversation boundary.
    Activity {
        key: String,
        from: i64,
        backwards: bool,
    },
    /// Resolve the saved conversation before the native driver is ready.
    Startup(SurfaceId),
    /// Dialogue and compact activity strictly before an indexed message.
    Earlier {
        key: String,
        before: i64,
    },
    /// Exclusive archive cursor. A long run of tools returns a summary
    /// and the next dialogue record, or a terminal summary alone.
    Adjacent {
        key: String,
        cursor: i64,
        backwards: bool,
    },
    /// A sub-agent's latest turns, read from its transcript. `parent` is
    /// the conversation's key; `agent` is the ID in its live status.
    Subagent {
        parent: String,
        agent: String,
    },
}

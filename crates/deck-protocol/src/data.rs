//! Files agents make beside a project's source. The folder says when they
//! can go, and an `ABOUT.md` in each says what they are.
use crate::SurfaceId;
use anyhow::{bail, ensure};
use serde::{Deserialize, Serialize};

/// Sessions outside any project keep their files under this name.
pub const GENERAL: &str = crate::paths::GENERAL_LABEL;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Kind {
    Task,
    Cache,
    Keep,
    /// Deck deletes what is left untouched here.
    Scratch,
    /// Deck points uv here.
    UvCache,
}

impl Kind {
    /// Those whose contents are folders with an `ABOUT.md`.
    pub const NAMED: [Self; 3] = [Self::Task, Self::Cache, Self::Keep];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Cache => "cache",
            Self::Keep => "keep",
            Self::Scratch => "scratch",
            Self::UvCache => "uv-cache",
        }
    }

    /// Cache and keep outlive a checkout, so all of a project's share them.
    #[must_use]
    pub fn shared(self) -> bool {
        matches!(self, Self::Cache | Self::Keep)
    }
}

impl std::str::FromStr for Kind {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> anyhow::Result<Self> {
        ensure!(
            text != Self::Scratch.name(),
            "write to .agent-data/scratch directly, it needs no ABOUT.md"
        );
        match Self::NAMED.into_iter().find(|kind| kind.name() == text) {
            Some(kind) => Ok(kind),
            None => bail!("expected task, cache or keep"),
        }
    }
}

/// A folder named by another's `Needs` line: `task/NAME`, `cache/NAME` or
/// `keep/NAME`, after `PROJECT:` when it belongs to another project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub project: Option<String>,
    pub folder: Kind,
    pub name: String,
}

impl std::str::FromStr for Reference {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> anyhow::Result<Self> {
        let (project, path) = match text.split_once(':') {
            Some((project, path)) => (Some(project), path),
            None => (None, text),
        };
        let Some((folder, name)) = path.split_once('/') else {
            bail!("expected FOLDER/NAME, such as keep/recordings, instead of {text}")
        };
        ensure!(
            crate::control::valid_name(name) && project.is_none_or(crate::control::valid_name),
            "invalid folder name in {text}"
        );
        Ok(Self {
            project: project.map(str::to_owned),
            folder: folder.parse()?,
            name: name.to_owned(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Local only. Makes a folder with its `ABOUT.md` and replies its path as
    /// `Text`.
    Create {
        /// A checkout's project ID, or None outside any project.
        project: Option<String>,
        session: Option<SurfaceId>,
        folder: Kind,
        name: String,
        about: String,
        remake: Option<String>,
        needs: Vec<String>,
    },
    /// Replies `Data`: this machine's folders, of one project (by its name
    /// without a task) or of all.
    List { project: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The checkout's name, or the project's for a shared folder.
    pub project: String,
    pub folder: Kind,
    /// None for all of scratch or of the uv cache.
    pub name: Option<String>,
    pub path: String,
    pub bytes: u64,
    /// Whether everything in it was counted. If not, `bytes` is a minimum.
    pub complete: bool,
    pub about: Option<String>,
    pub needs: Vec<String>,
    /// Worked out from the other folders' `Needs`.
    pub needed_by: Vec<String>,
    pub problems: Vec<String>,
}

//! Agent CLI updates on one machine, and the sessions still running an
//! older CLI or an older Deck session process. Each host answers for itself.
use crate::{SurfaceId, live::Provider};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Read,
    /// Look for new releases now instead of at the next scheduled check.
    Check,
    /// Update every outdated CLI, then restart outdated sessions, each as
    /// soon as it is idle.
    Update,
    /// Stop restarting sessions. A CLI update in progress still finishes.
    Cancel,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// Only the CLIs installed on this machine.
    pub tools: Vec<Tool>,
    pub sessions: Vec<Outdated>,
    pub stage: Stage,
    /// Sessions restarted since the last [`Request::Update`].
    pub restarted: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    #[default]
    Idle,
    Checking,
    Updating,
    /// Waiting for outdated sessions to become idle, restarting each.
    Restarting,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub provider: Provider,
    pub installed: Option<String>,
    /// The newest release, when the last check found one.
    pub latest: Option<String>,
    pub error: Option<String>,
}

impl Tool {
    #[must_use]
    pub fn outdated(&self) -> bool {
        match (&self.installed, &self.latest) {
            (Some(installed), Some(latest)) => newer(latest, installed),
            _ => false,
        }
    }
}

/// A session whose process started before the installed CLI or Deck.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outdated {
    pub id: SurfaceId,
    pub title: String,
    pub provider: Provider,
    /// Unknown for a session from before Deck recorded it.
    pub version: Option<String>,
    /// Why it can't restart yet; `None` when it can.
    pub hold: Option<Hold>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Hold {
    Working,
    Question,
    /// A sub-agent, background command or scheduled wakeup would be lost.
    Background,
    /// Its process is too old to say whether it runs anything in the
    /// background, so only a person can decide.
    Unknown,
    Failed(String),
}

impl Hold {
    /// Whether waiting can clear it.
    #[must_use]
    pub fn temporary(&self) -> bool {
        matches!(self, Self::Working | Self::Question | Self::Background)
    }
}

/// The dotted number at the start of a version, such as `[2, 1, 354]`.
#[must_use]
pub fn number(version: &str) -> Option<Vec<u64>> {
    let digits = version
        .split(|c: char| c != '.' && !c.is_ascii_digit())
        .next()?;
    let parts = digits
        .split('.')
        .map(str::parse)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    (parts.len() >= 2).then_some(parts)
}

/// Whether `version` is a later release than `than`. Unreadable versions
/// never compare as newer, so they can't cause an endless update.
#[must_use]
pub fn newer(version: &str, than: &str) -> bool {
    match (number(version), number(than)) {
        (Some(version), Some(than)) => version > than,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number_and_unreadable_ones_are_never_newer() {
        assert!(newer("2.1.1000", "2.1.354 (Claude Code)"));
        assert!(!newer("2.1.354", "2.1.354"));
        assert!(!newer("0.178.0", "0.179.0"));
        assert!(newer("1.0", "0.179.0-alpha.1"));
        for bad in ["", "latest", "2", "2..1", "v2.1.3"] {
            assert!(!newer(bad, "0.0.1") && !newer("9.9.9", bad), "{bad}");
        }
    }
}

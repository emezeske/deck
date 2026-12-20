//! What the host saves so that it comes back as it was after a restart, a
//! crash or a reboot: every surface not closed from a client, and each
//! terminal's recent output or editor's recovery checkpoint.
//!
//! A surface whose program exits stays saved until a client closes its tab.
//! When a machine shuts down, its processes end in no particular order, so a
//! host that dropped a surface when its program ended could lose every
//! surface on the way down.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use deck_protocol::{SurfaceId, SurfaceKind, paths};
use serde::{Deserialize, Serialize};

/// The terminal output kept for restoring: the last lines, enough to see
/// what was happening, and small enough to write every few seconds.
pub(crate) const SAVED_LINES: usize = 2000;

#[derive(Serialize, Deserialize, Default, Debug, PartialEq)]
pub(crate) struct SavedState {
    /// Never reused, so a client's saved layout cannot attach a tab to a
    /// different surface after a restart.
    pub(crate) next_surface: u64,
    pub(crate) surfaces: Vec<SavedSurface>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct SavedSurface {
    pub(crate) id: SurfaceId,
    pub(crate) kind: SurfaceKind,
    pub(crate) directory: String,
    /// Absence means this record predates project windows.
    #[serde(default)]
    pub(crate) scope: Option<Scope>,
    pub(crate) title: String,
    /// The agent session the surface runs, which a restart resumes. Saved
    /// as `claude_session` before Codex was supported.
    #[serde(default, alias = "claude_session")]
    pub(crate) agent_session: Option<String>,
    /// Native key of the conversation this branch came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) forked_from: Option<String>,
    #[serde(default)]
    pub(crate) resumed: bool,
    /// Absent in older state. Only those older unlinked tabs may look
    /// for their session by folder and time alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_link: Option<CodexLink>,
    /// When the surface opened or was last restored, in Unix seconds: the
    /// earliest a Codex session it started can have begun.
    #[serde(default)]
    pub(crate) opened_at: u64,
    /// A manual name or the name copied when forking into another checkout.
    #[serde(default)]
    pub(crate) custom_title: Option<String>,
    /// When its program exited, in Unix seconds, or `None` while it runs:
    /// the latest a Codex session it started can have begun. Without it, a
    /// Codex tab that had exited would claim the next session another tab
    /// started in its folder. Cleared when the surface starts again.
    #[serde(default)]
    pub(crate) ended_at: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) enum Scope {
    General,
    Project(String),
}

impl SavedSurface {
    pub(crate) fn display_title(&self, live: String) -> String {
        if let Some(custom) = &self.custom_title {
            custom.clone()
        } else if self.kind.native() && live.is_empty() {
            self.title.clone()
        } else {
            live
        }
    }

    pub(crate) fn project(&self) -> Option<String> {
        match &self.scope {
            Some(Scope::Project(id)) => Some(id.clone()),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) enum CodexLink {
    Waiting,
    Prefix(String),
}

fn state_path(folder: &Path) -> PathBuf {
    folder.join("state.json")
}

fn output_path(folder: &Path, surface: SurfaceId) -> PathBuf {
    folder.join("output").join(format!("{}.txt", surface.0))
}

/// The state saved in `folder` (the host state folder), or an empty one on
/// first start.
pub(crate) fn load(folder: &Path) -> anyhow::Result<SavedState> {
    let path = state_path(folder);
    match std::fs::read_to_string(&path) {
        Ok(json) => {
            let saved: SavedState = serde_json::from_str(&json)
                .with_context(|| format!("parsing {}", path.display()))?;
            let mut ids = std::collections::BTreeSet::new();
            for surface in &saved.surfaces {
                if surface.id.0 == 0
                    || surface.id.0 >= saved.next_surface
                    || !ids.insert(surface.id)
                {
                    anyhow::bail!(
                        "invalid or repeated surface number {} in {}",
                        surface.id.0,
                        path.display()
                    );
                }
            }
            Ok(saved)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SavedState::default()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

pub(crate) fn save(folder: &Path, state: &SavedState) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(state).context("encoding the host's state")?;
    paths::write_atomically(&state_path(folder), &json)
}

pub(crate) fn save_output(folder: &Path, surface: SurfaceId, text: &str) -> anyhow::Result<()> {
    paths::write_atomically(&output_path(folder, surface), text.as_bytes())
}

pub(crate) fn save_checkpoint(folder: &Path, surface: SurfaceId, text: &str) -> anyhow::Result<()> {
    paths::write_atomically_once(&output_path(folder, surface), text.as_bytes())
}

/// A terminal's saved output or an editor's checkpoint, if any.
pub(crate) fn load_output(folder: &Path, surface: SurfaceId) -> anyhow::Result<Option<String>> {
    let path = output_path(folder, surface);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

pub(crate) fn remove_output(folder: &Path, surface: SurfaceId) -> anyhow::Result<()> {
    let path = output_path(folder, surface);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_state_cannot_reuse_surface_ids() {
        let folder = tempfile::tempdir().unwrap();
        let surface = serde_json::json!({"id": 2, "kind": "Neovim", "directory": ".", "title": ""});
        for (next, surfaces) in [(2, vec![&surface]), (3, vec![&surface, &surface])] {
            let saved = serde_json::json!({"next_surface": next, "surfaces": surfaces});
            std::fs::write(state_path(folder.path()), saved.to_string()).unwrap();
            assert!(load(folder.path()).is_err());
        }
    }
}

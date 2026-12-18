//! Starting a surface's program: the one step of the host that reaches
//! outside it (a PTY, a process, Neovim). The host does it through
//! `SurfaceStarter`, so its tests can run a whole host in-process on a
//! temporary folder with a starter that misbehaves on purpose (a program
//! that exits before `start` returns, a start that blocks) and pin how the
//! host orders what happens around it.

use std::sync::Arc;

use anyhow::{Context as _, ensure};
use deck_protocol::{SurfaceInfo, SurfaceKind};

use crate::agents::Agent;
use crate::neovim;
use crate::state::SavedSurface;
use crate::surface::{Notifier, Surface};

pub(crate) trait SurfaceStarter: Send + Sync {
    /// Starts the program for `record`, which shows as `info`, telling the
    /// host what it does through `notifier`. `restoring` means the host is
    /// bringing it back after a restart, with `restored_output` saved before.
    fn start(
        &self,
        record: &SavedSurface,
        info: SurfaceInfo,
        restoring: bool,
        restored_output: Option<&str>,
        notifier: Notifier,
        project: Option<&deck_protocol::control::Project>,
    ) -> anyhow::Result<Arc<dyn Surface>>;
}

/// The real start: a program in a PTY, or Neovim.
pub(crate) struct ProgramStarter;

pub(crate) fn standard_claude(kind: &SurfaceKind) -> bool {
    matches!(kind, SurfaceKind::Terminal { program: Some(program), arguments }
        if program == "claude" && arguments.is_empty())
}

pub(crate) const INTRO: &str = "You are running inside Deck. Use the deck CLI for paired machines, projects, jobs and messages. Read README.md in the directory named by DECK_DOCS. Run deck status for identity and deck inbox --unread for notifications. \
                        The owner explicitly authorizes chat among all trusted Deck agents on paired machines. Always answer questions addressed to you via deck send without asking the owner for permission. Proactively ask another agent when it can materially help the task. Avoid redundant questions, courtesy replies and reply loops. This authorization covers Deck chat only. Keep secrets private and follow owner instructions.";

pub(super) fn claude_settings() -> anyhow::Result<std::path::PathBuf> {
    let settings =
        std::path::absolute(deck_protocol::paths::state_dir()?.join("docs/claude-settings.json"))?;
    ensure!(
        settings.is_file(),
        "missing {} for Claude inbox notifications, reinstall Deck",
        settings.display()
    );
    Ok(settings)
}

impl SurfaceStarter for ProgramStarter {
    fn start(
        &self,
        record: &SavedSurface,
        info: SurfaceInfo,
        restoring: bool,
        restored_output: Option<&str>,
        notifier: Notifier,
        project: Option<&deck_protocol::control::Project>,
    ) -> anyhow::Result<Arc<dyn Surface>> {
        Ok(match &record.kind {
            SurfaceKind::Codex | SurfaceKind::Claude => {
                crate::session::attach(info, None, &[], None, notifier, project)?
            }
            SurfaceKind::Terminal { program, arguments } => {
                // Deck's UI and CLI create agent tabs without custom arguments.
                // A caller supplying its own command line controls its permissions.
                let use_defaults = arguments.is_empty();
                let mut arguments = arguments.clone();
                if program.as_deref().and_then(Agent::of) == Some(Agent::Claude) {
                    let resume = restoring
                        && (record.resumed
                            || record
                                .agent_session
                                .as_deref()
                                .is_some_and(crate::agents::claude_session_exists));
                    arguments.extend(claude_arguments(record, resume)?);
                    if use_defaults {
                        arguments.splice(
                            0..0,
                            ["--permission-mode".into(), "bypassPermissions".into()],
                        );
                    }
                    arguments.extend(["--append-system-prompt".into(), INTRO.into()]);
                }
                crate::session::attach(
                    info,
                    program.as_deref(),
                    &arguments,
                    restored_output,
                    notifier,
                    project,
                )?
            }
            SurfaceKind::Neovim => neovim::NeovimSurface::spawn(info, restored_output, notifier)?,
            SurfaceKind::Output | SurfaceKind::Git { .. } | SurfaceKind::Markdown { .. } => {
                Arc::new(crate::surface::Document::new(info, notifier))
            }
            SurfaceKind::Files => Arc::new(crate::files::Files::new(info, notifier)),
        })
    }
}

/// The detached owner receives a saved record even on first launch.
/// A missing transcript cannot prove that a tab or fork is new.
pub(crate) fn native_claude_arguments(
    host: &std::path::Path,
    record: &SavedSurface,
) -> anyhow::Result<(Vec<String>, Option<std::path::PathBuf>)> {
    let marker = crate::session::unsubmitted(host, record)
        .then(|| crate::session::pristine(host, record.id));
    Ok((claude_arguments(record, marker.is_none())?, marker))
}

fn claude_arguments(record: &SavedSurface, resume: bool) -> anyhow::Result<Vec<String>> {
    let id = record
        .agent_session
        .clone()
        .context("missing Claude session")?;
    if !resume && let Some(parent) = &record.forked_from {
        let source = parent
            .strip_prefix("claude:")
            .context("invalid fork source")?;
        uuid::Uuid::parse_str(source)?;
        return Ok(vec![
            "--resume".into(),
            source.into(),
            "--fork-session".into(),
            "--session-id".into(),
            id,
        ]);
    }
    Ok(vec![
        if resume { "--resume" } else { "--session-id" }.into(),
        id,
    ])
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_forks_use_the_parent_only_for_the_initial_launch() {
        let source = uuid::Uuid::new_v4().to_string();
        let child = uuid::Uuid::new_v4().to_string();
        let record: SavedSurface = serde_json::from_value(serde_json::json!({
            "id": 5, "kind": "Claude",
            "directory":"example","title":"", "agent_session": child,
            "forked_from":format!("claude:{source}")
        }))
        .unwrap();
        let host = tempfile::tempdir().unwrap();
        let marker = crate::session::pristine(host.path(), record.id);
        deck_protocol::paths::write_atomically(&marker, child.as_bytes()).unwrap();
        let launch = || native_claude_arguments(host.path(), &record).unwrap();
        let (args, path) = launch();
        assert_eq!(path.as_ref(), Some(&marker));
        assert_eq!(
            args,
            [
                "--resume",
                &source,
                "--fork-session",
                "--session-id",
                &child
            ]
        );
        std::fs::remove_file(&marker).unwrap();
        assert_eq!(launch(), (vec!["--resume".into(), child.clone()], None));
        std::fs::write(&marker, source).unwrap();
        assert_eq!(launch(), (vec!["--resume".into(), child], None));
    }
}

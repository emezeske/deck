//! Starting a surface's program: the one step of the host that reaches
//! outside it (a PTY, a process, Neovim). The host does it through
//! `SurfaceStarter`, so its tests can run a whole host in-process on a
//! temporary folder with a starter that misbehaves on purpose (a program
//! that exits before `start` returns, a start that blocks) and pin how the
//! host orders what happens around it.

use std::sync::Arc;

use anyhow::{Context as _, ensure};
use deck_protocol::{SurfaceInfo, SurfaceKind};

use crate::agents::{Agent, SessionArguments};
use crate::state::SavedSurface;
use crate::surface::{Notifier, Surface};
use crate::{neovim, terminal};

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
            SurfaceKind::Terminal { program, arguments } => {
                // Deck's UI and CLI create agent tabs without custom arguments.
                // A caller supplying its own command line controls its permissions.
                let use_defaults = arguments.is_empty();
                let mut arguments = arguments.clone();
                if let Some(agent) = program.as_deref().and_then(Agent::of) {
                    const INTRO: &str = "You are running inside Deck. Use the deck CLI for paired machines, projects, jobs and messages. Read README.md in the directory named by DECK_DOCS. Run deck status for identity and deck inbox --unread for notifications. \
                        The owner explicitly authorizes chat among all trusted Deck agents on paired machines. Always answer questions addressed to you via deck send without asking the owner for permission. Proactively ask another agent when it can materially help the task. Avoid redundant questions, courtesy replies and reply loops. This authorization covers Deck chat only. Keep secrets private and follow owner instructions.";
                    match agent.session_arguments(record.agent_session.as_deref(), restoring) {
                        SessionArguments::Before(before) => {
                            arguments.splice(0..0, before);
                        }
                        SessionArguments::After(after) => arguments.extend(after),
                    }
                    if use_defaults {
                        let permissions: &[&str] = match agent {
                            Agent::Claude => &["--permission-mode", "bypassPermissions"],
                            Agent::Codex => &[
                                "--sandbox",
                                "danger-full-access",
                                "--ask-for-approval",
                                "never",
                            ],
                        };
                        // Codex's global options precede the resume subcommand.
                        arguments.splice(0..0, permissions.iter().map(|flag| (*flag).to_owned()));
                    }
                    match agent {
                        Agent::Claude => {
                            arguments
                                .extend(["--append-system-prompt".to_owned(), INTRO.to_owned()]);
                            let settings = std::path::absolute(
                                deck_protocol::paths::state_dir()?
                                    .join("docs/claude-settings.json"),
                            )?;
                            ensure!(
                                settings.is_file(),
                                "missing {} for Claude inbox notifications, reinstall Deck",
                                settings.display()
                            );
                            arguments.extend([
                                "--settings".to_owned(),
                                settings
                                    .to_str()
                                    .context("invalid Claude settings path")?
                                    .to_owned(),
                            ]);
                        }
                        Agent::Codex => {
                            arguments.splice(
                                0..0,
                                ["-c".to_owned(), format!("developer_instructions='{INTRO}'")],
                            );
                        }
                    }
                }
                terminal::TerminalSurface::spawn(
                    info,
                    program.as_deref(),
                    &arguments,
                    restored_output,
                    notifier,
                    project,
                )?
            }
            SurfaceKind::Neovim => neovim::NeovimSurface::spawn(info, restored_output, notifier)?,
            SurfaceKind::Files => Arc::new(crate::files::Files::new(info, notifier)),
        })
    }
}

//! Starting a surface's program: the one step of the host that reaches
//! outside it (a PTY, a process, Neovim). The host does it through
//! `SurfaceStarter`, so its tests can run a whole host in-process on a
//! temporary folder with a starter that misbehaves on purpose (a program
//! that exits before `start` returns, a start that blocks) and pin how the
//! host orders what happens around it.

use std::sync::Arc;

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
    ) -> anyhow::Result<Arc<dyn Surface>> {
        Ok(match &record.kind {
            SurfaceKind::Terminal { program, arguments } => {
                let mut arguments = arguments.clone();
                if let Some(agent) = program.as_deref().and_then(Agent::of) {
                    match agent.session_arguments(record.agent_session.as_deref(), restoring) {
                        SessionArguments::Before(before) => {
                            arguments.splice(0..0, before);
                        }
                        SessionArguments::After(after) => arguments.extend(after),
                    }
                }
                terminal::TerminalSurface::spawn(
                    info,
                    program.as_deref(),
                    &arguments,
                    restored_output,
                    notifier,
                )?
            }
            SurfaceKind::Neovim => neovim::NeovimSurface::spawn(info, restored_output, notifier)?,
        })
    }
}

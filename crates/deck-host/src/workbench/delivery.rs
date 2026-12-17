//! The vendor queue gets a fixed notice, never another agent's text as
//! an owner instruction. An accepted notice is not a read receipt.
use super::{jobs::capture, lock};
use crate::{Agent, Host, agent_of};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

fn queue(thread: &str) -> anyhow::Result<()> {
    let (executable, args) = crate::terminal::resolve_program("codex");
    let mut command = Command::new(executable);
    command.args(args).args(["queue","--thread",thread,"--message",
        "Deck has new collaborator messages. Run deck inbox --unread and acknowledge messages you have handled."]);
    capture(&mut command, 10)?;
    Ok(())
}

fn deliver(host: &Host) {
    let sessions: Vec<_> = host
        .lock_saved()
        .surfaces
        .iter()
        .filter_map(|session| {
            let thread = session.agent_session.as_ref()?;
            (agent_of(&session.kind) == Some(Agent::Codex) && uuid::Uuid::parse_str(thread).is_ok())
                .then(|| (session.id, thread.clone()))
        })
        .collect();
    for (id, thread) in sessions {
        if host.surface(id).is_err()
            || lock(&host.work.waiting).contains_key(&id)
            || lock(&host.work.activity)
                .get(&id)
                .is_some_and(|s| s == "approval")
        {
            continue;
        }
        let recipient = format!("{}/{}", host.work.key, id.0);
        let ids = lock(&host.work.chat).notices(&recipient);
        if ids.is_empty() {
            continue;
        }
        match queue(&thread) {
            Ok(()) => {
                if let Err(error) = lock(&host.work.chat).notified(&recipient, &ids) {
                    tracing::error!(%error,"recording queued notification");
                }
            }
            Err(error) => {
                tracing::warn!(%error,"Codex did not accept the notice, messages remain unread");
            }
        }
    }
}

pub(super) fn start(host: &Arc<Host>) -> anyhow::Result<()> {
    let host = host.clone();
    std::thread::Builder::new()
        .name("agent-notices".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(4));
                deliver(&host);
            }
        })?;
    Ok(())
}

//! The vendor queue gets a fixed notice, never another agent's text as
//! an owner instruction. An accepted notice is not a read receipt.
use super::{Workbench, jobs::capture, lock};
use crate::{Agent, Host, agent_of};
use deck_protocol::{SurfaceId, paths};
use std::io::Write as _;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

fn queue(
    host: &Host,
    id: SurfaceId,
    thread: &str,
    native: bool,
    ids: &[String],
) -> anyhow::Result<bool> {
    if native {
        use deck_protocol::live::{Action, AgentAction, Request, VERSION};
        let surface = host.surface(id)?;
        let call = |action| {
            surface.program.live(
                thread.into(),
                Box::new(Request {
                    version: VERSION,
                    action,
                }),
            )
        };
        let page = call(Action::Read { after: None })?;
        let Some(state) = page.state else {
            return Ok(false);
        };
        let Some(status) = state.agent else {
            return Ok(false);
        };
        // The session survives a forwarding host restart. Reconcile its
        // acknowledgement before considering another wake for this page.
        let digest = *blake3::hash(&serde_json::to_vec(ids)?).as_bytes();
        if status.inbox_ack == Some(digest) {
            return Ok(true);
        }
        if status.turn.is_some()
            || status.submitting
            || status.failure.is_some()
            || !state.pending.is_empty()
        {
            return Ok(false);
        }
        let choice = lock(&host.work.selections).get(&id).cloned();
        // The first viewer poll can race the owner's acknowledgement.
        let directory = host.directory();
        lock(&host.work.chat).remember_notice(&digest, ids, &directory)?;
        let _delivery = lock(&surface.deliveries);
        call(Action::Control {
            launch: page.launch,
            revision: status.revision,
            command: AgentAction::Inbox(digest, choice),
        })?;
        return Ok(false);
    }
    let (executable, args) = crate::terminal::resolve_program("codex");
    let mut command = Command::new(executable);
    command.args(args).args([
        "queue",
        "--thread",
        thread,
        "--message",
        deck_protocol::control::INBOX_NOTICE,
    ]);
    capture(&mut command, 10)?;
    Ok(true)
}

pub(super) fn available(work: &Workbench, id: SurfaceId) -> bool {
    lock(&work.activity)
        .get(&id)
        .is_none_or(|state| !matches!(state.as_str(), "approval" | "failed"))
        && !lock(&work.waiting).contains_key(&id)
}

fn signal_claude(host: &Host) {
    let sessions: Vec<_> = host
        .lock_saved()
        .surfaces
        .iter()
        .filter(|session| !session.kind.native() && agent_of(&session.kind) == Some(Agent::Claude))
        .map(|session| session.id)
        .collect();
    for id in sessions {
        let recipient = format!("{}/{}", host.work.key, id.0);
        if host.surface(id).is_err()
            || !available(&host.work, id)
            || !lock(&host.work.chat).claude_pending(&recipient)
        {
            continue;
        }
        // Keep the watched inode. SessionStart creates the file, and a
        // repeated write recovers a signal sent before the watcher was ready.
        let path = paths::claude_signal(&host.folder, id);
        let result = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|mut file| file.write_all(uuid::Uuid::new_v4().as_bytes()));
        if let Err(error) = result
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, session = id.0, "signalling Claude");
        }
    }
}

fn deliver(host: &Host) {
    let sessions: Vec<_> = host
        .lock_saved()
        .surfaces
        .iter()
        .filter_map(|session| {
            let thread = session.agent_session.as_ref()?;
            ((session.kind.native() || agent_of(&session.kind) == Some(Agent::Codex))
                && uuid::Uuid::parse_str(thread).is_ok())
            .then(|| (session.id, thread.clone(), session.kind.native()))
        })
        .collect();
    for (id, thread, native) in sessions {
        if host.surface(id).is_err() || !available(&host.work, id) {
            continue;
        }
        let recipient = format!("{}/{}", host.work.key, id.0);
        let ids = lock(&host.work.chat).notices(&recipient);
        if ids.is_empty() {
            continue;
        }
        match queue(host, id, &thread, native, &ids) {
            Ok(false) => {}
            Ok(true) => {
                if let Err(error) = lock(&host.work.chat).notified(&recipient, &ids) {
                    tracing::error!(%error,"recording queued notification");
                }
            }
            Err(error) => {
                tracing::warn!(%error,"agent did not accept the notice, messages remain unread");
            }
        }
    }
}

pub(super) fn start(host: &Arc<Host>) -> anyhow::Result<()> {
    // A slow Codex queue command must not hold up the file watcher.
    let claude = host.clone();
    std::thread::Builder::new()
        .name("claude-notices".into())
        .spawn(move || {
            loop {
                signal_claude(&claude);
                drop(
                    claude
                        .work
                        .messages
                        .wait_timeout(lock(&claude.work.chat), Duration::from_secs(3))
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
            }
        })?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{ExitsWhenTold, test_host};
    use deck_protocol::{
        SurfaceKind,
        control::{Command as C, Reply},
    };
    use std::fs;

    #[test]
    fn native_claude_wait_suppresses_only_the_notices_it_printed() {
        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(sender));
        let id = host
            .open(&SurfaceKind::Claude, folder.path().display().to_string())
            .unwrap();
        let recipient = format!("{}/{}", host.work.key, id.0);
        let send = || {
            let Reply::Messages(messages) = host
                .command(
                    None,
                    C::Send {
                        session: None,
                        to: format!("local/{}", id.0),
                        text: "mail".into(),
                    },
                )
                .unwrap()
            else {
                panic!("expected sent message")
            };
            messages[0].id()
        };
        let first = send();
        let Reply::Messages(page) = host
            .command(
                None,
                C::Await {
                    session: Some(id),
                    milliseconds: 1,
                },
            )
            .unwrap()
        else {
            panic!("expected inbox")
        };
        assert_eq!(page[0].id(), first);
        assert_eq!(
            lock(&host.work.chat).notices(&recipient),
            Vec::<String>::new()
        );
        let second = send();
        let claim = |displayed| {
            host.command(
                None,
                C::ClaimClaudeNotice {
                    session: id,
                    displayed,
                },
            )
        };
        assert!(claim(None).is_err());
        assert_eq!(claim(Some(vec![first])).unwrap(), Reply::ClaudeNotice(true));
        let chat = lock(&host.work.chat);
        assert_eq!(chat.notices(&recipient), [second]);
        assert_eq!(chat.inbox(&recipient, true, false, None).unwrap().len(), 2);
    }

    #[test]
    fn claude_retries_until_claimed_and_defers_to_approvals_and_explicit_waits() {
        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(sender));
        let id = host
            .open(
                &SurfaceKind::Terminal {
                    program: Some("./claude".to_owned()),
                    arguments: vec![],
                },
                folder.path().display().to_string(),
            )
            .unwrap();
        host.lock_saved().surfaces[0].kind = SurfaceKind::Terminal {
            program: Some("./claude".into()),
            arguments: Vec::new(),
        };
        host.lock_surfaces().clear();
        let owner = std::fs::File::create(folder.path().join("sessions/1/lock")).unwrap();
        owner.try_lock().unwrap();
        host.restore();
        let path = paths::claude_signal(folder.path(), id);
        let send = || {
            host.command(
                None,
                C::Send {
                    session: None,
                    to: format!("local/{}", id.0),
                    text: "private message".into(),
                },
            )
            .unwrap()
        };
        let activity = |state: &str| {
            host.command(
                None,
                C::Activity {
                    session: id,
                    state: state.to_owned(),
                },
            )
            .unwrap()
        };
        let claim = || {
            host.command(
                None,
                C::ClaimClaudeNotice {
                    session: id,
                    displayed: None,
                },
            )
            .unwrap()
        };
        send();
        signal_claude(&host);
        assert!(!path.exists());
        fs::write(&path, []).unwrap();
        activity("approval");
        signal_claude(&host);
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        assert_eq!(claim(), Reply::ClaudeNotice(false));
        activity("working");
        signal_claude(&host);
        let first = fs::read(&path).unwrap();
        assert_eq!(first.len(), 16);
        signal_claude(&host);
        let second = fs::read(&path).unwrap();
        assert_ne!(first, second);
        send();
        assert_eq!(claim(), Reply::ClaudeNotice(true));
        assert_eq!(claim(), Reply::ClaudeNotice(false));
        signal_claude(&host);
        assert_eq!(fs::read(&path).unwrap(), second);
        send();
        let Reply::Messages(messages) = host
            .command(
                None,
                C::Await {
                    session: Some(id),
                    milliseconds: 1,
                },
            )
            .unwrap()
        else {
            panic!("expected unread messages")
        };
        assert_eq!(messages.len(), 3);
        assert_eq!(claim(), Reply::ClaudeNotice(false));
        let received = || {
            host.command(
                None,
                C::ClaimClaudeNotice {
                    session: id,
                    displayed: Some(
                        messages
                            .iter()
                            .map(deck_protocol::control::Message::id)
                            .collect(),
                    ),
                },
            )
            .unwrap()
        };
        assert_eq!(received(), Reply::ClaudeNotice(true));
        assert_eq!(claim(), Reply::ClaudeNotice(false));
        send();
        assert_eq!(received(), Reply::ClaudeNotice(true));
        assert_eq!(claim(), Reply::ClaudeNotice(true));
        assert_eq!(claim(), Reply::ClaudeNotice(false));
        host.close(id).unwrap();
        assert!(!path.exists());
    }
}

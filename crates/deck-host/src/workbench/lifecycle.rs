//! Restart preserves the saved tab. Shutdown parks every tab for the
//! next login. Neither operation archives or removes a conversation.
use super::{Host, Workbench, lock, now, read, save};
use crate::{Agent, agent_of, session, state};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    HostMessage, SurfaceId, SurfaceKind,
    control::{Message, Reply, Shutdown, ShutdownStatus},
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[derive(Serialize, Deserialize)]
struct Continuation {
    conversation: String,
    before: Option<String>,
    bound: Option<String>,
    expires: u64,
    message: Message,
}

fn generation(folder: &std::path::Path, id: SurfaceId) -> anyhow::Result<String> {
    Ok(std::fs::read_to_string(
        folder
            .join("sessions")
            .join(id.0.to_string())
            .join("generation"),
    )?)
}

impl Workbench {
    pub(crate) fn allow_start(&self) -> anyhow::Result<()> {
        self.start_permit().map(drop)
    }

    // Hold this until the job is registered. Surface starts instead hold
    // the surface lock, which shutdown acquires before this lock.
    pub(super) fn start_permit(
        &self,
    ) -> anyhow::Result<std::sync::MutexGuard<'_, Option<ShutdownStatus>>> {
        let guard = lock(&self.shutdown);
        ensure!(!self.stopping.load(Ordering::Acquire), "Deck is stopping");
        ensure!(
            guard
                .as_ref()
                .is_none_or(|request| request.expires <= now()),
            "Shutdown pending"
        );
        Ok(guard)
    }
    fn notice(&self, id: SurfaceId, text: String) -> Message {
        Message {
            origin: format!("deck-{}", uuid::Uuid::new_v4()),
            sequence: 1,
            time: now(),
            sender: "Deck".into(),
            to: format!("{}/{}", self.key, id.0),
            text,
            mentions: Vec::new(),
            broadcast: Vec::new(),
        }
    }
}

/// `activity.json`: the launch it belongs to, the state and when it began.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Activity {
    Timed(String, String, Option<u64>),
    /// Saved by a host that did not record the time.
    Untimed(String, String),
}

impl Host {
    pub(super) fn job_permit(
        &self,
    ) -> anyhow::Result<std::sync::MutexGuard<'_, Option<ShutdownStatus>>> {
        let permit = self.work.start_permit()?;
        super::update::ensure_stable(self)?;
        Ok(permit)
    }

    // A failed attachment leaves an ended tab in the UI even though the
    // owner is still alive. Neither shutdown nor update can ignore it.
    pub(super) fn live_sessions(
        &self,
        surfaces: &std::collections::BTreeMap<SurfaceId, std::sync::Arc<crate::RunningSurface>>,
    ) -> anyhow::Result<Vec<(SurfaceId, String)>> {
        let mut owners = Vec::new();
        for record in &self.lock_saved().surfaces {
            if matches!(
                record.kind,
                SurfaceKind::Terminal { .. } | SurfaceKind::Codex | SurfaceKind::Claude
            ) && session::live(&self.folder, record.id)?
            {
                ensure!(
                    surfaces.contains_key(&record.id),
                    "terminal {} did not reattach, restart Deck to reconnect",
                    record.id.0
                );
                owners.push((record.id, generation(&self.folder, record.id)?));
            }
        }
        Ok(owners)
    }

    fn ticket_file(&self, id: SurfaceId) -> std::path::PathBuf {
        self.folder.join(format!("restart-{}.json", id.0))
    }

    pub(crate) fn discard_ticket(&self, id: SurfaceId) {
        if let Err(error) = std::fs::remove_file(self.ticket_file(id))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error,session=id.0,"removing continuation");
        }
    }

    pub(super) fn acknowledge(
        &self,
        session: Option<SurfaceId>,
        ids: Vec<String>,
    ) -> anyhow::Result<()> {
        let recipient = self.recipient(session)?;
        // Serialize ticket removal with a restart reusing the same tab id.
        let _surfaces = self.lock_surfaces();
        let mut chat = lock(&self.work.chat);
        let consumed = session.filter(|id| {
            chat.continuations
                .get(id)
                .is_some_and(|(_, message)| ids.contains(&message.id()))
        });
        chat.acknowledge(recipient, ids)?;
        if let Some(id) = consumed {
            chat.continuations.remove(&id);
            self.discard_ticket(id);
        }
        Ok(())
    }

    pub(crate) fn native_status(
        &self,
        id: SurfaceId,
        launch: &std::sync::Arc<()>,
        thread: &str,
        state: String,
    ) -> anyhow::Result<()> {
        let surfaces = self.lock_surfaces();
        if !surfaces
            .get(&id)
            .is_some_and(|surface| std::sync::Arc::ptr_eq(&surface.launch, launch))
        {
            return Ok(());
        }
        if state == "failed" && thread.is_empty() {
            // Startup failed. Preserve any ID saved for a resume.
            return self.record_activity(id, state);
        }
        ensure!(
            uuid::Uuid::parse_str(thread)?.to_string() == thread,
            "invalid native thread"
        );
        {
            let mut saved = self.lock_saved();
            let record = saved
                .surfaces
                .iter_mut()
                .find(|s| s.id == id)
                .context("session closed")?;
            ensure!(
                record.kind.native()
                    && record
                        .agent_session
                        .as_deref()
                        .is_none_or(|existing| existing == thread),
                "agent thread changed"
            );
            if record.agent_session.is_none() {
                record.agent_session = Some(thread.into());
                record.codex_link = None;
                if let Err(error) = state::save(&self.folder, &saved) {
                    if let Some(record) = saved.surfaces.iter_mut().find(|s| s.id == id) {
                        record.agent_session = None;
                    }
                    return Err(error);
                }
            }
        }
        self.record_activity(id, state)?;
        // It takes the surface lock itself.
        drop(surfaces);
        // Asks an agent that just went idle now, not at a viewer's next
        // request.
        self.check_commands();
        Ok(())
    }

    pub(super) fn activity(&self, id: SurfaceId, state: String) -> anyhow::Result<()> {
        let surfaces = self.lock_surfaces();
        ensure!(surfaces.contains_key(&id), "session not running");
        self.record_activity(id, state)
    }

    fn record_activity(&self, id: SurfaceId, state: String) -> anyhow::Result<()> {
        // An agent repeats its state while nothing changes.
        let changed = {
            let mut since = lock(&self.work.since);
            match since.get(&id) {
                Some((same, time)) if *same == state => *time,
                _ => {
                    let time = Some(now());
                    since.insert(id, (state.clone(), time));
                    lock(&self.work.seen).remove(&id);
                    time
                }
            }
        };
        let folder = self.folder.join("sessions").join(id.0.to_string());
        if folder.join("generation").try_exists()? {
            save(
                &folder.join("activity.json"),
                &(generation(&self.folder, id)?, &state, changed),
            )?;
        }
        if matches!(state.as_str(), "working" | "approval")
            && let Some(request) = lock(&self.work.shutdown).as_mut()
        {
            request.ready.retain(|ready| *ready != id);
        }
        lock(&self.work.activity).insert(id, state);
        Ok(())
    }

    pub(crate) fn restore_notices(&self) {
        let records = self.lock_saved().surfaces.clone();
        for record in records {
            if agent_of(&record.kind).is_some() && self.surface(record.id).is_ok() {
                // Per-session metadata must not turn one damaged recovery
                // file into a crash loop for every tab on the machine.
                if let Err(error) = self.restore_activity(record.id) {
                    tracing::error!(%error, session=record.id.0, "restoring agent activity");
                }
                if let Err(error) = self.deliver_continuation(&record) {
                    tracing::error!(%error, session=record.id.0, "restoring restart notice");
                }
            }
        }
    }

    fn restore_activity(&self, id: SurfaceId) -> anyhow::Result<()> {
        let path = self
            .folder
            .join("sessions")
            .join(id.0.to_string())
            .join("activity.json");
        let saved = read::<Option<Activity>>(&path)?.map(|saved| match saved {
            Activity::Timed(owner, state, changed) => (owner, state, changed),
            Activity::Untimed(owner, state) => (owner, state, None),
        });
        if let Some((owner, state, changed)) = saved
            && generation(&self.folder, id)? == owner
        {
            ensure!(
                matches!(
                    state.as_str(),
                    "working" | "idle" | "approval" | "online" | "failed"
                ),
                "invalid saved agent activity"
            );
            // Kept even without a time, so that repeating the state does not
            // pass for entering it.
            lock(&self.work.since).insert(id, (state.clone(), changed));
            lock(&self.work.activity).insert(id, state);
        }
        Ok(())
    }

    fn deliver_continuation(&self, record: &state::SavedSurface) -> anyhow::Result<()> {
        let path = self.ticket_file(record.id);
        let Some(mut ticket) = read::<Option<Continuation>>(&path)? else {
            return Ok(());
        };
        let launch = generation(&self.folder, record.id)?;
        if ticket.expires <= now()
            || record.agent_session.as_ref() != Some(&ticket.conversation)
            || ticket.bound.as_ref().is_some_and(|id| *id != launch)
        {
            std::fs::remove_file(path)?;
            return Ok(());
        }
        if ticket.before.as_ref() == Some(&launch) {
            std::fs::remove_file(path)?;
            return Ok(());
        }
        if ticket.bound.is_none() {
            ticket.bound = Some(launch);
            save(&path, &ticket)?;
        }
        lock(&self.work.chat)
            .continuations
            .insert(record.id, (ticket.expires, ticket.message));
        self.work.messages.notify_all();
        Ok(())
    }

    pub(super) fn restart_session(
        &self,
        id: SurfaceId,
        message: Option<String>,
    ) -> anyhow::Result<Reply> {
        // Never waits for a message on its way to the agent: restarting is
        // also how someone recovers an agent that does not answer.
        self.restart_when(id, message, |_, _| Ok(None))
    }

    /// `ready` has the last word on the program, if one is running, just
    /// before it stops and while no viewer can attach. An error leaves the
    /// session unchanged. The delivery lock it returns is held until the
    /// program stops: a message accepted in between would start a turn only
    /// to have it killed. `ready` must not wait for that lock, because every
    /// other session needs the surface lock held here.
    pub(super) fn restart_when(
        &self,
        id: SurfaceId,
        message: Option<String>,
        ready: impl for<'a> FnOnce(
            Option<&'a crate::RunningSurface>,
            &state::SavedSurface,
        ) -> anyhow::Result<Option<std::sync::MutexGuard<'a, ()>>>,
    ) -> anyhow::Result<Reply> {
        crate::claim_codex_sessions(self);
        let mut surfaces = self.lock_surfaces();
        self.work.allow_start()?;
        super::update::ensure_stable(self)?;
        let mut record = self
            .lock_saved()
            .surfaces
            .iter()
            .find(|s| s.id == id)
            .context("unknown session")?
            .clone();
        ensure!(
            matches!(
                record.kind,
                SurfaceKind::Terminal { .. } | SurfaceKind::Codex | SurfaceKind::Claude
            ),
            "only terminals and agents can restart"
        );
        ensure!(
            std::path::Path::new(&record.directory).is_dir(),
            "session directory is missing"
        );
        let agent = agent_of(&record.kind);
        ensure!(
            !matches!(&record.kind,SurfaceKind::Terminal{arguments,..} if agent.is_some() && !arguments.is_empty()),
            "custom agent terminal arguments cannot be migrated"
        );
        if let Some(agent) = agent {
            let native = record
                .agent_session
                .as_deref()
                .context("Cannot identify this conversation yet. The session is unchanged.")?;
            uuid::Uuid::parse_str(native)?;
            match agent {
                Agent::Claude => {
                    ensure!(
                        message.is_none() && session::unsubmitted(&self.folder, &record)
                            || crate::agents::claude_session_exists(native),
                        "No Claude transcript yet. The session is unchanged."
                    );
                    record.kind = SurfaceKind::Claude;
                }
                Agent::Codex => {
                    ensure!(
                        message.is_none() && session::unsubmitted(&self.folder, &record)
                            || crate::agents::codex_sessions_dir().is_some_and(|root| {
                                crate::agents::codex_transcripts(&root, native)
                                    .next()
                                    .is_some()
                            }),
                        "Codex transcript unavailable. The session is unchanged."
                    );
                }
            }
        }
        let before = if session::live(&self.folder, id)? {
            ensure!(
                surfaces.contains_key(&id),
                "session owner disconnected, restart Deck to reconnect"
            );
            Some(generation(&self.folder, id)?)
        } else {
            None
        };
        let running = surfaces.get(&id).cloned();
        let deliveries = ready(running.as_deref(), &record)?;
        let path = self.ticket_file(id);
        if let Some(text) = message {
            ensure!(
                !text.trim().is_empty() && text.len() <= 16384,
                "provide a continuation up to 16 KiB"
            );
            let conversation = record
                .agent_session
                .clone()
                .context("continuation requires an agent")?;
            let ticket = Continuation {
                conversation,
                before,
                bound: None,
                expires: now() + 300,
                message: self.work.notice(id, text),
            };
            save(&path, &ticket)?;
        } else if path.try_exists()? {
            std::fs::remove_file(path)?;
        }
        if let Some(surface) = surfaces.get(&id) {
            if let Some(text) = surface.program.unsaved_output() {
                state::save_output(&self.folder, id, &text)?;
            }
            surface.program.close();
            surfaces.remove(&id);
            self.detach_views(id);
            self.broadcast(&HostMessage::Exited { surface: id });
        }
        drop(deliveries);
        session::wait_for_stop(&self.folder, id)?;
        if record.kind == SurfaceKind::Codex && session::unsubmitted(&self.folder, &record) {
            record.agent_session = None;
        }
        self.forget_notifications(id);
        let output = state::load_output(&self.folder, id)?;
        record.opened_at = now();
        if agent == Some(Agent::Codex) {
            record.kind = SurfaceKind::Codex;
        }
        record.ended_at = None;
        record.title = crate::default_title(&record.kind);
        {
            let mut saved = self.lock_saved();
            *saved
                .surfaces
                .iter_mut()
                .find(|s| s.id == id)
                .context("session closed")? = record.clone();
            state::save(&self.folder, &saved)?;
        }
        let surface = self.start(&record, output.as_deref())?;
        let info = self.info_of(surface.program.as_ref());
        surfaces.insert(id, surface);
        self.broadcast(&HostMessage::Opened { surface: info });
        self.deliver_continuation(&record)?;
        Ok(Reply::Done)
    }

    pub(crate) fn shutdown(&self, action: Shutdown) -> anyhow::Result<Reply> {
        // Opens, exits and activity changes use this same lock. Commit to
        // stopping before releasing it so no new work slips past the vote.
        let surfaces = self.lock_surfaces();
        let mut guard = lock(&self.work.shutdown);
        ensure!(
            !self.work.stopping.load(Ordering::Acquire),
            "already stopping"
        );
        if action == Shutdown::RestartHost {
            self.work.jobs.list()?;
            self.work.stopping.store(true, Ordering::Release);
            drop(guard);
            drop(surfaces);
            return self.stop(false);
        }
        if guard.as_ref().is_some_and(|s| s.expires <= now()) {
            *guard = None;
        }
        if action == Shutdown::Begin && guard.is_none() {
            super::update::ensure_stable(self)?;
            *guard = Some(ShutdownStatus {
                ticket: uuid::Uuid::new_v4().to_string(),
                pending: Vec::new(),
                ready: Vec::new(),
                expires: now() + 60,
            });
        }
        let request = guard.as_mut().context("No active shutdown request")?;
        request.pending.retain(|(id, _)| surfaces.contains_key(id));
        if !matches!(action, Shutdown::Cancel(_)) {
            for (&id, surface) in surfaces.iter() {
                if request.ready.contains(&id) {
                    continue;
                }
                let Some(state) = lock(&self.work.activity).get(&id).cloned() else {
                    continue;
                };
                if !matches!(state.as_str(), "working" | "approval") {
                    continue;
                }
                if state == "working" && lock(&self.work.waiting).contains_key(&id) {
                    continue;
                }
                let info = self.info_of(surface.program.as_ref());
                if agent_of(&info.kind).is_none() {
                    continue;
                }
                if !request.pending.iter().any(|(pending, _)| *pending == id) {
                    request.pending.push((id, info.title));
                }
                if state == "working" {
                    let mut chat = lock(&self.work.chat);
                    if chat
                        .shutdown
                        .get(&id)
                        .is_none_or(|(expires, _)| *expires <= now())
                    {
                        let text = format!(
                            "Deck is preparing to stop this machine's sessions. Pause safely, do not start new work or commit or stash automatically. When ready run deck shutdown-ready {}. This request expires in {} seconds.",
                            request.ticket,
                            request.expires.saturating_sub(now())
                        );
                        chat.shutdown
                            .insert(id, (request.expires, self.work.notice(id, text)));
                        self.work.messages.notify_all();
                    }
                }
            }
        }
        match action {
            Shutdown::Ready { ticket, session } => {
                ensure!(ticket == request.ticket, "expired shutdown");
                ensure!(
                    lock(&self.work.activity)
                        .get(&session)
                        .is_none_or(|state| state != "approval"),
                    "resolve the approval prompt before confirming shutdown"
                );
                ensure!(
                    request.pending.iter().any(|(id, _)| *id == session),
                    "session was not asked to stop"
                );
                request.pending.retain(|(id, _)| *id != session);
                request.ready.push(session);
                lock(&self.work.chat).shutdown.remove(&session);
                return Ok(Reply::Done);
            }
            Shutdown::Cancel(ticket) => {
                ensure!(ticket == request.ticket, "expired shutdown");
                lock(&self.work.chat).shutdown.clear();
                *guard = None;
                return Ok(Reply::Done);
            }
            Shutdown::Stop { ticket, force } => {
                ensure!(ticket == request.ticket, "expired shutdown");
                ensure!(force || request.pending.is_empty(), "agents still working");
                self.live_sessions(&surfaces)?;
                self.work.stopping.store(true, Ordering::Release);
                drop(guard);
                drop(surfaces);
                return self.stop(true);
            }
            Shutdown::Poll(ticket) => ensure!(ticket == request.ticket, "expired shutdown"),
            Shutdown::Begin => {}
            Shutdown::RestartHost => unreachable!(),
        }
        Ok(Reply::Shutdown(request.clone()))
    }

    fn stop(&self, full: bool) -> anyhow::Result<Reply> {
        let result = (|| -> anyhow::Result<()> {
            if full {
                let programs: Vec<_> = self.lock_surfaces().values().cloned().collect();
                for program in &programs {
                    if let Some(text) = program.program.unsaved_output() {
                        self.save_output(program.program.info().id, Some(&program.launch), &text);
                    }
                }
                for job in self
                    .work
                    .jobs
                    .list()?
                    .into_iter()
                    .filter(|j| j.state == "running")
                {
                    if let Err(error) = self.work.jobs.cancel(&job.id) {
                        tracing::warn!(%error,"stopping job");
                    }
                }
                for program in &programs {
                    program.program.close();
                }
                let deadline = Instant::now() + Duration::from_secs(6);
                loop {
                    let mut running = false;
                    for program in &programs {
                        let info = program.program.info();
                        if matches!(
                            info.kind,
                            SurfaceKind::Terminal { .. } | SurfaceKind::Codex | SurfaceKind::Claude
                        ) && session::live(&self.folder, info.id)?
                        {
                            running = true;
                        }
                    }
                    if !running && self.work.jobs.list()?.iter().all(|j| j.state != "running") {
                        break;
                    }
                    if Instant::now() >= deadline {
                        bail!("a program did not stop");
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                deck_protocol::paths::write_atomically(&self.folder.join("stopped"), b"stopped")?;
            } else {
                deck_protocol::paths::write_atomically(&self.folder.join("reload"), b"")?;
            }
            let monitor = self.monitor.upgrade();
            std::thread::Builder::new()
                .name("host-stop".into())
                .spawn(move || {
                    // Allow the control writer to return the outcome before
                    // closing its socket. Recovery uses the persisted state.
                    std::thread::sleep(Duration::from_millis(250));
                    // process::exit bypasses the crash guard's destructor.
                    if let Some(monitor) = monitor {
                        monitor.clean_exit();
                    }
                    std::process::exit(0);
                })?;
            Ok(())
        })();
        if result.is_err() {
            self.work.stopping.store(false, Ordering::Release);
        }
        result?;
        Ok(Reply::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{ExitsWhenTold, test_host};
    use deck_protocol::control::Command as C;

    #[test]
    fn claude_without_a_transcript_starts_fresh_only_until_first_submission() {
        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(sender));
        let id = host
            .open(&SurfaceKind::Claude, folder.path().display().to_string())
            .unwrap();
        let launch = || {
            crate::starter::native_claude_arguments(folder.path(), &host.lock_saved().surfaces[0])
                .unwrap()
        };
        let thread = host.lock_saved().surfaces[0].agent_session.clone().unwrap();
        let marker = session::pristine(folder.path(), id);
        let initial = (
            vec!["--session-id".into(), thread.clone()],
            Some(marker.clone()),
        );
        assert_eq!(launch(), initial);
        host.restart_session(id, None).unwrap();
        assert_eq!(launch(), initial);
        std::fs::remove_file(&marker).unwrap();
        host.restore();
        assert_eq!(launch(), (vec!["--resume".into(), thread], None));
        assert!(!marker.exists());
    }

    #[test]
    fn restore_migrates_stopped_claude_terminals_including_explicit_paths() {
        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(sender));
        let directory = folder.path().display().to_string();
        let standard = SurfaceKind::Terminal {
            program: Some("claude".into()),
            arguments: vec![],
        };
        let custom = SurfaceKind::Terminal {
            program: Some("./claude".into()),
            arguments: vec![],
        };
        let id = host.open(&standard, directory.clone()).unwrap();
        host.open(&custom, directory).unwrap();
        let thread = {
            let mut saved = host.lock_saved();
            assert_eq!(saved.surfaces[1].kind, SurfaceKind::Claude);
            saved.surfaces[1].kind = custom;
            let record = &mut saved.surfaces[0];
            record.kind = standard.clone();
            record.agent_session.clone()
        };
        std::fs::remove_file(session::pristine(folder.path(), id)).unwrap();
        let owner = std::fs::File::create(folder.path().join("sessions/1/lock")).unwrap();
        owner.try_lock().unwrap();
        host.restore();
        assert_eq!(host.lock_saved().surfaces[0].kind, standard);
        owner.unlock().unwrap();
        drop(owner);
        host.restore();
        let saved = host.lock_saved();
        assert_eq!(saved.surfaces[0].kind, SurfaceKind::Claude);
        assert_eq!(saved.surfaces[0].agent_session, thread);
        assert!(!session::unsubmitted(folder.path(), &saved.surfaces[0]));
        assert_eq!(saved.surfaces[1].kind, SurfaceKind::Claude);
    }

    #[test]
    fn shutdown_distinguishes_activity_delivery_and_readiness() {
        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(sender));
        let open = |state: &str| {
            let id = host
                .open(
                    &SurfaceKind::Terminal {
                        program: Some("claude".into()),
                        arguments: vec![],
                    },
                    folder.path().display().to_string(),
                )
                .unwrap();
            host.command(
                None,
                C::Activity {
                    session: id,
                    state: state.into(),
                },
            )
            .unwrap();
            id
        };
        let busy = open("working");
        let blocked = open("approval");
        let idle = open("idle");
        let begin = || {
            let Reply::Shutdown(status) = host.shutdown(Shutdown::Begin).unwrap() else {
                panic!()
            };
            status
        };
        let status = begin();
        assert_eq!(
            status.pending.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [busy, blocked]
        );
        assert!(host.work.allow_start().is_err());
        assert!(
            host.shutdown(Shutdown::Ready {
                session: blocked,
                ticket: status.ticket.clone(),
            })
            .is_err()
        );
        let inbox = |id| {
            let Reply::Messages(messages) = host
                .command(
                    None,
                    C::Inbox {
                        session: Some(id),
                        unread: true,
                        all: false,
                        after: None,
                    },
                )
                .unwrap()
            else {
                panic!()
            };
            messages
        };
        assert!(inbox(idle).is_empty() && inbox(blocked).is_empty());
        let notices = inbox(busy);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].text.contains(&status.ticket));
        host.command(
            None,
            C::Acknowledge {
                session: Some(busy),
                ids: vec![notices[0].id()],
            },
        )
        .unwrap();
        assert_eq!(begin().pending.len(), 2);
        assert!(
            host.shutdown(Shutdown::Stop {
                ticket: status.ticket.clone(),
                force: false
            })
            .is_err()
        );
        host.shutdown(Shutdown::Ready {
            session: busy,
            ticket: status.ticket.clone(),
        })
        .unwrap();
        assert_eq!(begin().pending.len(), 1);
        host.shutdown(Shutdown::Cancel(status.ticket.clone()))
            .unwrap();
        assert_eq!(inbox(busy), Vec::<Message>::new());
        host.work.allow_start().unwrap();
        let next = begin();
        assert_ne!(next.ticket, status.ticket);
        assert!(
            host.shutdown(Shutdown::Ready {
                session: busy,
                ticket: status.ticket
            })
            .is_err()
        );
        lock(&host.work.shutdown).as_mut().unwrap().expires = 0;
        assert!(host.shutdown(Shutdown::Poll(next.ticket)).is_err());
        host.work.allow_start().unwrap();
    }

    #[test]
    fn shutdown_tracks_new_work_and_preserves_an_unread_continuation() {
        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(sender));
        let id = host
            .open(
                &SurfaceKind::Terminal {
                    program: Some("claude".into()),
                    arguments: vec![],
                },
                folder.path().display().to_string(),
            )
            .unwrap();
        let directory = folder.path().join("sessions").join(id.0.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("generation"), "launch").unwrap();
        let record = host.lock_saved().surfaces[0].clone();
        let message = host.work.notice(id, "continue".into());
        save(
            &host.ticket_file(id),
            &Continuation {
                conversation: record.agent_session.clone().unwrap(),
                before: None,
                bound: None,
                expires: now() + 300,
                message: message.clone(),
            },
        )
        .unwrap();
        host.deliver_continuation(&record).unwrap();
        host.activity(id, "idle".into()).unwrap();
        let status = |action| {
            let Reply::Shutdown(status) = host.shutdown(action).unwrap() else {
                panic!()
            };
            status
        };
        let ticket = status(Shutdown::Begin).ticket;
        host.activity(id, "working".into()).unwrap();
        let poll = || status(Shutdown::Poll(ticket.clone()));
        assert_eq!(poll().pending.len(), 1);
        let inbox = || {
            lock(&host.work.chat)
                .inbox(&message.to, true, false, None)
                .unwrap()
        };
        assert_eq!(inbox().len(), 2);
        host.shutdown(Shutdown::Ready {
            session: id,
            ticket: ticket.clone(),
        })
        .unwrap();
        assert_eq!(poll().pending, Vec::<(SurfaceId, String)>::new());
        host.activity(id, "idle".into()).unwrap();
        host.activity(id, "approval".into()).unwrap();
        assert_eq!(poll().pending.len(), 1);
        host.shutdown(Shutdown::Cancel(ticket)).unwrap();
        assert_eq!(inbox(), std::slice::from_ref(&message));
        host.forget_notifications(id);
        std::fs::write(directory.join("activity.json"), "{").unwrap();
        host.restore_notices();
        assert_eq!(inbox(), std::slice::from_ref(&message));
        host.activity(id, "working".into()).unwrap();
        host.forget_notifications(id);
        std::fs::write(host.ticket_file(id), "{").unwrap();
        host.restore_notices();
        assert_eq!(host.machine().sessions[0].state, "working");

        // A replacement host knows how long the state has lasted, unless
        // the last one did not save it.
        let path = directory.join("activity.json");
        let (owner, ..): (String, String, u64) =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let since = || host.overview().unwrap().agents[0].since;
        let restore = |saved: &dyn Fn() -> Vec<u8>| {
            host.forget_notifications(id);
            std::fs::write(&path, saved()).unwrap();
            host.restore_notices();
            assert_eq!(host.machine().sessions[0].state, "idle");
        };
        restore(&|| serde_json::to_vec(&(&owner, "idle", 7)).unwrap());
        assert_eq!(since(), Some(7));
        host.activity(id, "idle".into()).unwrap();
        assert_eq!(since(), Some(7));
        restore(&|| serde_json::to_vec(&(&owner, "idle")).unwrap());
        assert_eq!(since(), None);
        // Repeating the state does not reveal when it began, also for the
        // next host.
        host.activity(id, "idle".into()).unwrap();
        assert_eq!(since(), None);
        host.forget_notifications(id);
        host.restore_notices();
        assert_eq!(host.machine().sessions[0].state, "idle");
        assert_eq!(since(), None);
        host.activity(id, "working".into()).unwrap();
        assert!(since().is_some_and(|time| time > 7));

        // Looking at an agent lasts until it does something else.
        let seen = || host.machine().sessions[0].seen;
        host.activity(id, "idle".into()).unwrap();
        assert!(!seen());
        host.command(Some("viewer"), deck_protocol::control::Command::Seen(id))
            .unwrap();
        host.activity(id, "idle".into()).unwrap();
        assert!(seen());
        host.activity(id, "working".into()).unwrap();
        assert!(!seen());
        let ended = deck_protocol::control::Command::Seen(SurfaceId(id.0 + 1));
        assert!(host.command(Some("viewer"), ended).is_err());
    }
}

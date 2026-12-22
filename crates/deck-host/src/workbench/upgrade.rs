//! Agent CLI updates, and restarting the sessions that predate them.
//!
//! No model is involved: the vendor's own updater installs a release, and a
//! restart resumes the conversation without sending a prompt. A session
//! restarts only once nothing would be lost, checked again under the lock
//! that stops it.
use super::{Host, jobs::capture, lock, now, read, save};
use crate::{RunningSurface, session, state::SavedSurface};
use anyhow::{Context as _, bail};
use deck_protocol::{
    SurfaceIcon, SurfaceId,
    live::{Action, Cursor, Event, Page, Provider, STATUS_VERSION, Status},
    upgrade::{Hold, Outdated, Report, Request, Stage, Tool, newer, number},
};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Condvar, Mutex, PoisonError, TryLockError},
    time::{Duration, Instant},
};

const PROVIDERS: [Provider; 2] = [Provider::Claude, Provider::Codex];
const CHECK: Duration = Duration::from_hours(1);
/// Leave login and a host reload to the programs people are waiting for.
const FIRST_CHECK: Duration = Duration::from_secs(15);
const SWEEP: Duration = Duration::from_secs(2);
/// How long a session must stay idle with an unchanged draft. An agent often
/// continues moments after a turn, and a restart mid-sentence is jarring.
const SETTLE: Duration = Duration::from_secs(10);

/// The vendors' command lines and release feeds, replaced in tests.
trait Vendor: Send + Sync {
    /// `None` when the CLI is not installed.
    fn installed(&self, provider: Provider) -> anyhow::Result<Option<String>>;
    fn latest(&self, provider: Provider) -> anyhow::Result<String>;
    fn update(&self, provider: Provider) -> anyhow::Result<()>;
}

pub(super) struct Upgrade {
    file: PathBuf,
    vendor: Box<dyn Vendor>,
    state: Mutex<State>,
    wake: Condvar,
}

/// What a confirmed request still has to do. Saved, so a host reload neither
/// drops an update that was running nor forgets the sessions still waiting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Pending {
    update: bool,
    restarting: bool,
}

/// An idle session as last seen. Any difference means someone typed or the
/// agent did something, even if it reports no turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Idle {
    draft: u64,
    sequence: u64,
}

#[derive(Default)]
struct State {
    tools: Vec<Tool>,
    /// When to look for releases again. `None` is now.
    due: Option<Instant>,
    check: bool,
    /// Only a requested check: an hourly one must not hide that sessions
    /// are still waiting to restart.
    checking: bool,
    update: bool,
    updating: bool,
    restarting: bool,
    restarted: u32,
    /// The last session restarted, until its new agent is connected.
    starting: Option<SurfaceId>,
    /// What the last sweep found, more exact than an activity label.
    holds: BTreeMap<SurfaceId, Hold>,
    settling: BTreeMap<SurfaceId, (Idle, Instant)>,
    /// Sessions already restarted, or that failed to. Never a second try: if
    /// the new process still looks outdated, retrying would loop forever.
    attempted: BTreeMap<SurfaceId, Option<String>>,
}

impl State {
    fn stage(&self) -> Stage {
        if self.update || self.updating {
            Stage::Updating
        } else if self.check || self.checking {
            Stage::Checking
        } else if self.restarting {
            Stage::Restarting
        } else {
            Stage::Idle
        }
    }
}

impl Upgrade {
    pub(super) fn load(folder: &Path) -> Self {
        Self::with(folder, Box::new(Installed))
    }

    fn with(folder: &Path, vendor: Box<dyn Vendor>) -> Self {
        let file = folder.join("agent-restarts.json");
        let pending: Pending = read(&file).unwrap_or_else(|error| {
            // Asking again is cheap. Refusing to start the host is not.
            tracing::error!("forgetting pending agent restarts: {error:#}");
            Pending::default()
        });
        Self {
            state: Mutex::new(State {
                update: pending.update,
                restarting: pending.restarting,
                // A sweep needs the installed versions: without them no
                // session looks outdated and the request would seem done.
                due: (pending == Pending::default()).then(|| Instant::now() + FIRST_CHECK),
                ..State::default()
            }),
            file,
            vendor,
            wake: Condvar::new(),
        }
    }

    fn request(&self, request: Request) -> anyhow::Result<()> {
        let mut state = lock(&self.state);
        match request {
            Request::Read => return Ok(()),
            Request::Check => state.check = true,
            Request::Update => {
                let pending = Pending {
                    update: true,
                    restarting: true,
                };
                save(&self.file, &pending)?;
                state.restarting = true;
                state.update = !state.updating;
                state.restarted = 0;
                state.attempted.clear();
                state.settling.clear();
            }
            Request::Cancel => {
                save(&self.file, &Pending::default())?;
                state.restarting = false;
                state.update = false;
            }
        }
        self.wake.notify_all();
        Ok(())
    }

    fn check(&self) {
        let before = lock(&self.state).tools.clone();
        let tools = each(|provider| {
            let installed = match self.vendor.installed(provider) {
                Ok(Some(version)) => version,
                Ok(None) => return None,
                Err(error) => {
                    tracing::warn!("reading the {provider:?} version: {error:#}");
                    // Keep the last known version. Without one, waiting
                    // sessions would look current and never restart.
                    let known = before.iter().find(|tool| tool.provider == provider);
                    return Some(Tool {
                        provider,
                        installed: known.and_then(|tool| tool.installed.clone()),
                        latest: None,
                        error: Some(format!("{error:#}")),
                    });
                }
            };
            let latest = self.vendor.latest(provider);
            if let Err(error) = &latest {
                tracing::warn!("checking for {provider:?} updates: {error:#}");
            }
            Some(Tool {
                provider,
                installed: Some(installed),
                error: latest.as_ref().err().map(|error| format!("{error:#}")),
                latest: latest.ok(),
            })
        });
        let mut state = lock(&self.state);
        state.tools = tools;
        state.checking = false;
        state.due = Some(Instant::now() + CHECK);
    }

    fn update(&self) {
        let before = lock(&self.state).tools.clone();
        let tools = each(|provider| {
            let mut tool = before.iter().find(|t| t.provider == provider)?.clone();
            if !tool.outdated() {
                return Some(tool);
            }
            tracing::info!(?provider, "updating agent CLI");
            // The version decides. An updater can install the release and
            // still fail on something else, as Homebrew does on a cleanup.
            let result = self.vendor.update(provider);
            match self.vendor.installed(provider) {
                Ok(Some(version)) => tool.installed = Some(version),
                Ok(None) => tool.error = Some("The update removed the CLI".into()),
                Err(error) => tool.error = Some(format!("{error:#}")),
            }
            if tool.outdated() {
                tool.error = Some(match result {
                    Ok(()) => "The updater finished without installing the new version".into(),
                    Err(error) => format!("{error:#}"),
                });
            }
            if let Some(error) = &tool.error {
                tracing::warn!(?provider, error, "agent CLI update");
            }
            Some(tool)
        });
        let mut state = lock(&self.state);
        state.tools = tools;
        state.updating = false;
        let pending = Pending {
            update: state.update,
            restarting: state.restarting,
        };
        if let Err(error) = save(&self.file, &pending) {
            tracing::error!("recording a finished agent update: {error:#}");
        }
    }

    /// Gives up on the sessions that are left, until the next request.
    fn stop(&self) -> anyhow::Result<()> {
        let mut state = lock(&self.state);
        if state.restarting && !state.update {
            save(&self.file, &Pending::default())?;
            state.restarting = false;
        }
        Ok(())
    }

    /// The version sessions are measured against. Before an update that is
    /// the release it would install, so the list shows every session the
    /// update restarts. A sweep acts only on what is really installed.
    fn target(&self, provider: Provider, planned: bool) -> Option<String> {
        let state = lock(&self.state);
        let tool = state.tools.iter().find(|tool| tool.provider == provider)?;
        if planned && tool.outdated() {
            tool.latest.clone()
        } else {
            tool.installed.clone()
        }
    }
}

/// Both CLIs at once: each step can take seconds, an update minutes.
fn each(work: impl Fn(Provider) -> Option<Tool> + Sync) -> Vec<Tool> {
    std::thread::scope(|scope| {
        let work = &work;
        let threads = PROVIDERS.map(|provider| {
            std::thread::Builder::new()
                .name("agent-upgrade".into())
                .spawn_scoped(scope, move || work(provider))
        });
        threads
            .into_iter()
            .filter_map(|thread| match thread {
                Ok(thread) => thread.join().unwrap_or_else(|_| {
                    tracing::error!("agent update worker stopped unexpectedly");
                    None
                }),
                Err(error) => {
                    tracing::error!(%error, "starting agent update worker");
                    None
                }
            })
            .collect()
    })
}

pub(super) fn start(host: &Arc<Host>) -> anyhow::Result<()> {
    let host = host.clone();
    std::thread::Builder::new()
        .name("agent-upgrades".into())
        .spawn(move || {
            let upgrade = &host.work.upgrade;
            loop {
                let stable = host.upgrade_pass();
                let state = lock(&upgrade.state);
                if state.check || state.update && stable {
                    continue;
                }
                let wait = if state.restarting || state.update {
                    SWEEP
                } else {
                    state.due.map_or(Duration::ZERO, |due| {
                        due.saturating_duration_since(Instant::now())
                    })
                };
                drop(
                    upgrade
                        .wake
                        .wait_timeout(state, wait)
                        .unwrap_or_else(PoisonError::into_inner),
                );
            }
        })?;
    Ok(())
}

impl Host {
    /// Does what is due or was requested. Returns whether Deck itself is
    /// staying up: while it updates or shuts down, a request to update waits,
    /// since the updater would outlive the host that has to read its result.
    fn upgrade_pass(&self) -> bool {
        let upgrade = &self.work.upgrade;
        let stable = self.work.allow_start().is_ok() && super::update::ensure_stable(self).is_ok();
        let (check, update) = {
            let mut state = lock(&upgrade.state);
            let update = stable && std::mem::take(&mut state.update);
            state.updating = update;
            state.checking = std::mem::take(&mut state.check);
            let due = state.due.is_none_or(|due| Instant::now() >= due);
            // Also before an update: the last check may be an hour old, or
            // not have happened yet.
            (update || state.checking || due, update)
        };
        if check {
            upgrade.check();
        }
        if update {
            upgrade.update();
        }
        let sweep = {
            let state = lock(&upgrade.state);
            state.restarting && !state.update
        };
        if sweep
            && stable
            && let Err(error) = self.sweep()
        {
            tracing::warn!("restarting outdated sessions: {error:#}");
        }
        stable
    }

    pub(super) fn upgrade(&self, request: Request) -> anyhow::Result<Report> {
        self.work.upgrade.request(request)?;
        let planned = lock(&self.work.upgrade.state).stage() != Stage::Restarting;
        let mut sessions = self.outdated(planned);
        let state = lock(&self.work.upgrade.state);
        for session in &mut sessions {
            if let Some(Some(error)) = state.attempted.get(&session.id) {
                session.hold = Some(Hold::Failed(error.clone()));
            } else if session.hold.is_none() {
                session.hold = state.holds.get(&session.id).cloned();
            }
        }
        Ok(Report {
            tools: state.tools.clone(),
            sessions,
            stage: state.stage(),
            restarted: state.restarted,
        })
    }

    /// Native agent sessions older than the installed CLI or this Deck, held
    /// by what their activity alone says.
    fn outdated(&self, planned: bool) -> Vec<Outdated> {
        let native: Vec<_> = self
            .lock_saved()
            .surfaces
            .iter()
            .filter(|record| record.kind.native())
            .map(|record| record.id)
            .collect();
        let mut outdated = Vec::new();
        for item in self.machine().sessions {
            let provider = match item.icon {
                SurfaceIcon::ClaudeCode => Provider::Claude,
                SurfaceIcon::Codex => Provider::Codex,
                _ => continue,
            };
            if item.state == "ended" || !native.contains(&item.id) {
                continue;
            }
            let running = match session::Running::load(&self.folder, item.id) {
                Ok(running) => running,
                Err(error) => {
                    // One damaged file must not hide every other session.
                    outdated.push(Outdated {
                        id: item.id,
                        title: item.title,
                        provider,
                        version: None,
                        hold: Some(Hold::Failed(format!("{error:#}"))),
                    });
                    continue;
                }
            };
            let version = match &running {
                Some(running) => {
                    let Some(version) = &running.version else {
                        // Still starting, so on the current CLI, unless it
                        // never got there. An update can be the reason, and
                        // it stops the other restarts, so say so.
                        if item.state == "failed" {
                            outdated.push(Outdated {
                                id: item.id,
                                title: item.title,
                                provider,
                                version: None,
                                hold: Some(Hold::Failed(
                                    "The agent did not start. Its tab says why.".into(),
                                )),
                            });
                        }
                        continue;
                    };
                    let old_agent = self
                        .work
                        .upgrade
                        .target(provider, planned)
                        .is_some_and(|target| newer(&target, version));
                    let old_deck =
                        running.source.is_some() && running.source.as_deref() != session::SOURCE;
                    if !old_agent && !old_deck {
                        continue;
                    }
                    Some(version.clone())
                }
                None => None,
            };
            outdated.push(Outdated {
                id: item.id,
                title: item.title,
                provider,
                hold: match item.state.as_str() {
                    "failed" => Some(Hold::Failed(
                        "The agent stopped. Restart it from its tab.".into(),
                    )),
                    // Its owner predates reporting background commands,
                    // monitors, wakeups or an agent's own turns.
                    // Busy or not, only a person can restart it.
                    _ if version.is_none() => Some(Hold::Unknown),
                    "approval" => Some(Hold::Question),
                    "working" | "waiting" => Some(Hold::Working),
                    _ => None,
                },
                version,
            });
        }
        outdated
    }

    /// Restarts at most one session, so several never hold the tab list lock
    /// back to back while someone is using the machine.
    fn sweep(&self) -> anyhow::Result<()> {
        // A shutdown vote or a Deck update refuses restarts. Try again later.
        if self.work.allow_start().is_err() || super::update::ensure_stable(self).is_err() {
            return Ok(());
        }
        // One at a time includes connecting. A release that cannot start
        // must not take down every idle session, one after the other.
        let starting = lock(&self.work.upgrade.state).starting;
        if let Some(id) = starting {
            let activity = lock(&self.work.activity).get(&id).cloned();
            match activity.as_deref() {
                None if self.lock_surfaces().contains_key(&id) => return Ok(()),
                Some("failed") => {
                    tracing::error!(session = id.0, "restarted agent failed, leaving the others");
                    lock(&self.work.upgrade.state).starting = None;
                    return self.work.upgrade.stop();
                }
                _ => lock(&self.work.upgrade.state).starting = None,
            }
        }
        let sessions = self.outdated(false);
        let mut holds = BTreeMap::new();
        let mut ready = None;
        let mut waiting = false;
        for session in &sessions {
            let id = session.id;
            if let Some(previous) = lock(&self.work.upgrade.state).attempted.get_mut(&id) {
                previous.get_or_insert_with(|| "Still on the older version after a restart".into());
                continue;
            }
            let hold = match &session.hold {
                Some(hold) => Some(hold.clone()),
                None => match self.quiet_session(id) {
                    Ok(Ok(idle)) => {
                        let mut state = lock(&self.work.upgrade.state);
                        let since = state
                            .settling
                            .entry(id)
                            .or_insert_with(|| (idle, Instant::now()));
                        if since.0 != idle {
                            *since = (idle, Instant::now());
                        }
                        if since.1.elapsed() >= SETTLE {
                            ready.get_or_insert((id, idle));
                        }
                        None
                    }
                    Ok(Err(hold)) => Some(hold),
                    Err(error) => Some(Hold::Failed(format!("{error:#}"))),
                },
            };
            waiting |= hold.as_ref().is_none_or(Hold::temporary);
            if let Some(hold) = hold {
                lock(&self.work.upgrade.state).settling.remove(&id);
                holds.insert(id, hold);
            }
        }
        lock(&self.work.upgrade.state).holds = holds;
        if let Some((id, idle)) = ready {
            self.restart_quiet(id, idle);
        } else if !waiting {
            // The rest need a person. Stop looking until the next request.
            self.work.upgrade.stop()?;
        }
        Ok(())
    }

    fn restart_quiet(&self, id: SurfaceId, idle: Idle) {
        // A message or a Cancel can arrive after the sweep looked, or the
        // tab can end. Those are reasons to wait, not failures.
        let busy = Cell::new(false);
        let result = self.restart_when(id, None, |surface, record| {
            // A held lock is a message on its way to the agent.
            let deliveries = surface.and_then(|surface| match surface.deliveries.try_lock() {
                Ok(guard) => Some((surface, guard)),
                Err(TryLockError::Poisoned(error)) => Some((surface, error.into_inner())),
                Err(TryLockError::WouldBlock) => None,
            });
            if let Some((surface, guard)) = deliveries
                && lock(&self.work.upgrade.state).restarting
                && self.quiet_surface(id, surface, record)? == Ok(idle)
            {
                return Ok(Some(guard));
            }
            busy.set(true);
            bail!("session became busy")
        });
        let mut state = lock(&self.work.upgrade.state);
        state.settling.remove(&id);
        match result {
            Ok(_) => {
                tracing::info!(session = id.0, "restarted outdated session");
                state.restarted += 1;
                state.starting = Some(id);
                state.attempted.insert(id, None);
            }
            Err(_) if busy.get() => {}
            Err(error) => {
                tracing::warn!(session = id.0, "restarting outdated session: {error:#}");
                state.attempted.insert(id, Some(format!("{error:#}")));
            }
        }
    }

    fn quiet_session(&self, id: SurfaceId) -> anyhow::Result<Result<Idle, Hold>> {
        let (surface, record) = {
            let surfaces = self.lock_surfaces();
            let saved = self.lock_saved();
            let record = saved.surfaces.iter().find(|record| record.id == id);
            let (Some(surface), Some(record)) = (surfaces.get(&id), record) else {
                // It ended or closed just now. The next list leaves it out.
                return Ok(Err(Hold::Working));
            };
            (surface.clone(), record.clone())
        };
        self.quiet_surface(id, &surface, &record)
    }

    /// A session with nothing to lose, else why it has to wait. Never takes
    /// the surface lock: the caller may hold it.
    fn quiet_surface(
        &self,
        id: SurfaceId,
        surface: &RunningSurface,
        record: &SavedSurface,
    ) -> anyhow::Result<Result<Idle, Hold>> {
        // Restarting discards a continuation its agent has not read yet. An
        // expired one stays listed but is never delivered.
        if lock(&self.work.chat)
            .continuations
            .get(&id)
            .is_some_and(|(expires, _)| *expires > now())
        {
            return Ok(Err(Hold::Working));
        }
        let Some(conversation) = record.agent_session.clone() else {
            return Ok(Err(Hold::Working)); // Still connecting.
        };
        quiet_conversation(|action| {
            surface.program.live(
                conversation.clone(),
                Box::new(deck_protocol::live::Request {
                    version: STATUS_VERSION,
                    action,
                }),
            )
        })
    }
}

fn quiet_conversation(
    mut call: impl FnMut(Action) -> anyhow::Result<Box<Page>>,
) -> anyhow::Result<Result<Idle, Hold>> {
    let mut page = call(Action::Read { after: None })?;
    let state = page.state.take().context("missing conversation state")?;
    let idle = Idle {
        draft: state.draft.revision,
        sequence: page.entries.last().map_or(0, |entry| entry.sequence),
    };
    let agent = state.agent.context("no native conversation")?;
    if let Some(failure) = agent.failure {
        return Ok(Err(Hold::Failed(failure)));
    }
    if !state.pending.is_empty() {
        return Ok(Err(Hold::Question));
    }
    if agent.turn.is_some() || agent.submitting {
        return Ok(Err(Hold::Working));
    }
    Ok(match latest_status(page, call)? {
        Err(Changed) => Err(Hold::Working),
        Ok(status) => {
            let running = status.is_some_and(|status| {
                status
                    .subagents
                    .iter()
                    .chain(&status.commands)
                    .any(|work| work.running)
            });
            if running {
                Err(Hold::Background)
            } else {
                Ok(idle)
            }
        }
    })
}

/// The journal moved on while its pages were being read.
pub(super) struct Changed;

/// What a conversation runs beside its turn, or `None` when it never ran
/// anything or is too busy to say.
pub(super) fn read_status(
    mut call: impl FnMut(Action) -> anyhow::Result<Box<Page>>,
) -> anyhow::Result<Option<Status>> {
    let page = call(Action::Read { after: None })?;
    Ok(latest_status(page, call)?.unwrap_or(None))
}

/// The owner keeps the latest status in its journal, but not necessarily on
/// the newest page.
pub(super) fn latest_status(
    mut page: Box<Page>,
    mut call: impl FnMut(Action) -> anyhow::Result<Box<Page>>,
) -> anyhow::Result<Result<Option<Status>, Changed>> {
    loop {
        let status = page
            .entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.event {
                Event::Status(status) => Some(status),
                _ => None,
            });
        if let Some(status) = status {
            return Ok(Ok(Some(status.as_ref().clone())));
        }
        let Some(first) = page.entries.first().filter(|_| page.older) else {
            return Ok(Ok(None)); // Not in the whole journal.
        };
        let before = Cursor {
            draft_revision: 0,
            launch: page.launch.clone(),
            sequence: first.sequence,
        };
        let older = call(Action::Older {
            before: before.clone(),
        })?;
        if older.launch != before.launch
            || older
                .entries
                .last()
                .is_some_and(|entry| entry.sequence >= before.sequence)
        {
            return Ok(Err(Changed));
        }
        page = older;
    }
}

/// The CLIs on this machine, found the way sessions find them.
struct Installed;

fn name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
    }
}

fn command(program: &str) -> anyhow::Result<Command> {
    let (executable, arguments) = crate::terminal::resolve_program(program);
    let mut command = Command::new(executable);
    // The host can be started from anywhere, including a deleted checkout.
    command
        .args(arguments)
        .current_dir(deck_protocol::paths::host_dir()?);
    Ok(command)
}

/// The Homebrew cask an executable belongs to. Homebrew publishes releases
/// on its own schedule and is what the CLI's updater asks.
fn cask(executable: &Path) -> Option<String> {
    let mut parts = executable.components();
    parts.find(|part| part.as_os_str() == "Caskroom")?;
    let name = parts.next()?.as_os_str().to_str()?;
    name.bytes()
        .all(|c| c.is_ascii_alphanumeric() || b"-_@.".contains(&c))
        .then(|| name.to_owned())
}

fn installed_cask(program: &str) -> anyhow::Result<Option<String>> {
    if cfg!(windows) {
        return Ok(None);
    }
    let (path, _) = super::environment()?;
    Ok(std::env::split_paths(&path)
        .map(|folder| folder.join(program))
        .find(|file| file.is_file())
        .and_then(|file| file.canonicalize().ok())
        .and_then(|file| cask(&file)))
}

fn fetch(url: &str) -> anyhow::Result<String> {
    let mut command = command("curl")?;
    command.args([
        "-fsSL",
        "--max-time",
        "20",
        "--max-filesize",
        "4194304",
        url,
    ]);
    Ok(String::from_utf8(capture(&mut command, 25)?)?)
}

fn fetch_version(url: &str) -> anyhow::Result<String> {
    let reply: serde_json::Value = serde_json::from_str(&fetch(url)?)?;
    Ok(reply["version"].as_str().unwrap_or_default().to_owned())
}

/// The version alone, from text such as `codex-cli 0.179.0`.
fn version(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|word| word.len() <= 64 && number(word).is_some())
        .map(str::to_owned)
}

impl Vendor for Installed {
    fn installed(&self, provider: Provider) -> anyhow::Result<Option<String>> {
        let program = name(provider);
        let mut command = command(program)?;
        command.arg("--version");
        let output = match capture(&mut command, 20) {
            Ok(output) => output,
            Err(error)
                if error.chain().any(|cause| {
                    cause
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                }) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        version(&String::from_utf8_lossy(&output))
            .with_context(|| format!("{program} --version printed no version"))
            .map(Some)
    }

    fn latest(&self, provider: Provider) -> anyhow::Result<String> {
        let latest = if let Some(cask) = installed_cask(name(provider))? {
            fetch_version(&format!("https://formulae.brew.sh/api/cask/{cask}.json"))?
        } else if provider == Provider::Codex {
            fetch_version("https://registry.npmjs.org/@openai/codex/latest")?
        } else {
            let channel = match crate::agents::claude_channel()?.as_deref() {
                Some("stable") => "stable",
                _ => "latest",
            };
            fetch(&format!(
                "https://downloads.claude.ai/claude-code-releases/{channel}"
            ))?
        };
        version(&latest).context("the release feed named no version")
    }

    fn update(&self, provider: Provider) -> anyhow::Result<()> {
        let mut command = command(name(provider))?;
        command.arg("update");
        capture(&mut command, 600).map(drop)
    }
}

#[cfg(test)]
mod tests;

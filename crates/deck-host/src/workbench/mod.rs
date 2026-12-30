//! The host's agent-facing commands. Only the local identity can author a
//! message, bind a peer address or choose an arbitrary project location.
mod actions;
pub(crate) mod archive;
mod chat;
mod commands;
pub(crate) mod data;
mod delivery;
mod file_stream;
pub(crate) use file_stream::FileStream;
mod git;
mod jobs;
pub(crate) use jobs::own_job;
mod lifecycle;
mod load;
mod network;
mod patch;
pub(crate) mod ports;
mod preview;
mod projects;
mod quota;
pub(crate) mod release;
// Linux has no brightness a program can set without root.
#[cfg(any(windows, target_os = "macos"))]
pub(crate) mod screen;
mod source;
mod transfer;
pub(crate) mod update;
mod upgrade;
mod worktree;

use crate::{Agent, Host, agent_of, agents::now};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    SurfaceIcon, SurfaceId,
    control::{Checkout, Command, Directory, Machine, Message, Peer, Project, Reply, Session},
    live::{self, Selection},
    paths, secure,
};
pub(super) use network::start as start_network;
use serde::{Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
fn read<T: DeserializeOwned + Default>(path: &Path) -> anyhow::Result<T> {
    match std::fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error.into()),
    }
}
fn save(path: &Path, value: &impl Serialize) -> anyhow::Result<()> {
    paths::write_atomically(path, &serde_json::to_vec_pretty(value)?)
}

pub(super) fn load_selections(folder: &Path) -> anyhow::Result<BTreeMap<SurfaceId, Selection>> {
    read(&folder.join("agent-models.json"))
}

pub(crate) struct Workbench {
    pub(super) archive: archive::Archive,
    key: String,
    peers: Mutex<BTreeMap<String, Peer>>,
    heartbeats: Mutex<BTreeMap<String, std::time::Instant>>,
    registry: Mutex<projects::Registry>,
    chat: Mutex<chat::Chat>,
    messages: std::sync::Condvar,
    waiting: Mutex<BTreeMap<SurfaceId, usize>>,
    activity: Mutex<BTreeMap<SurfaceId, String>>,
    /// The state each agent last changed to, and when in Unix seconds. The
    /// time is unknown if a host that did not record it saved the state.
    since: Mutex<BTreeMap<SurfaceId, (String, Option<u64>)>>,
    /// Agents looked at since they last changed state. Not saved: a client
    /// that already heard of it has dropped its mark.
    seen: Mutex<std::collections::BTreeSet<SurfaceId>>,
    load: load::Sampler,
    commands: commands::Commands,
    // History reclaims the tab ID, forks get a new one, and an unused
    // Codex tab keeps its ID even when a restart replaces its thread.
    selections: Mutex<BTreeMap<SurfaceId, Selection>>,
    usage: crate::session::live::usage::Cache,
    quota: quota::Quota,
    shutdown: Mutex<Option<deck_protocol::control::ShutdownStatus>>,
    stopping: std::sync::atomic::AtomicBool,
    jobs: jobs::Jobs,
    repositories: Mutex<std::collections::BTreeSet<PathBuf>>,
    transfers: RwLock<()>,
    publication: Mutex<()>,
    update: Mutex<()>,
    upgrade: upgrade::Upgrade,
    /// The kind of finished build this machine installs, if it does not
    /// build its own Deck.
    package: Option<String>,
    /// Held while a finished build arrives.
    receiving: Mutex<()>,
}

impl Workbench {
    pub(super) fn remember_participant(
        &self,
        id: SurfaceId,
        directory: &str,
        title: String,
        icon: SurfaceIcon,
    ) {
        let project = self.session_project(directory).map(|p| p.name);
        lock(&self.chat).remember([deck_protocol::control::Participant {
            address: format!("{}/{}", self.key, id.0),
            machine: paths::machine_name(),
            project,
            title,
            icon,
        }]);
    }

    pub(super) fn session_project(&self, directory: &str) -> Option<Project> {
        lock(&self.registry).project_in(directory).cloned()
    }

    pub(super) fn scope(&self, directory: &str) -> crate::state::Scope {
        self.session_project(directory)
            .map_or(crate::state::Scope::General, |project| {
                crate::state::Scope::Project(project.id)
            })
    }

    pub(super) fn launch_scope(&self, directory: &str) -> anyhow::Result<crate::state::Scope> {
        let registry = lock(&self.registry);
        ensure!(
            !registry
                .archived
                .iter()
                .any(|c| matches_folder(directory, &c.path)),
            "restore this archived worktree before opening a session"
        );
        Ok(registry
            .project_in(directory)
            .map_or(crate::state::Scope::General, |p| {
                crate::state::Scope::Project(p.id.clone())
            }))
    }

    pub(super) fn checkout_by_id(&self, id: Option<&str>) -> Option<Checkout> {
        let id = id?;
        lock(&self.registry)
            .projects
            .iter()
            .find(|p| p.project.id == id)
            .cloned()
    }

    fn checkout(&self, id: &str) -> anyhow::Result<Checkout> {
        let item = lock(&self.registry)
            .projects
            .iter()
            .find(|p| p.project.id == id)
            .context("project is not registered on this machine")?
            .clone();
        // A folder can be reused for another repo. Run Git outside the
        // registry lock so a slow checkout cannot stall the directory.
        projects::verify(&item)?;
        Ok(item)
    }

    pub(crate) fn load(folder: &Path, identity: &secure::Identity) -> anyhow::Result<Self> {
        Ok(Self {
            archive: archive::Archive::load(folder)?,
            key: secure::key_to_hex(identity.public_key()),
            peers: Mutex::new(network::load(folder)?),
            heartbeats: Mutex::default(),
            registry: Mutex::new(read(&folder.join("projects.json"))?),
            chat: Mutex::new(chat::Chat::load(folder)?),
            messages: std::sync::Condvar::new(),
            waiting: Mutex::default(),
            activity: Mutex::default(),
            since: Mutex::default(),
            seen: Mutex::default(),
            load: load::Sampler::default(),
            commands: commands::Commands::default(),
            selections: Mutex::new(load_selections(folder)?),
            usage: crate::session::live::usage::Cache::default(),
            quota: quota::Quota::new(&folder.join("history"), archive::roots()),
            shutdown: Mutex::default(),
            stopping: std::sync::atomic::AtomicBool::new(false),
            jobs: jobs::Jobs::load(folder)?,
            repositories: Mutex::default(),
            transfers: RwLock::default(),
            publication: Mutex::default(),
            update: Mutex::default(),
            upgrade: upgrade::Upgrade::load(folder),
            package: release::installed(folder.parent().context("missing state folder")?),
            receiving: Mutex::default(),
        })
    }
}
pub(crate) fn start(host: &Arc<Host>) -> anyhow::Result<()> {
    host.work.archive.start(Arc::downgrade(host))?;
    quota::start(host)?;
    start_network(host)?;
    upgrade::start(host)?;
    release::start(host)?;
    data::start(host)?;
    #[cfg(any(windows, target_os = "macos"))]
    screen::start(host)?;
    delivery::start(host)
}

pub(super) fn environment() -> anyhow::Result<(std::ffi::OsString, PathBuf)> {
    let executable = std::env::current_exe()?;
    let bin = executable
        .parent()
        .context("missing executable directory")?;
    let path = crate::platform::surface_path()
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))
        .context("missing PATH")?;
    let path =
        std::env::join_paths(std::iter::once(bin.to_owned()).chain(std::env::split_paths(&path)))?;
    // Jobs and agent hooks run in their own directories. A relative
    // DECK_STATE_DIR must still resolve against the host's directory.
    Ok((path, std::path::absolute(paths::state_dir()?)?))
}

impl projects::Registry {
    fn project_in(&self, directory: &str) -> Option<&Project> {
        self.projects
            .iter()
            .chain(&self.archived)
            .filter(|item| matches_folder(directory, &item.path))
            .max_by_key(|item| item.path.len())
            .map(|item| &item.project)
    }
}

fn matches_folder(directory: &str, path: &str) -> bool {
    let mut directory = paths::display_path(directory).into_owned();
    let mut path = paths::display_path(path).into_owned();
    if cfg!(windows) {
        directory.make_ascii_lowercase();
        path.make_ascii_lowercase();
    }
    // The macOS temporary directory is reported under /var, but project
    // registration resolves its system symlink to /private/var. Keep
    // matching historical paths even after the directory disappears.
    if cfg!(target_os = "macos")
        && ["/var", "/tmp", "/etc"]
            .iter()
            .any(|root| Path::new(&directory).starts_with(root))
    {
        directory.insert_str(0, "/private");
    }
    Path::new(&directory).starts_with(path)
}

impl Host {
    pub(super) fn forget_notifications(&self, id: SurfaceId) {
        lock(&self.work.activity).remove(&id);
        lock(&self.work.since).remove(&id);
        lock(&self.work.seen).remove(&id);
        lock(&self.work.chat).clear_notice(id);
        lock(&self.work.chat).forget_claude(&format!("{}/{}", self.work.key, id.0));
        if let Err(error) = std::fs::remove_file(paths::claude_signal(&self.folder, id))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, session=id.0, "removing Claude signal");
        }
    }

    fn machine(&self) -> Machine {
        let registry = lock(&self.work.registry).clone();
        let surfaces = self.surface_list(&self.lock_surfaces());
        let awaited_by = self.work.jobs.awaited_by();
        let awaits = self.awaits();
        let activity = lock(&self.work.activity);
        let waiting = lock(&self.work.waiting);
        let seen = lock(&self.work.seen);
        let sessions = surfaces
            .into_iter()
            .map(|info| {
                let project = info.project.clone();
                // An idle agent's `deck wait` runs in the background, so
                // `awaits` covers it. Only native agents report those.
                let idle = awaits.contains_key(&info.id)
                    && activity.get(&info.id).is_some_and(|state| state == "idle");
                let state = if !info.running {
                    "ended"
                } else if waiting.contains_key(&info.id) && !idle {
                    "waiting"
                } else if matches!(info.icon, SurfaceIcon::ClaudeCode | SurfaceIcon::Codex) {
                    activity.get(&info.id).map_or("online", String::as_str)
                } else {
                    "running"
                };
                let id = info.id;
                Session {
                    awaits: awaits.get(&id).copied().unwrap_or(Some(false)),
                    seen: seen.contains(&id),
                    ..Session::from_info(info, project, state.to_owned())
                }
            })
            .collect();
        Machine {
            key: self.work.key.clone(),
            name: paths::machine_name(),
            source: registry.source,
            projects: registry.projects,
            sessions,
            awaited_by,
            package: self.work.package.clone(),
        }
    }
    fn directory(&self) -> Directory {
        let paired = self.pairing.identities();
        let local = self.machine();
        let known = lock(&self.work.peers);
        let peers = paired
            .into_iter()
            .map(|(key, name)| {
                let mut peer = known.get(&key).cloned().unwrap_or_else(|| Peer {
                    machine: Machine {
                        key,
                        ..Machine::default()
                    },
                    address: None,
                    online: false,
                    seen: None,
                });
                peer.online = lock(&self.work.heartbeats)
                    .get(&peer.machine.key)
                    .is_some_and(|time| time.elapsed() < std::time::Duration::from_secs(9));
                if peer.machine.name.is_empty() {
                    peer.machine.name = name;
                }
                peer
            })
            .collect();
        Directory { local, peers }
    }
    fn recipient(&self, session: Option<SurfaceId>) -> anyhow::Result<String> {
        let suffix = if let Some(id) = session {
            self.surface(id)?;
            id.0.to_string()
        } else {
            "owner".into()
        };
        Ok(format!("{}/{suffix}", self.work.key))
    }
    fn agent_snapshot(
        &self,
        peer: Option<&str>,
        surface: SurfaceId,
    ) -> anyhow::Result<Box<live::Page>> {
        let request = Box::new(live::Request {
            version: live::VERSION,
            action: live::Action::Read { after: None },
        });
        let Reply::Live(page, _) = self.command(peer, Command::Live { surface, request })? else {
            bail!("missing conversation snapshot")
        };
        Ok(page)
    }

    pub(crate) fn command(&self, peer: Option<&str>, command: Command) -> anyhow::Result<Reply> {
        use Command as C;
        let work = &self.work;
        let local = peer.is_none();
        ensure!(
            local
                || matches!(
                    command,
                    C::Exchange { .. }
                        | C::Machine
                        | C::Git { .. }
                        | C::Project { .. }
                        | C::Archive(_)
                        | C::ChatReceipt(_)
                        | C::Thumbnails { .. }
                        | C::Live { .. }
                        | C::SelectAgentModel { .. }
                        | C::Usage(_)
                        | C::Vocabulary { .. }
                        | C::EditorDictation { .. }
                        | C::Diagnostics(_)
                        | C::Register { .. }
                        | C::Worktree { .. }
                        | C::Open { .. }
                        | C::OpenGeneral(_)
                        | C::Screen(_)
                        | C::Write(..)
                        | C::Rename(..)
                        | C::Close(_)
                        | C::Seen(_)
                        | C::RestartSession { .. }
                        | C::Upgrade(_)
                        | C::KeepAwake(_)
                        | C::Run { .. }
                        | C::Jobs
                        | C::AttributedJobs
                        | C::Overview
                        | C::QuotaHistory(_)
                        | C::Data(deck_protocol::data::Request::List { .. })
                        | C::Inspect(_)
                        | C::Patch {
                            request: deck_protocol::patch::Request::Deliver { .. },
                            ..
                        }
                        | C::Log { .. }
                        | C::Cancel(_)
                        | C::Export { .. }
                        | C::Read { .. }
                        | C::Plan(_)
                        | C::Apply { .. }
                ),
            "local operation only"
        );
        Ok(match command {
            C::RestartSession { id, message } => self.restart_session(id, message)?,
            C::Upgrade(request) => Reply::Upgrade(Box::new(self.upgrade(request)?)),
            C::Shutdown(action) => self.shutdown(action)?,
            #[cfg(any(windows, target_os = "macos"))]
            C::KeepAwake(change) => Reply::KeepAwake(self.keep_awake(change)?),
            #[cfg(not(any(windows, target_os = "macos")))]
            C::KeepAwake(_) => bail!("Deck cannot control the screen on Linux"),
            C::Directory => {
                self.check_commands();
                Reply::Directory(self.directory())
            }
            C::ChatReceipt(key) => {
                let directory = self.directory();
                Reply::ChatReceipt(lock(&work.chat).receipt(&key, &directory)?)
            }
            C::Machine => Reply::Machine(self.machine()),
            C::Usage(provider) => work.usage.read(provider)?,
            C::Git { surface, request } => {
                Reply::Git(Box::new(self.repository(surface, request, local)?))
            }
            C::Project { project, request } => {
                let _guard = work
                    .transfers
                    .try_read()
                    .map_err(|_| anyhow::anyhow!("registration or sync in progress"))?;
                let reply = self.project_action(&work.checkout(&project)?, request)?;
                if let Reply::Job(job) = &reply {
                    self.broadcast(&deck_protocol::HostMessage::ProjectRun(Box::new(
                        job.clone(),
                    )));
                }
                reply
            }
            C::Diagnostics(request) => {
                Reply::Text(request.at(self.folder.parent().context("missing state directory")?)?)
            }
            C::Archive(request) => {
                let mut reply = self.archive_request(request)?;
                let rows = match &mut reply {
                    Reply::ArchiveRows(rows) => rows,
                    Reply::Conversation(page) => &mut page.messages,
                    _ => return Ok(reply),
                };
                for row in rows {
                    if row.role == "You" {
                        self.annotate_inbox(&mut row.text);
                    }
                }
                reply
            }
            C::Thumbnails { key, hashes } => Reply::Thumbnails(
                crate::session::live::images::thumbnails(&self.folder, &key, &hashes)?,
            ),
            C::EditorDictation { surface, edit } => {
                let inserting = edit.is_some();
                let ticket = self.surface(surface)?.program.dictate(edit)?;
                if inserting && ticket.is_some() {
                    Reply::Done
                } else {
                    Reply::EditorTicket(ticket)
                }
            }
            C::Vocabulary { project } => {
                let _guard = work
                    .transfers
                    .try_read()
                    .map_err(|_| anyhow::anyhow!("registration or sync in progress"))?;
                let checkout = work.checkout(&project)?;
                let root = transfer::root(&checkout)?;
                if !projects::deck_directory(&root)? {
                    return Ok(Reply::Text(String::new()));
                }
                let file = transfer::bounded_contents(&root, ".deck/dictionary.txt", 16 * 1024)?;
                Reply::Text(String::from_utf8(
                    file.map_or_else(Vec::new, |(bytes, _)| bytes),
                )?)
            }
            C::SelectAgentModel {
                surface,
                launch,
                selection,
            } => {
                let page = self.agent_snapshot(peer, surface)?;
                ensure!(page.launch == launch, "conversation restarted");
                let agent = page
                    .state
                    .and_then(|state| state.agent)
                    .context("no native agent session")?;
                ensure!(
                    selection.available(launch.provider, &agent.models),
                    "model or reasoning effort is unavailable"
                );
                let mut choices = lock(&work.selections);
                let mut updated = choices.clone();
                updated.insert(surface, selection);
                save(&self.folder.join("agent-models.json"), &updated)?;
                *choices = updated;
                Reply::Done
            }
            C::Live {
                surface,
                mut request,
            } => {
                use deck_protocol::live::{Action, AgentAction, Decision};
                deck_protocol::live::check_version(request.version)?;
                ensure!(
                    !matches!(
                        request.action,
                        Action::Control {
                            command: AgentAction::Inbox(..),
                            ..
                        }
                    ),
                    "only the host can acknowledge inbox notices"
                );
                // Resolve the agent ID locally, including Codex IDs learned
                // after launch. Never take a draft path from a viewer.
                let (running, conversation) = {
                    let surfaces = self.lock_surfaces();
                    let running = surfaces
                        .get(&surface)
                        .context("session is not running")?
                        .clone();
                    let saved = self.lock_saved();
                    let record = saved
                        .surfaces
                        .iter()
                        .find(|s| s.id == surface)
                        .context("session closed")?;
                    ensure!(agent_of(&record.kind).is_some(), "not an agent session");
                    // Older detached owners share the Codex wire format but
                    // close the socket on an unknown postcard discriminant.
                    ensure!(
                        record.kind == deck_protocol::SurfaceKind::Claude
                            || !matches!(
                                request.action,
                                Action::Control {
                                    command: AgentAction::Queue(_),
                                    ..
                                } | Action::Answer {
                                    decision: Decision::ClaudeReply(_),
                                    ..
                                }
                            ),
                        "this action requires native Claude"
                    );
                    (
                        running,
                        match &record.agent_session {
                            Some(id) => id.clone(),
                            None if record.kind == deck_protocol::SurfaceKind::Codex
                                && matches!(
                                    request.action,
                                    deck_protocol::live::Action::Read { .. }
                                ) =>
                            {
                                String::new()
                            }
                            None => anyhow::bail!("waiting for agent identity"),
                        },
                    )
                };
                let bind = conversation.is_empty();
                // Older viewers omit the choice when it matched the last
                // acknowledgement. Only explicit choices can supersede a
                // saved preference. Queue and Steer keep the active turn.
                let selection = match &mut request.action {
                    Action::Control {
                        command: AgentAction::Send { selection, .. },
                        ..
                    } => Some(selection),
                    Action::Compose(edit) => edit.submit.as_mut().map(|s| &mut s.selection),
                    _ => None,
                };
                if let Some(selection @ None) = selection {
                    *selection = lock(&work.selections).get(&surface).cloned();
                }
                let mut page = {
                    let reading =
                        matches!(request.action, Action::Read { .. } | Action::Older { .. });
                    let _delivery = (!reading).then(|| lock(&running.deliveries));
                    running.program.live(conversation, request)?
                };
                for entry in &mut page.entries {
                    if let live::Event::Item {
                        kind: live::ItemKind::User,
                        text,
                        ..
                    } = &mut entry.event
                    {
                        self.annotate_inbox(text);
                    }
                }
                if bind {
                    // The owner's asynchronous status event must commit the thread
                    // identity before any viewer can submit the first message.
                    ensure!(
                        self.lock_saved().surfaces.iter().any(|s| s.id == surface
                            && s.agent_session.as_ref() == Some(&page.launch.conversation)),
                        "Starting agent…"
                    );
                }
                // Keep preferences outside the detached owner's wire format. Even
                // unchanged polls must reflect a selection made on another client.
                let selection = lock(&work.selections).get(&surface).cloned();
                Reply::Live(page, selection)
            }
            C::File(_) => bail!("file commands require a session"),
            C::Bind { key, address } => {
                self.remember_address(&key, address)?;
                Reply::Done
            }
            C::History(clock) => Reply::Messages(lock(&work.chat).missing(&clock)),
            C::HomeHistory { clock, archived } => {
                let chat = lock(&work.chat);
                Reply::HomeHistory {
                    messages: chat.missing(&clock),
                    participants: chat.archived(archived),
                }
            }
            C::Exchange { update, known } => {
                let key = peer.context("expected a remote host")?;
                self.receive(key, update.machine, update.messages)?;
                Reply::Exchange(Box::new(self.update(Some(&update.clock), known)?))
            }
            C::SetSource(path) => {
                let source = projects::folder(Path::new(&path))?;
                // Preparation drops the registry lock while launching the
                // job but still owns the registry snapshot until handoff.
                let _guard = work
                    .transfers
                    .try_read()
                    .map_err(|_| anyhow::anyhow!("registration or sync in progress"))?;
                let mut registry = lock(&work.registry);
                ensure!(
                    !registry
                        .projects
                        .iter()
                        .chain(&registry.archived)
                        .any(|p| Path::new(&source).starts_with(&p.path)),
                    "source cannot be a project or inside one"
                );
                let mut updated = registry.clone();
                updated.source = Some(source);
                save(&self.folder.join("projects.json"), &updated)?;
                *registry = updated;
                Reply::Done
            }
            C::Worktree { project, request } => {
                use deck_protocol::worktree::Request;
                ensure!(
                    local
                        || !matches!(
                            request,
                            Request::Provision
                                | Request::Prepare { .. }
                                | Request::Claim { .. }
                                | Request::RetireSpare
                                | Request::Integrate { .. }
                                | Request::FetchPrimary
                                | Request::ArchiveData { .. }
                        ),
                    "publish from the owning machine"
                );
                self.worktree(&project, request)?
            }
            C::Register {
                project,
                path,
                clone,
            } => {
                let mut updated = lock(&work.registry).clone();
                let original = updated.clone();
                let item = updated.register(project, path, clone, local)?;
                let _guard = work
                    .transfers
                    .try_write()
                    .map_err(|_| anyhow::anyhow!("registration blocked by an active transfer"))?;
                let mut registry = lock(&work.registry);
                ensure!(
                    *registry == original,
                    "project list changed during registration, retry"
                );
                save(&self.folder.join("projects.json"), &updated)?;
                *registry = updated;
                Reply::Checkout(item)
            }
            C::OpenGeneral(kind) => Reply::Opened(self.open(&kind, crate::home_folder()?)?),
            C::Open { project, kind } => {
                let _guard = work
                    .transfers
                    .try_read()
                    .map_err(|_| anyhow::anyhow!("registration or sync in progress"))?;
                let item = work.checkout(&project)?;
                Reply::Opened(
                    self.open(
                        &kind,
                        dunce::simplified(Path::new(&item.path))
                            .display()
                            .to_string(),
                    )?,
                )
            }
            C::Screen(id) if self.surface(id)?.program.info().kind.native() => {
                let page = self.agent_snapshot(peer, id)?;
                let lines = live::messages(&page.entries)
                    .into_iter()
                    .map(|message| format!("{}\n{}", message.role, message.text))
                    .collect::<Vec<_>>();
                Reply::Text(lines.join("\n\n"))
            }
            C::Screen(id) => Reply::Text(self.surface(id)?.program.screen_text()?),
            C::Write(id, text) => {
                let program = self.surface(id)?;
                ensure!(
                    program.program.info().icon == SurfaceIcon::Terminal,
                    "write targets shell terminals only"
                );
                program.program.paste(&text)?;
                Reply::Done
            }
            C::Close(id) => {
                self.close(id)?;
                Reply::Done
            }
            C::Seen(id) => {
                let surfaces = self.lock_surfaces();
                ensure!(surfaces.contains_key(&id), "session not running");
                lock(&work.seen).insert(id);
                Reply::Done
            }
            C::Rename(id, name) => {
                self.rename(id, &name)?;
                Reply::Done
            }
            C::Run {
                project,
                arguments,
                seconds,
                origin,
                description,
                service,
            } => {
                let _guard = work
                    .transfers
                    .try_read()
                    .map_err(|_| anyhow::anyhow!("registration or sync in progress"))?;
                let item = work.checkout(&project)?;
                let _permit = self.job_permit()?;
                Reply::Job(work.jobs.start(
                    &item,
                    &arguments,
                    seconds,
                    None,
                    jobs::Purpose {
                        origin,
                        description,
                        service,
                    },
                )?)
            }
            C::Jobs => Reply::Jobs(work.jobs.list()?),
            C::AttributedJobs => Reply::Jobs(work.jobs.attributed()?),
            C::Overview => Reply::Overview(Box::new(self.overview()?)),
            C::Data(request) => self.agent_data(request)?,
            C::QuotaHistory(days) => Reply::QuotaHistory(Box::new(self.quota_history(days)?)),
            C::Patch { project, request } => self.patch(&project, request, local)?,
            C::Inspect(project) => {
                let item = work.checkout(&project)?;
                Reply::CheckoutStatus(Box::new(git::inspect(Path::new(&item.path))?))
            }
            C::Log { job, offset } => work.jobs.log(&job, offset)?,
            C::Cancel(job) => {
                work.jobs.cancel(&job)?;
                Reply::Done
            }
            C::Export { .. } | C::Read { .. } | C::Plan(_) | C::Apply { .. } => {
                self.files(peer.unwrap_or(&work.key), command)?
            }
            C::Send { session, to, text } => {
                let sender = self.recipient(session)?;
                let directory = self.directory();
                let to = directory.resolve(&to)?;
                let (mentions, broadcast) = chat::mentions(&directory, &sender, &to, &text)?;
                let mut chat = lock(&work.chat);
                let sequence = chat
                    .clock
                    .get(&work.key)
                    .copied()
                    .unwrap_or_default()
                    .checked_add(1)
                    .context("message numbers exhausted")?;
                let message = Message {
                    origin: work.key.clone(),
                    sequence,
                    time: now(),
                    sender,
                    to,
                    text,
                    mentions,
                    broadcast,
                };
                chat.insert(message.clone(), true)?;
                work.messages.notify_all();
                Reply::Messages(vec![message])
            }
            C::Await {
                session,
                milliseconds,
            } => {
                ensure!((1..=5000).contains(&milliseconds), "invalid wait");
                let recipient = self.recipient(session)?;
                let claude = session.is_some_and(|id| {
                    self.surface(id).is_ok_and(|surface| {
                        agent_of(&surface.program.info().kind) == Some(Agent::Claude)
                    })
                });
                if let Some(id) = session {
                    *lock(&work.waiting).entry(id).or_default() += 1;
                }
                let (mut chat, _timeout) = work
                    .messages
                    .wait_timeout_while(
                        lock(&work.chat),
                        std::time::Duration::from_millis(milliseconds),
                        |chat| !chat.has_unread(&recipient),
                    )
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(id) = session {
                    let mut waiting = lock(&work.waiting);
                    if let Some(count) = waiting.get_mut(&id) {
                        *count -= 1;
                        if *count == 0 {
                            waiting.remove(&id);
                        }
                    }
                }
                let messages = chat.inbox(&recipient, true, false, None)?;
                if claude && !messages.is_empty() {
                    chat.defer_claude(&recipient);
                }
                Reply::Messages(messages)
            }
            C::Inbox {
                session,
                unread,
                all,
                after,
            } => {
                ensure!(
                    !all || session.is_none(),
                    "all conversations are visible to the Captain in Deck Home"
                );
                let id = self.recipient(session)?;
                Reply::Messages(lock(&work.chat).inbox(&id, unread, all, after.as_deref())?)
            }
            C::Acknowledge { session, ids } => {
                self.acknowledge(session, ids)?;
                Reply::Done
            }
            C::Subscribe {
                session,
                room,
                enabled,
            } => {
                let id = self.recipient(session)?;
                let target = self.directory().resolve(&room)?;
                lock(&work.chat).subscribe(id, target, enabled)?;
                Reply::Done
            }
            C::Activity { session, state } => {
                self.surface(session)?;
                if !matches!(state.as_str(), "working" | "idle" | "approval" | "online") {
                    bail!("unknown activity")
                }
                self.activity(session, state)?;
                Reply::Done
            }
            C::ClaimClaudeNotice { session, displayed } => {
                let kind = self.surface(session)?.program.info().kind;
                ensure!(
                    agent_of(&kind) == Some(Agent::Claude),
                    "expected a Claude tab"
                );
                ensure!(
                    displayed
                        .as_ref()
                        .is_none_or(|ids| ids.len() <= chat::INBOX_PAGE),
                    "too many message ids"
                );
                let recipient = format!("{}/{}", work.key, session.0);
                let mut chat = lock(&work.chat);
                if kind.native() {
                    // The CLI confirms a successful wait for either type of
                    // Claude tab. Only a terminal can claim a file wake.
                    let displayed = displayed.context("native sessions do not use file notices")?;
                    chat.confirm_wait(&recipient, &displayed)?;
                    return Ok(Reply::ClaudeNotice(true));
                }
                Reply::ClaudeNotice(
                    (displayed.is_some() || delivery::available(work, session))
                        && chat.claim_claude(&recipient, displayed.as_deref()),
                )
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::control::Project;

    #[test]
    fn worktree_publication_excludes_source_changes() {
        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) =
            crate::tests::test_host(folder.path(), crate::tests::ExitsWhenTold(sender));
        let change = || {
            host.command(
                None,
                Command::SetSource(folder.path().display().to_string()),
            )
        };
        let guard = host.work.transfers.try_write().unwrap();
        assert!(change().is_err());
        assert!(lock(&host.work.registry).source.is_none());
        drop(guard);
        change().unwrap();
    }

    #[test]
    fn new_claude_variants_never_reach_a_surviving_terminal_owner() {
        use deck_protocol::live::{
            Action, AgentAction, Decision, Launch, Provider, Request, VERSION,
        };
        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) =
            crate::tests::test_host(folder.path(), crate::tests::ExitsWhenTold(sender));
        let surface = host
            .open(
                &deck_protocol::SurfaceKind::Terminal {
                    program: Some("./claude".into()),
                    arguments: Vec::new(),
                },
                folder.path().display().to_string(),
            )
            .unwrap();
        host.lock_saved().surfaces[0].kind = deck_protocol::SurfaceKind::Terminal {
            program: Some("./claude".into()),
            arguments: Vec::new(),
        };
        let launch = Launch {
            provider: Provider::Claude,
            generation: "prior".into(),
            conversation: "original".into(),
        };
        for action in [
            Action::Control {
                launch: launch.clone(),
                revision: 0,
                command: AgentAction::Queue("next".into()),
            },
            Action::Answer {
                launch,
                ticket: 1,
                decision: Decision::ClaudeReply("yes".into()),
            },
        ] {
            let error = host
                .command(
                    None,
                    Command::Live {
                        surface,
                        request: Box::new(Request {
                            version: VERSION,
                            action,
                        }),
                    },
                )
                .unwrap_err();
            assert!(
                error.to_string().contains("requires native Claude"),
                "{error:#}"
            );
        }
    }

    #[test]
    fn a_native_session_on_a_network_share_matches_its_registered_project() {
        assert!(matches_folder(
            r"\\server\share\repo",
            r"\\?\UNC\server\share\repo"
        ));
    }

    #[test]
    fn home_keeps_final_local_and_remote_chat_labels_after_restart() {
        let folder = tempfile::tempdir().unwrap();
        let key = "ab".repeat(32);
        std::fs::write(
            folder.path().join("peers.json"),
            serde_json::json!([{"key":key,"machine":"peer"}]).to_string(),
        )
        .unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) =
            crate::tests::test_host(folder.path(), crate::tests::ExitsWhenTold(sender));
        let id = host
            .open(
                &deck_protocol::SurfaceKind::Terminal {
                    program: None,
                    arguments: vec![],
                },
                folder.path().display().to_string(),
            )
            .unwrap();
        let mut peer = Machine {
            key: key.clone(),
            name: "peer".into(),
            ..Machine::default()
        };
        let empty = peer.clone();
        let mut session = host.machine().sessions.remove(0);
        session.title = "Remote".into();
        peer.sessions.push(session);
        host.receive(&key, Some(peer), vec![]).unwrap();
        let to = format!("{key}/{}", id.0);
        host.command(
            None,
            Command::Send {
                session: Some(id),
                to: to.clone(),
                text: "Question".into(),
            },
        )
        .unwrap();
        host.rename(id, "Final name").unwrap();
        host.close(id).unwrap();
        let directory = folder.path().join("directory.json");
        std::fs::remove_file(&directory).unwrap();
        std::fs::create_dir(&directory).unwrap();
        assert!(host.receive(&key, Some(empty.clone()), vec![]).is_err());
        std::fs::remove_dir(&directory).unwrap();
        // Directory and chat advance independently. A gap in this page
        // must still leave the final label of the closed session.
        let out_of_order = Message {
            origin: key.clone(),
            sequence: 2,
            time: now(),
            sender: to.clone(),
            to: "#global".into(),
            mentions: vec![],
            broadcast: vec![],
            text: "Delayed".into(),
        };
        assert!(
            host.receive(&key, Some(empty.clone()), vec![out_of_order])
                .is_err()
        );
        host.receive(&key, Some(empty), vec![]).unwrap();
        drop(host);

        let (host, _events) =
            crate::tests::test_host(folder.path(), crate::starter::ProgramStarter);
        let history = |archived| Command::HomeHistory {
            clock: BTreeMap::new(),
            archived,
        };
        assert!(host.command(Some(&key), history(0)).is_err());
        let Reply::HomeHistory {
            messages,
            participants,
        } = host.command(None, history(0)).unwrap()
        else {
            panic!("expected history");
        };
        assert_eq!(participants.len(), 2);
        assert_eq!(participants[0].address, messages[0].sender);
        assert_eq!(participants[0].title, "Final name");
        assert_eq!(participants[1].address, to);
        assert_eq!(participants[1].title, "Remote");
        assert_eq!(
            host.command(None, history(2)).unwrap(),
            Reply::HomeHistory {
                messages,
                participants: vec![],
            }
        );
    }

    #[test]
    fn changed_origin_blocks_jobs_and_session_launches() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("project");
        std::fs::create_dir(&repo).unwrap();
        projects::git(&repo, &["init", "-q"]).unwrap();
        projects::git(&repo, &["remote", "add", "origin", "https://example.org/a"]).unwrap();
        let host_dir = temp.path().join("host");
        std::fs::create_dir(&host_dir).unwrap();
        let (host, _events) = crate::tests::test_host(&host_dir, crate::starter::ProgramStarter);
        let id = uuid::Uuid::new_v4().to_string();
        host.command(
            None,
            Command::Register {
                project: Project {
                    id: id.clone(),
                    worktree: uuid::Uuid::new_v4().to_string(),
                    name: "project".to_owned(),
                    remote: None,
                },
                path: Some(repo.display().to_string()),
                clone: false,
            },
        )
        .unwrap();
        let Reply::Shutdown(request) = host
            .shutdown(deck_protocol::control::Shutdown::Begin)
            .unwrap()
        else {
            panic!()
        };
        let run = Command::Run {
            service: false,
            project: id.clone(),
            arguments: vec!["git".into(), "--version".into()],
            seconds: 5,
            origin: None,
            description: None,
        };
        assert!(
            host.command(None, run.clone())
                .unwrap_err()
                .to_string()
                .contains("Shutdown pending")
        );
        host.shutdown(deck_protocol::control::Shutdown::Cancel(request.ticket))
            .unwrap();
        projects::git(
            &repo,
            &["remote", "set-url", "origin", "https://example.org/b"],
        )
        .unwrap();
        for command in [
            run,
            Command::Open {
                project: id,
                kind: deck_protocol::SurfaceKind::Terminal {
                    program: Some("git".into()),
                    arguments: vec!["--version".into()],
                },
            },
        ] {
            assert!(
                host.command(None, command)
                    .unwrap_err()
                    .to_string()
                    .contains("origin differs")
            );
        }
    }
}

//! The Deck host: owns this machine's surfaces and serves them to clients.
//!
//! Usage: `deck-host [address]`, listening on `0.0.0.0:7711` by default.
//! Every connection is encrypted and authenticated (`deck_protocol::secure`):
//! the host serves its own machine's client and machines paired with it
//! (`pairing.rs`). On its own machine, `deck-host pairing [address]` lists
//! the machines waiting to pair and the paired ones, `deck-host approve
//! <code> [address]` pairs one and `deck-host unpair <name or key prefix>
//! [address]` unpairs one. `deck-host list [address]` prints each surface
//! (id, kind, running or ended, title, folder; tab-separated) and `deck-host
//! screen <id> [address]` a surface's visible screen as text, to check what
//! clients show without a screenshot.
//! Surfaces outlive clients: a client that disconnects and returns finds its
//! terminals and editors as it left them. They outlive the host too: it
//! saves them (`state.rs`) and brings them back when it starts.

mod admission;
mod agents;
mod discovery;
mod files;
mod host_lock;
mod keys;
mod neovim;
mod pairing;
mod platform;
mod session;
mod starter;
mod state;
mod surface;
mod terminal;
mod views;
mod workbench;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufReader, BufWriter, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use deck_protocol::secure::{
    self, DeadlineStream, Identity, NotEncrypted, SecureReader, SecureWriter,
};
use deck_protocol::{
    ClientMessage, DEFAULT_LISTEN, Grid, HostMessage, PROTOCOL_VERSION, PairedMachine,
    PairingRequest, Style, SurfaceIcon, SurfaceId, SurfaceInfo, SurfaceKind, paths,
};

use crate::admission::{Admission, HANDSHAKE_TIMEOUT, UntrustedConnections};
use crate::agents::Agent;
use crate::state::{CodexLink, SavedState, SavedSurface};
use crate::surface::{Notifier, Surface, SurfaceEvent};

/// How long a channel wait lasts before checking whether to stop.
const WAIT: Duration = Duration::from_secs(1);

/// How often changed terminal output is saved. What a crash loses is at most
/// this much output; writing more often costs disk writes for nothing.
const SAVE_INTERVAL: Duration = Duration::from_secs(5);

/// How long the publisher gathers changes after the first one before sending
/// grids. A program's output arrives in bursts of reads; one grid for the
/// burst is cheaper than one per read, and the delay stays below a frame.
const COALESCE: Duration = Duration::from_millis(3);

/// The shortest time between two rounds of frames to one client: 60 a
/// second, about as fast as a screen shows them.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// The largest `Hello` read from a connection not yet trusted.
const MAX_HELLO_BYTES: u32 = 1024;

fn main() -> anyhow::Result<()> {
    if deck_crash::monitor_mode("host") {
        #[cfg(feature = "test-support")]
        if let Some(test_only_finished) = std::env::var_os("DECK_TEST_MONITOR_FINISHED") {
            std::fs::write(test_only_finished, [])?;
        }
        return Ok(());
    }
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.first().map(String::as_str) {
        Some("--job") => {
            return workbench::own_job(arguments.get(1).context("missing job id")?);
        }
        #[cfg(any(windows, target_os = "macos"))]
        Some("--screen") => return workbench::screen::run(),
        Some("--update") => {
            return workbench::update::run(arguments.get(1).context("missing update id")?);
        }
        Some("--session") => {
            return session::run(SurfaceId(
                arguments.get(1).context("missing session id")?.parse()?,
            ));
        }
        Some("approve") => {
            let code = arguments
                .get(1)
                .context("usage: deck-host approve <code> [address]")?;
            return command_line(
                arguments.get(2),
                &ClientMessage::ApprovePairing { code: code.clone() },
            );
        }
        Some("pairing") => {
            return command_line(arguments.get(1), &ClientMessage::ListPairings);
        }
        Some("list") => {
            return command_line(arguments.get(1), &ClientMessage::ListSurfaces);
        }
        Some("screen") => {
            let surface = arguments
                .get(1)
                .and_then(|id| id.parse::<u64>().ok())
                .context(
                    "usage: deck-host screen <surface id, as deck-host list shows> [address]",
                )?;
            return command_line(
                arguments.get(2),
                &ClientMessage::SurfaceScreen {
                    surface: SurfaceId(surface),
                },
            );
        }
        Some("unpair") => {
            let machine = arguments
                .get(1)
                .context("usage: deck-host unpair <machine name or key prefix> [address]")?;
            return command_line(
                arguments.get(2),
                &ClientMessage::Unpair {
                    machine: machine.clone(),
                },
            );
        }
        _ => {}
    }
    let address = arguments
        .first()
        .cloned()
        .unwrap_or_else(|| DEFAULT_LISTEN.to_owned());
    // First, before anything is restored, and held until the host exits:
    // a second host on this state folder would run every surface twice.
    let host_dir = paths::host_dir()?;
    let _host_lock = host_lock::acquire(&host_dir)?;
    deck_crash::init_log("host");
    // Right after the lock, and only by its holder, so the id is never a
    // refused host's, and a second host's refusal and `xtask`'s stop name
    // this one even while it is still starting (the login shell on macOS
    // takes seconds).
    if let Err(error) = paths::write_pid_file(&host_dir, "host.pid") {
        tracing::warn!(
            error = format!("{error:#}"),
            "could not record the host's process id"
        );
    }
    let monitor = Arc::new(deck_crash::start("host").map_err(|error| {
        tracing::error!(error = format!("{error:#}"), "starting crash reporting");
        error
    })?);
    // Before any surface opens, saved ones included: they all start with it.
    platform::init();
    // Loaded before listening, so a client that connects as soon as the
    // address is printed finds the identity file already made.
    let identity = Identity::load_or_create().context("loading this machine's identity")?;
    let listener =
        TcpListener::bind(&address).with_context(|| format!("listening on {address}"))?;
    let bound = listener.local_addr().context("reading the bound address")?;
    // The one line on stdout, so a caller that asked for port 0 learns the
    // port. The rotating log is separate. Not `println!`: stdout is usually
    // host-start.log, and `println!` panics when a full disk refuses it.
    if let Err(error) = writeln!(std::io::stdout(), "listening on {bound}") {
        tracing::warn!(%error, "printing the bound address");
    }
    if discovery::announces(bound) {
        discovery::start(&deck_protocol::discovery::Announcement {
            machine: paths::machine_name(),
            public_key: identity.public_key().to_vec(),
            port: bound.port(),
            protocol_version: PROTOCOL_VERSION,
        })?;
    }

    // Loaded after the bind, so a second host refused the port never starts
    // a copy of every surface.
    let saved = state::load(&host_dir)?;
    let (events, event_receiver) = mpsc::channel();
    let work = workbench::Workbench::load(&host_dir, &identity)?;
    let host = Arc::new(Host {
        monitor: Arc::downgrade(&monitor),
        work,
        identity,
        pairing: pairing::Pairing::load_from(host_dir.join("peers.json"))?,
        folder: host_dir,
        starter: Box::new(starter::ProgramStarter),
        surfaces: Mutex::new(BTreeMap::new()),
        clients: Mutex::new(HashMap::new()),
        saved: Mutex::new(saved),
        events,
    });
    host.restore();
    host.restore_notices();
    workbench::start(&host)?;
    workbench::update::watch(&host)?;
    let publisher_host = Arc::clone(&host);
    std::thread::Builder::new()
        .name("publisher".to_owned())
        .spawn(move || publish(&publisher_host, &event_receiver))
        .context("starting the publisher thread")?;
    let saver_host = Arc::clone(&host);
    std::thread::Builder::new()
        .name("saver".to_owned())
        .spawn(move || save_output_periodically(&saver_host))
        .context("starting the saver thread")?;

    let untrusted = UntrustedConnections::default();
    let mut refusing = false;
    let mut next_client = 1_u64;
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                tracing::warn!(%error, "could not accept a connection");
                continue;
            }
        };
        let place = match stream.peer_addr().map(|peer| untrusted.admit(peer)) {
            Ok(Admission::Local) => None,
            Ok(Admission::Untrusted(place)) => {
                if refusing {
                    tracing::info!("accepting connections from other machines again");
                    refusing = false;
                }
                Some(place)
            }
            Ok(Admission::Full) => {
                // Logged once, not per connection: a flood would fill the log.
                if !refusing {
                    tracing::warn!(
                        "too many connections from other machines are still in the handshake; refusing more until they finish"
                    );
                    refusing = true;
                }
                continue;
            }
            Err(error) => {
                tracing::warn!(%error, "could not read a connection's address");
                continue;
            }
        };
        let client = next_client;
        next_client += 1;
        let host = Arc::clone(&host);
        let spawned = std::thread::Builder::new()
            .name(format!("client-{client}"))
            .spawn(move || {
                let mut trusted = false;
                let result = serve(&host, &stream.into(), client, place, &mut trusted);
                host.lock_clients().remove(&client);
                if !trusted {
                    // Anyone on the network can open connections that fail
                    // the handshake, as fast as they like: logging each
                    // would let them fill the log.
                    if let Err(error) = result {
                        tracing::debug!(
                            client,
                            error = format!("{error:#}"),
                            "a connection ended before it was trusted"
                        );
                    }
                    return;
                }
                if let Err(error) = result {
                    tracing::warn!(
                        client,
                        error = format!("{error:#}"),
                        "client connection failed"
                    );
                }
                tracing::info!(client, "client disconnected");
            });
        if let Err(error) = spawned {
            tracing::error!(%error, "could not start a client thread");
        }
    }
    Ok(())
}

struct Host {
    monitor: Weak<deck_crash::Guard>,
    work: workbench::Workbench,
    identity: Identity,
    pairing: pairing::Pairing,
    /// The host state folder (`host/` in the state folder): its saved
    /// surfaces, their output and its paired machines. The host reads and
    /// writes there only, so a test runs a host on a folder of its own.
    folder: PathBuf,
    /// How a surface's program starts; replaced in tests.
    starter: Box<dyn starter::SurfaceStarter>,
    /// The surfaces whose programs are running.
    surfaces: Mutex<BTreeMap<SurfaceId, Arc<RunningSurface>>>,
    clients: Mutex<HashMap<u64, Client>>,
    /// Every surface not closed from a client, running or not, as saved.
    saved: Mutex<SavedState>,
    events: Sender<SurfaceEvent>,
}

struct RunningSurface {
    launch: Arc<()>,
    program: Arc<dyn Surface>,
    // Keep a resize and its input together even when two clients type
    // concurrently. A slow PTY must not hold up another surface.
    sizing: Mutex<Sizing>,
    /// Held while an agent gets a message or another change, so a restart
    /// that finds it idle can stop it before the next one is accepted.
    /// Taken after the surface map, never before it.
    deliveries: Mutex<()>,
}

#[derive(Default)]
struct Sizing {
    owner: Weak<views::ClientViews>,
    applied: Option<(u16, u16)>,
}

impl RunningSurface {
    fn input(
        &self,
        id: SurfaceId,
        views: &Arc<views::ClientViews>,
        events: &Sender<SurfaceEvent>,
        take: bool,
        send: impl FnOnce(&dyn Surface) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut sizing = self.sizing.lock().unwrap_or_else(PoisonError::into_inner);
        // A passive resize only takes over if the last user went away.
        // The weak reference does not keep a disconnected client's grids.
        if !take
            && let Some(owner) = sizing.owner.upgrade()
            && !Arc::ptr_eq(&owner, views)
            && owner.shows(id)
        {
            return Ok(());
        }
        if let Some(size) = views.size(id)
            && sizing.applied != Some(size)
        {
            self.program.resize(size.0, size.1)?;
            sizing.applied = Some(size);
            // A quiet shell may never write in response to a resize.
            events
                .send(SurfaceEvent::Changed(id))
                .context("publishing a resize")?;
        }
        // Tab activation can precede its first layout. Reserve ownership
        // even if the dimensions will arrive on the next frame.
        sizing.owner = Arc::downgrade(views);
        send(self.program.as_ref())
    }
}

/// What a client's writer thread is asked to send: a message, or the frames
/// of its views that changed (`views.rs`), which it builds when it gets to
/// them.
enum Outgoing {
    Message(HostMessage),
    Frames,
}

struct Client {
    sender: Sender<Outgoing>,
    /// What this client is shown of each surface it attached.
    views: Arc<views::ClientViews>,
    /// The other machine's key in hex, or `None` for this machine's own
    /// client: unpairing a machine finds its connections by it.
    peer_key: Option<String>,
    /// The connection, for ending it when its machine is unpaired.
    stream: secure::SharedStream,
}

impl Host {
    fn lock_surfaces(&self) -> std::sync::MutexGuard<'_, BTreeMap<SurfaceId, Arc<RunningSurface>>> {
        self.surfaces.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_clients(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Client>> {
        self.clients.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn surface(&self, id: SurfaceId) -> anyhow::Result<Arc<RunningSurface>> {
        self.lock_surfaces()
            .get(&id)
            .cloned()
            .with_context(|| format!("there is no surface {}", id.0))
    }

    fn broadcast(&self, message: &HostMessage) {
        for client in self.lock_clients().values() {
            // A client whose writer stopped is being removed by its own
            // thread; it no longer needs messages.
            let _unsent = client
                .sender
                .send(Outgoing::Message(message.clone()))
                .is_err();
        }
    }

    fn lock_saved(&self) -> std::sync::MutexGuard<'_, SavedState> {
        self.saved.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Saves the host's state; a failure is logged, since the running
    /// surfaces are unaffected and the next change saves again.
    fn persist(&self, saved: &SavedState) {
        persist_in(&self.folder, saved);
    }

    /// Opens a surface and tells every client about it.
    fn open(&self, kind: &SurfaceKind, directory: String) -> anyhow::Result<SurfaceId> {
        if let SurfaceKind::Terminal { arguments, .. } = kind
            && let Some(agent) = agent_of(kind)
        {
            anyhow::ensure!(
                arguments.is_empty(),
                "Agent sessions use native controls, terminal arguments are unsupported"
            );
            return self.open(&agent.kind(), directory);
        }
        let directory = if *kind == SurfaceKind::Files {
            files::directory(Path::new(&directory))?
        } else {
            directory
        };
        self.validate_document(kind, &directory)?;
        // Keep Welcome and Close from seeing a saved but not yet started tab.
        let mut surfaces = self.lock_surfaces();
        let scope = Some(self.work.launch_scope(&directory)?);
        let saved = self.lock_saved();
        if matches!(
            kind,
            SurfaceKind::Output
                | SurfaceKind::Git { .. }
                | SurfaceKind::Markdown { .. }
                | SurfaceKind::Subagent { .. }
        ) && let Some(existing) = saved.surfaces.iter().find(|record| {
            // A sub-agent's title can change while it runs; the view is
            // the same one.
            let same = match (&record.kind, kind) {
                (
                    SurfaceKind::Subagent { parent, agent, .. },
                    SurfaceKind::Subagent {
                        parent: wanted_parent,
                        agent: wanted_agent,
                        ..
                    },
                ) => parent == wanted_parent && agent == wanted_agent,
                (existing, wanted) => existing == wanted,
            };
            // Output follows the project's jobs even when its checkout
            // moves or another project registers the original folder.
            same && record.scope == scope
                && (*kind == SurfaceKind::Output || record.directory == directory)
        }) {
            return Ok(existing.id);
        }
        let id = SurfaceId(saved.next_surface.max(1));
        let agent = agent_of(kind);
        let record = SavedSurface {
            id,
            kind: kind.clone(),
            scope,
            directory,
            title: default_title(kind),
            agent_session: agent.and_then(Agent::new_session),
            forked_from: None,
            resumed: false,
            codex_link: (agent == Some(Agent::Codex)).then_some(CodexLink::Waiting),
            opened_at: agents::now(),
            custom_title: None,
            ended_at: None,
        };
        self.start_and_announce(&mut surfaces, saved, &record)
    }

    fn start_and_announce(
        &self,
        surfaces: &mut BTreeMap<SurfaceId, Arc<RunningSurface>>,
        mut saved: std::sync::MutexGuard<'_, SavedState>,
        record: &SavedSurface,
    ) -> anyhow::Result<SurfaceId> {
        self.work.allow_start()?;
        let id = record.id;
        anyhow::ensure!(
            id.0 != 0 && !saved.surfaces.iter().any(|s| s.id == id),
            "invalid or already open session number {}",
            id.0
        );
        // Save before starting. The publisher needs the record even for an
        // immediate exit, and a restart must never reuse an announced id.
        // A resumed agent can reclaim an older id from the archive.
        let previous = saved.next_surface;
        // Only a new tab or fork can authorize a transcript-free launch.
        // Restoring a submitted tab must never recreate this marker.
        if record.kind == SurfaceKind::Claude && !record.resumed {
            let thread = record
                .agent_session
                .as_deref()
                .context("missing Claude identity")?;
            paths::write_atomically(&session::pristine(&self.folder, id), thread.as_bytes())?;
        }
        saved.next_surface =
            previous.max(id.0.checked_add(1).context("surface numbers exhausted")?);
        saved.surfaces.push(record.clone());
        if let Err(error) = state::save(&self.folder, &saved) {
            saved.surfaces.pop();
            saved.next_surface = previous;
            return Err(error);
        }
        drop(saved);
        // Held from the start through the insert and the Opened broadcast. A
        // program can exit before `start` returns, and the publisher removes
        // an exited surface and broadcasts Exited under this same lock: so it
        // waits until the surface is listed and announced, rather than
        // finding nothing to remove and leaving a dead surface listed as
        // running, or sending Exited before Opened. `start` only spawns the
        // program and its threads, so the publisher waits milliseconds.
        let surface = match self.start(record, None) {
            Ok(surface) => surface,
            Err(error) => {
                let mut saved = self.lock_saved();
                saved.surfaces.retain(|saved| saved.id != id);
                state::save(&self.folder, &saved).with_context(|| {
                    format!("removing a surface that failed to start: {error:#}")
                })?;
                return Err(error);
            }
        };
        let info = self.info_of(surface.program.as_ref());
        surfaces.insert(id, surface);
        tracing::info!(surface = id.0, kind = ?info.icon, "opened a surface");
        self.broadcast(&HostMessage::Opened { surface: info });
        Ok(id)
    }

    /// Starts a saved surface's program with any output saved before restart.
    fn start(
        &self,
        record: &SavedSurface,
        restored_output: Option<&str>,
    ) -> anyhow::Result<Arc<RunningSurface>> {
        let notifier = Notifier {
            launch: Arc::new(()),
            surface: record.id,
            events: self.events.clone(),
        };
        let info = SurfaceInfo {
            id: record.id,
            kind: record.kind.clone(),
            title: record.title.clone(),
            icon: icon_of(&record.kind),
            directory: record.directory.clone(),
            project: record.project(),
            running: true,
        };
        let project = self.work.checkout_by_id(info.project.as_deref());
        let launch = notifier.launch.clone();
        let program =
            self.starter
                .start(record, info, restored_output, notifier, project.as_ref())?;
        Ok(Arc::new(RunningSurface {
            launch,
            program,
            sizing: Mutex::default(),
            deliveries: Mutex::default(),
        }))
    }

    /// Keep an unavailable program as an ended tab. Its folder or executable
    /// may return, and only an explicit Close should discard its session.
    fn restore(&self) {
        let records = {
            let mut saved = self.lock_saved();
            for record in &mut saved.surfaces {
                record
                    .scope
                    .get_or_insert_with(|| self.work.scope(&record.directory));
            }
            // A surviving Codex process still owns its original title hint
            // and opening time, even if it has yet to write a transcript.
            let live: Vec<_> = saved
                .surfaces
                .iter()
                .filter(|record| {
                    matches!(
                        record.kind,
                        SurfaceKind::Terminal { .. } | SurfaceKind::Codex | SurfaceKind::Claude
                    ) && session::live(&self.folder, record.id).unwrap_or_else(|error| {
                        tracing::warn!(%error, surface=record.id.0, "checking session owner");
                        true
                    })
                })
                .cloned()
                .collect();
            prepare_restart(
                &mut saved,
                agents::codex_sessions_dir().as_deref(),
                agents::now(),
            );
            for record in &mut saved.surfaces {
                if live.iter().any(|old| old.id == record.id) {
                    continue;
                }
                if record.kind == SurfaceKind::Codex && session::unsubmitted(&self.folder, record) {
                    record.agent_session = None;
                }
                if matches!(&record.kind,SurfaceKind::Terminal{arguments,..} if arguments.is_empty())
                    && let Some(agent) = agent_of(&record.kind)
                {
                    record.kind = agent.kind();
                    record.codex_link = None;
                }
            }
            for previous in live {
                if let Some(record) = saved.surfaces.iter_mut().find(|s| s.id == previous.id) {
                    record.opened_at = previous.opened_at;
                    if record.agent_session.is_none() {
                        record.codex_link = previous.codex_link;
                    }
                }
            }
            self.persist(&saved);
            saved.surfaces.clone()
        };
        // Unlike `open`, no lock is held across a start: the publisher, which
        // handles exits, starts only after the restore, so an early exit
        // waits in its queue until the surface is listed.
        for record in &records {
            let output = match state::load_output(&self.folder, record.id) {
                Ok(output) => output,
                Err(error) => {
                    tracing::error!(
                        surface = record.id.0,
                        error = format!("{error:#}"),
                        "could not read saved output"
                    );
                    // An empty editor would overwrite the unreadable checkpoint.
                    if record.kind == SurfaceKind::Neovim {
                        continue;
                    }
                    None
                }
            };
            match self.start(record, output.as_deref()) {
                Ok(surface) => {
                    self.lock_surfaces().insert(record.id, surface);
                    tracing::info!(surface = record.id.0, "restored a surface");
                }
                Err(error) => {
                    tracing::error!(
                        surface = record.id.0,
                        error = format!("{error:#}"),
                        "could not restore a surface"
                    );
                }
            }
        }
    }

    /// Every surface a client should show: the running ones, from the
    /// surface map the caller holds locked, and the ones whose program ended
    /// but whose tab is still open.
    fn surface_list(&self, running: &BTreeMap<SurfaceId, Arc<RunningSurface>>) -> Vec<SurfaceInfo> {
        let mut list: Vec<SurfaceInfo> = running
            .values()
            .map(|surface| self.info_of(surface.program.as_ref()))
            .collect();
        let saved = self.lock_saved();
        for record in &saved.surfaces {
            if list.iter().any(|info| info.id == record.id) {
                continue;
            }
            list.push(SurfaceInfo {
                id: record.id,
                kind: record.kind.clone(),
                title: record
                    .custom_title
                    .clone()
                    .unwrap_or_else(|| record.title.clone()),
                icon: icon_of(&record.kind),
                directory: record.directory.clone(),
                project: record.project(),
                running: false,
            });
        }
        list.sort_by_key(|info| info.id);
        list
    }

    /// The surface's info as clients see it, including any tab name override.
    fn info_of(&self, surface: &dyn Surface) -> SurfaceInfo {
        let mut info = surface.info();
        if let Some(record) = self
            .lock_saved()
            .surfaces
            .iter()
            .find(|record| record.id == info.id)
        {
            info.title = record.display_title(info.title);
        }
        info
    }

    fn rename(&self, id: SurfaceId, name: &str) -> anyhow::Result<()> {
        let name = name.trim();
        let mut saved = self.lock_saved();
        let index = saved
            .surfaces
            .iter()
            .position(|record| record.id == id)
            .with_context(|| format!("there is no surface {}", id.0))?;
        let title = (!name.is_empty()).then(|| name.to_owned());
        let previous = std::mem::replace(&mut saved.surfaces[index].custom_title, title);
        if let Err(error) = state::save(&self.folder, &saved) {
            saved.surfaces[index].custom_title = previous;
            return Err(error);
        }
        drop(saved);
        // Sends every attached client the grid with the new title.
        let _sent = self.events.send(SurfaceEvent::Changed(id)).is_ok();
        Ok(())
    }

    fn welcome_client(&self, id: u64, client: Client) -> anyhow::Result<()> {
        // The surface list and joining the broadcast happen under the surface
        // lock, which `open` holds through its Opened broadcast and the
        // publisher takes to remove an exited surface: a surface opened or
        // ended around this moment is either in Welcome or reaches this client
        // as Opened, Exited or Closed, never lost between the two.
        let surfaces = self.lock_surfaces();
        let welcome = HostMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            surfaces: self.surface_list(&surfaces),
        };
        // ProjectRun broadcasts need no surface lock. Queue Welcome before
        // listing the client so no broadcast can become its first message.
        // Recheck pairing under the clients lock: either unpair will find
        // this client or the machine has already been removed.
        let mut clients = self.lock_clients();
        if let Some(key) = &client.peer_key
            && !self.pairing.is_paired_hex(key)
        {
            anyhow::bail!("the machine was unpaired as it connected");
        }
        send(&client.sender, welcome)?;
        clients.insert(id, client);
        Ok(())
    }

    /// Unpairs a machine and ends its connections at once. Returns its name.
    /// The machine is removed before its connections are looked for, which
    /// `welcome_client` relies on.
    fn unpair(&self, target: &str) -> anyhow::Result<String> {
        let (machine, key) = self.pairing.unpair(target)?;
        for client in self.lock_clients().values() {
            if client
                .peer_key
                .as_deref()
                .is_some_and(|peer| peer.eq_ignore_ascii_case(&key))
                && let Err(error) = client.stream.shutdown(std::net::Shutdown::Both)
            {
                // Already closed by the other side, most likely; the
                // connection's own thread removes it either way.
                tracing::debug!(%error, "could not end an unpaired machine's connection");
            }
        }
        tracing::info!(machine, "unpaired a machine");
        Ok(machine)
    }

    /// An agent keeps its address in the archive. Store it before removing
    /// anything so an unavailable archive leaves the tab open.
    fn close(&self, id: SurfaceId) -> anyhow::Result<()> {
        let agent = self
            .lock_saved()
            .surfaces
            .iter()
            .find(|record| record.id == id)
            .and_then(|record| agent_of(&record.kind));
        if agent == Some(Agent::Codex) {
            claim_codex_sessions(self);
        }
        // Background imports can hold SQLite's write lock for an entire
        // batch. Never wait for it while blocking input on other surfaces.
        let mut db = agent.map(|_| self.work.archive.connect()).transpose()?;
        let transaction = db
            .as_mut()
            .map(|db| db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate))
            .transpose()?;
        let mut surfaces = self.lock_surfaces();
        let mut saved = self.lock_saved();
        let index = saved
            .surfaces
            .iter()
            .position(|record| record.id == id)
            .with_context(|| format!("there is no surface {}", id.0))?;
        let record = &saved.surfaces[index];
        if agent_of(&record.kind).is_some() {
            self.work.archive.closed(
                transaction.context("missing agent history transaction")?,
                record,
                surfaces.get(&id).map(|s| s.program.info().title).as_deref(),
            )?;
        }
        let record = saved.surfaces.remove(index);
        // Never delete a checkpoint or kill a program that a restart would
        // still try to restore. Leave the tab usable so Close can be retried.
        if let Err(error) = state::save(&self.folder, &saved) {
            saved.surfaces.insert(index, record);
            return Err(error);
        }
        drop(saved);
        let running = surfaces.remove(&id);
        self.detach_views(id);
        self.broadcast(&HostMessage::Closed { surface: id });
        let title = record.custom_title.unwrap_or_else(|| {
            running
                .as_ref()
                .map(|surface| surface.program.info().title)
                .filter(|title| !title.is_empty())
                .unwrap_or(record.title)
        });
        self.work
            .remember_participant(id, &record.directory, title, icon_of(&record.kind));
        if let Err(error) = state::remove_output(&self.folder, id) {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not remove saved output"
            );
        }
        if let Some(surface) = running {
            surface.program.close();
        }
        self.forget_notifications(id);
        self.discard_ticket(id);
        drop(surfaces);
        Ok(())
    }

    /// A program can exit after Close. Only the operation that removes the
    /// running surface announces its end, ordered with Welcome and Opened.
    fn exited(&self, id: SurfaceId, launch: &Arc<()>) {
        let mut surfaces = self.lock_surfaces();
        // A delayed exit from the old PTY must not end a resumed agent.
        if surfaces
            .get(&id)
            .is_some_and(|s| !Arc::ptr_eq(&s.launch, launch))
        {
            return;
        }
        let Some(surface) = surfaces.remove(&id) else {
            return;
        };
        let mut saved = self.lock_saved();
        // A surface closed from a client has no record left to stamp.
        if let Some(record) = saved.surfaces.iter_mut().find(|record| record.id == id) {
            record.ended_at = Some(agents::now());
            let title = surface.program.info().title;
            if !record.kind.native() || !title.is_empty() {
                record.title = title;
            }
            self.persist(&saved);
        }
        drop(saved);
        tracing::info!(surface = id.0, "surface ended");
        self.detach_views(id);
        self.broadcast(&HostMessage::Exited { surface: id });
        self.forget_notifications(id);
        drop(surfaces);
        drop(surface);
    }

    fn detach_views(&self, surface: SurfaceId) {
        // Clients never detach an ended tab, so its view (a whole screen
        // each) would stay until the client disconnects. Dropped after
        // the surface is gone, so an Attach can no longer make another,
        // and with the views collected first.
        let views: Vec<_> = self
            .lock_clients()
            .values()
            .map(|client| Arc::clone(&client.views))
            .collect();
        for client in views {
            client.detach(surface);
        }
    }
}

fn agent_of(kind: &SurfaceKind) -> Option<Agent> {
    match kind {
        SurfaceKind::Codex => Some(Agent::Codex),
        SurfaceKind::Claude => Some(Agent::Claude),
        SurfaceKind::Terminal {
            program: Some(program),
            ..
        } => Agent::of(program),
        _ => None,
    }
}

/// The name a surface's tab shows until its program sets a title of its own.
fn default_title(kind: &SurfaceKind) -> String {
    match kind {
        // The icon says it is Neovim or an agent; there is nothing to add.
        SurfaceKind::Neovim | SurfaceKind::Claude | SurfaceKind::Codex => String::new(),
        SurfaceKind::Files => "Files".into(),
        SurfaceKind::Markdown { path } => Path::new(path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        SurfaceKind::Output => "Output".into(),
        SurfaceKind::Subagent { title, .. } if title.is_empty() => "Sub-agent".into(),
        SurfaceKind::Subagent { title, .. } => title.clone(),
        SurfaceKind::Git { module } => module
            .as_ref()
            .map_or_else(|| "Git".into(), |name| format!("Git / {name}")),
        SurfaceKind::Terminal { program: None, .. } => terminal::default_shell_name(),
        SurfaceKind::Terminal {
            program: Some(program),
            ..
        } => Agent::of(program).map_or_else(
            || {
                std::path::Path::new(program).file_stem().map_or_else(
                    || program.clone(),
                    |stem| stem.to_string_lossy().into_owned(),
                )
            },
            |_| String::new(),
        ),
    }
}

fn icon_of(kind: &SurfaceKind) -> SurfaceIcon {
    match (kind, agent_of(kind)) {
        (_, Some(Agent::Claude)) | (SurfaceKind::Claude, None) => SurfaceIcon::ClaudeCode,
        (_, Some(Agent::Codex)) | (SurfaceKind::Codex, None) => SurfaceIcon::Codex,
        // No agent runs in it, so it must not wear an agent's icon.
        (SurfaceKind::Subagent { .. }, None) => SurfaceIcon::Subagent,
        (SurfaceKind::Neovim, None) => SurfaceIcon::Neovim,
        (SurfaceKind::Files, None) => SurfaceIcon::Files,
        (SurfaceKind::Output, None) => SurfaceIcon::Output,
        (SurfaceKind::Git { .. }, None) => SurfaceIcon::Git,
        (SurfaceKind::Markdown { .. }, None) => SurfaceIcon::Markdown,
        (SurfaceKind::Terminal { .. }, None) => SurfaceIcon::Terminal,
    }
}

/// Saves the host's state; a failure is logged, since the running surfaces
/// are unaffected and the next change saves again.
fn persist_in(folder: &Path, saved: &SavedState) {
    if let Err(error) = state::save(folder, saved) {
        tracing::error!(
            error = format!("{error:#}"),
            "could not save the host's state"
        );
    }
}

/// Serves one client until it disconnects. `place` is the connection's
/// place among those from other machines not trusted yet, given back once
/// it is trusted; `trusted` says whether it got that far.
fn serve(
    host: &Arc<Host>,
    stream: &secure::SharedStream,
    client: u64,
    place: Option<admission::Place>,
    trusted: &mut bool,
) -> anyhow::Result<()> {
    stream.set_nodelay(true).context("setting TCP_NODELAY")?;
    // So a peer that vanishes without closing is noticed in seconds, not
    // never (`deck_protocol::keepalive`). The connection works without it.
    if let Err(error) = deck_protocol::keepalive::enable(stream) {
        tracing::warn!(%error, "could not turn on keepalive for the connection to the client");
    }
    // Until the client is trusted, everything it sends must arrive by the
    // deadline, and what the host sends must not wait on a client that
    // does not read.
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    stream
        .set_write_timeout(Some(HANDSHAKE_TIMEOUT))
        .context("setting the handshake timeout")?;
    let mut handshake_stream = DeadlineStream::new(stream.clone(), deadline);
    let (session, handshake) = match secure::respond(&mut handshake_stream, &host.identity) {
        Ok(established) => established,
        Err(error) => {
            if let Some(not_encrypted) = error.downcast_ref::<NotEncrypted>() {
                let version = not_encrypted.refuse_plaintext_client(&mut handshake_stream)?;
                tracing::info!(client, version, "refused a client from before encryption");
                return Ok(());
            }
            return Err(error);
        }
    };
    let (mut reader, mut writer) = session.split(
        BufReader::new(DeadlineStream::new(stream.clone(), deadline)),
        BufWriter::new(stream.clone()),
    );

    // Small, so a stranger's claimed frame length sets aside little memory.
    let hello: Option<ClientMessage> = reader.read_frame_within(MAX_HELLO_BYTES)?;
    if let Some(ClientMessage::Hello {
        protocol_version: 0,
        machine,
        ..
    }) = &hello
        && machine == deck_protocol::update::CHANNEL
    {
        anyhow::ensure!(
            handshake.remote_key == host.identity.public_key()
                || host.pairing.is_paired(&handshake.remote_key),
            "update requires a paired machine"
        );
        let request = reader
            .read_frame_within::<deck_protocol::update::Request>(1024)?
            .context("missing update request")?;
        let result =
            workbench::update::handle(host, &secure::key_to_hex(&handshake.remote_key), &request)
                .map_err(|error| format!("{error:#}"));
        writer.write_frame(&result)?;
        return Ok(());
    }
    if let Some(ClientMessage::Hello {
        protocol_version: 0,
        machine,
        ..
    }) = &hello
        && machine == deck_protocol::release::CHANNEL
    {
        anyhow::ensure!(
            host.pairing.is_paired(&handshake.remote_key),
            "a release requires a paired machine"
        );
        // Sending a release takes minutes, and this machine is known.
        drop(place);
        return workbench::release::serve(host, &mut reader, &mut writer);
    }
    let (machine, shown_code) = match hello {
        Some(ClientMessage::Hello {
            protocol_version,
            machine,
            shown_code,
        }) if protocol_version == PROTOCOL_VERSION => {
            (pairing::printable_machine_name(&machine), shown_code)
        }
        Some(ClientMessage::Hello {
            protocol_version, ..
        }) => {
            let reason = format!(
                "this host speaks protocol {PROTOCOL_VERSION} and the client speaks {protocol_version}; update the older one"
            );
            return answer_last(
                stream,
                &mut reader,
                &mut writer,
                &HostMessage::Refused { reason },
            );
        }
        Some(_) => anyhow::bail!("the client's first message was not Hello"),
        None => anyhow::bail!("the client closed the connection before saying hello"),
    };
    // A client on this machine reads the same identity file as the host.
    let local = handshake.remote_key == host.identity.public_key();
    if !local && !host.pairing.is_paired(&handshake.remote_key) {
        if shown_code.as_deref() == Some(deck_protocol::control::PAIRED_ONLY) {
            return answer_last(
                stream,
                &mut reader,
                &mut writer,
                &HostMessage::Refused {
                    reason: "pair the two machines in both directions first".to_owned(),
                },
            );
        }
        let answer = match host.pairing.request(
            &handshake.remote_key,
            &handshake.hash,
            &machine,
            shown_code.as_deref(),
        ) {
            Ok(code) => {
                tracing::debug!(client, machine, code, "told a machine its pairing code");
                HostMessage::PairingRequired { code }
            }
            Err(error) => {
                let reason = format!("{error:#}");
                tracing::debug!(client, machine, reason, "refused a request to pair");
                HostMessage::Refused { reason }
            }
        };
        return answer_last(stream, &mut reader, &mut writer, &answer);
    }
    // Trusted from here: allow idle reads but keep writes bounded in
    // case the client stops draining frames. Free its handshake slot.
    *trusted = true;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    reader
        .get_mut()
        .get_mut()
        .lift_deadline()
        .context("clearing the handshake timeout")?;
    drop(place);
    if !local && !stream.peer_addr()?.ip().is_loopback() {
        let address =
            std::net::SocketAddr::new(stream.peer_addr()?.ip(), stream.local_addr()?.port());
        let key = secure::key_to_hex(&handshake.remote_key);
        if let Err(error) = host.remember_address(&key, address) {
            tracing::warn!(%error,"remembering a peer address");
        }
    }
    let (sender, receiver) = mpsc::channel::<Outgoing>();
    let views = Arc::new(views::ClientViews::default());
    let writer_host = Arc::clone(host);
    let writer_views = Arc::clone(&views);
    let writer = std::thread::Builder::new()
        .name(format!("client-{client}-writer"))
        .spawn(move || write_messages(writer, &receiver, &writer_host, &writer_views))
        .context("starting the client's writer thread")?;
    let finish = |sender: Sender<Outgoing>| {
        drop(sender);
        let _finished = writer.join();
    };
    host.welcome_client(
        client,
        Client {
            sender: sender.clone(),
            views: Arc::clone(&views),
            peer_key: (!local).then(|| secure::key_to_hex(&handshake.remote_key)),
            stream: stream.clone(),
        },
    )?;
    tracing::info!(client, machine, local, "client connected");

    let mut transfer = workbench::FileStream::default();
    while let Some(message) = reader.read_frame::<ClientMessage>()? {
        if let Err(error) = handle(host, client, local, &sender, &views, message, &mut transfer) {
            let message = format!("{error:#}");
            tracing::warn!(client, message, "request failed");
            let _unsent = sender
                .send(Outgoing::Message(HostMessage::Error { message }))
                .is_err();
        }
    }
    host.lock_clients().remove(&client);
    finish(sender);
    Ok(())
}

/// Sends a connection's last message, then closes it so the client reads
/// it. Closing a socket with unread data in it (a request the client sent
/// right after hello) resets the connection, and on Windows a reset throws
/// away what the client had not read yet: so the host ends its side and
/// reads until the client closes, which the deadline bounds.
fn answer_last(
    stream: &TcpStream,
    reader: &mut SecureReader<BufReader<DeadlineStream>>,
    writer: &mut SecureWriter<BufWriter<secure::SharedStream>>,
    message: &HostMessage,
) -> anyhow::Result<()> {
    writer.write_frame(message)?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .context("closing the connection")?;
    let mut unread = [0_u8; 1024];
    loop {
        match reader.get_mut().get_mut().read(&mut unread) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error) => {
                return Err(error).context("waiting for the client to close the connection");
            }
        }
    }
}

/// What `deck-host pairing` prints: the machines waiting, with the code to
/// approve, then the paired ones, each with its key as `unpair` takes it.
fn pairing_lines(requests: &[PairingRequest], paired: &[PairedMachine]) -> Vec<String> {
    let mut lines = Vec::new();
    if requests.is_empty() {
        lines.push("no machine is waiting to pair".to_owned());
    } else {
        lines.push("waiting to pair (deck-host approve <code>):".to_owned());
        for request in requests {
            lines.push(format!(
                "  {}  {}  (key {})",
                request.code, request.machine, request.fingerprint
            ));
        }
    }
    if paired.is_empty() {
        lines.push("no machine is paired".to_owned());
    } else {
        lines.push("paired (deck-host unpair <name or key>):".to_owned());
        for machine in paired {
            let (year, month, day) = agents::civil_date(machine.paired_at);
            lines.push(format!(
                "  {}  (key {})  paired {year}-{month:02}-{day:02}",
                machine.machine, machine.fingerprint
            ));
        }
    }
    lines
}

/// What `deck-host list` prints: a line per surface, tab-separated so a
/// script can split it: id, kind, running or ended, title and folder.
fn surface_lines(surfaces: &[SurfaceInfo]) -> Vec<String> {
    surfaces
        .iter()
        .map(|surface| {
            let kind = match &surface.kind {
                SurfaceKind::Neovim => "neovim".to_owned(),
                SurfaceKind::Codex => "codex-native".to_owned(),
                SurfaceKind::Claude => "claude-native".to_owned(),
                SurfaceKind::Files => "files".to_owned(),
                SurfaceKind::Output => "output".to_owned(),
                SurfaceKind::Git { .. } => "git".to_owned(),
                SurfaceKind::Markdown { .. } => "markdown".to_owned(),
                SurfaceKind::Subagent { .. } => "subagent".to_owned(),
                SurfaceKind::Terminal { program: None, .. } => "terminal".to_owned(),
                SurfaceKind::Terminal {
                    program: Some(program),
                    ..
                } => format!("terminal:{program}"),
            };
            let state = if surface.running { "running" } else { "ended" };
            format!(
                "{}\t{kind}\t{state}\t{}\t{}",
                surface.id.0,
                surface.title,
                paths::display_path(&surface.directory)
            )
        })
        .collect()
}

/// A grid's visible text: a line per row, the second cell of a wide
/// character left out, trailing spaces trimmed, trailing blank rows dropped.
/// What `deck-host screen` prints, so two machines' views of a surface can
/// be compared as text.
fn screen_text(grid: &Grid) -> String {
    let mut lines: Vec<String> = (0..grid.rows)
        .map(|row| {
            let line: String = grid
                .row(row)
                .unwrap_or_default()
                .iter()
                .filter(|cell| !cell.style.contains(Style::WIDE_SPACER))
                .map(|cell| cell.text)
                .collect();
            line.trim_end().to_owned()
        })
        .collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

/// `deck-host approve`, `pairing`, `unpair`, `list` and `screen`: sends
/// one request to the running host on this machine, as its own client, and
/// prints the answer.
fn command_line(address: Option<&String>, request: &ClientMessage) -> anyhow::Result<()> {
    let address = command_address(
        address.map(String::as_str),
        std::env::var("DECK_ADDRESS").ok().as_deref(),
    )?;
    let identity = Identity::load_or_create().context("loading this machine's identity")?;
    let mut stream = TcpStream::connect(&address)
        .with_context(|| format!("connecting to the host at {address}; is Deck running?"))?;
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .context("setting a timeout")?;
    let (session, _) = secure::initiate(&mut stream, &identity)?;
    let (mut reader, mut writer) = session.split(&stream, &stream);
    writer.write_frame(&ClientMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        machine: paths::machine_name(),
        shown_code: None,
    })?;
    writer.write_frame(request)?;
    #[expect(clippy::print_stdout, reason = "the command's output")]
    loop {
        match reader.read_frame::<HostMessage>()? {
            // An older host cannot decode a request newer than it, and
            // closes the connection rather than answer.
            None => anyhow::bail!(
                "the host closed the connection; if it is older than this command, update it (`cargo xtask install --restart`)"
            ),
            Some(HostMessage::Pairings { requests, paired }) => {
                for line in pairing_lines(&requests, &paired) {
                    println!("{line}");
                }
                return Ok(());
            }
            Some(HostMessage::Done { message }) => {
                println!("{message}");
                return Ok(());
            }
            Some(HostMessage::Surfaces { surfaces }) => {
                for line in surface_lines(&surfaces) {
                    println!("{line}");
                }
                return Ok(());
            }
            Some(HostMessage::Screen { text, .. }) => {
                println!("{text}");
                return Ok(());
            }
            Some(HostMessage::Error { message } | HostMessage::Refused { reason: message }) => {
                anyhow::bail!("{message}");
            }
            Some(HostMessage::PairingRequired { .. }) => anyhow::bail!(
                "the host at {address} is not this state folder's host (its identity differs), so it takes no pairing commands from here; run this where that host runs, with its DECK_STATE_DIR if it has one"
            ),
            Some(_) => {}
        }
    }
}

fn command_address(address: Option<&str>, instance: Option<&str>) -> anyhow::Result<String> {
    if let Some(address) = address {
        return Ok(address.to_owned());
    }
    Ok(deck_protocol::control::local_address(instance)?.to_string())
}

fn handle(
    host: &Host,
    client: u64,
    local: bool,
    sender: &Sender<Outgoing>,
    views: &Arc<views::ClientViews>,
    message: ClientMessage,
    transfer: &mut workbench::FileStream,
) -> anyhow::Result<()> {
    match message {
        ClientMessage::Command(command) => {
            let source = host
                .lock_clients()
                .get(&client)
                .context("client disconnected")?
                .peer_key
                .clone();
            let result = match *command {
                deck_protocol::control::Command::File(
                    deck_protocol::files::FileCommand::NativeSource(_),
                ) if source.is_some() => {
                    Err(anyhow::anyhow!("Desktop drops must originate locally"))
                }
                deck_protocol::control::Command::File(action) => transfer.run(host, action),
                deck_protocol::control::Command::Worktree {
                    project,
                    request:
                        request @ (deck_protocol::worktree::Request::PackOpen { .. }
                        | deck_protocol::worktree::Request::PackNext
                        | deck_protocol::worktree::Request::PackAppend(_)
                        | deck_protocol::worktree::Request::PackImport { .. }),
                } => transfer.pack(host, &project, request),
                other => host.command(source.as_deref(), other),
            }
            .map_err(|error| format!("{error:#}"));
            send(sender, HostMessage::Reply(Box::new(result)))?;
        }
        ClientMessage::Hello { .. } => anyhow::bail!("Hello sent twice"),
        ClientMessage::Open { kind, directory } => {
            let opened = directory
                .map_or_else(home_folder, Ok)
                .and_then(|directory| host.open(&kind, directory));
            // Answered with OpenFailed, which the client shows, rather than
            // the Error every other failed request gets.
            if let Err(error) = opened {
                let message = format!("{error:#}");
                tracing::warn!(client, message, "could not open a surface");
                send(sender, HostMessage::OpenFailed { message })?;
            }
        }
        ClientMessage::Attach { surface } => {
            // Refused for a surface the host does not have.
            let surfaces = host.lock_surfaces();
            if !surfaces.contains_key(&surface) {
                anyhow::bail!("there is no running surface {}", surface.0);
            }
            views.attach(surface);
            drop(surfaces);
            wake(views, sender);
        }
        ClientMessage::Detach { surface } => views.detach(surface),
        // Typing returns this client's view to the live screen, as in a
        // terminal: what is typed shows there. New output does not, so a
        // client can read the history while a build runs.
        // Resolve the program before checking attachment for both keys
        // and pastes. A restart detaches every view before reusing the ID.
        // Queued input precedes this connection's next Attach.
        ClientMessage::Key { surface, key } => {
            let source = host.surface(surface)?;
            anyhow::ensure!(views.shows(surface), "cannot send a key to a detached tab");
            if views.to_bottom(surface) {
                wake(views, sender);
            }
            source.input(surface, views, &host.events, true, |program| {
                program.key(&key)
            })?;
        }
        ClientMessage::Paste { surface, text } => {
            let source = host.surface(surface)?;
            anyhow::ensure!(views.shows(surface), "cannot paste into a detached tab");
            if views.to_bottom(surface) {
                wake(views, sender);
            }
            source.input(surface, views, &host.events, true, |program| {
                program.paste(&text)
            })?;
        }
        ClientMessage::Resync { surface } => {
            if views.resync(surface) {
                wake(views, sender);
            }
        }
        ClientMessage::EditorClick {
            surface,
            row,
            column,
        } => {
            if views.shows(surface) {
                host.surface(surface)?
                    .input(surface, views, &host.events, true, |program| {
                        program.editor_click(row, column)
                    })?;
            }
        }
        ClientMessage::EditorScroll { surface, top } => {
            if views.shows(surface) {
                host.surface(surface)?
                    .input(surface, views, &host.events, true, |program| {
                        program.scroll_editor(top)
                    })?;
            }
        }
        ClientMessage::Wheel {
            surface,
            lines,
            row,
            column,
        } => {
            if views.shows(surface) && lines != 0 {
                let handled =
                    host.surface(surface)?
                        .program
                        .wheel(lines.clamp(-96, 96), row, column)?;
                if if handled {
                    views.to_bottom(surface)
                } else {
                    views.scroll(surface, lines)
                } {
                    wake(views, sender);
                }
            }
        }
        ClientMessage::Scroll { surface, lines } => {
            if views.scroll(surface, lines) {
                wake(views, sender);
            }
        }
        ClientMessage::ScrollToBottom { surface } => {
            if views.to_bottom(surface) {
                wake(views, sender);
            }
        }
        ClientMessage::Resize {
            surface,
            rows,
            columns,
        } => {
            views.set_size(surface, surface::clamp_size(rows, columns));
            host.surface(surface)?
                .input(surface, views, &host.events, false, |_| Ok(()))?;
        }
        ClientMessage::TakeSize { surface } => {
            host.surface(surface)?
                .input(surface, views, &host.events, true, |_| Ok(()))?;
        }
        ClientMessage::Close { surface } => host.close(surface)?,
        ClientMessage::Rename { surface, name } => host.rename(surface, &name)?,
        // Pairing is decided on the host's own machine only: a paired
        // machine must not be able to let in others.
        ClientMessage::ApprovePairing { .. }
        | ClientMessage::ListPairingRequests
        | ClientMessage::ListPairings
        | ClientMessage::Unpair { .. }
            if !local =>
        {
            anyhow::bail!("pairing is managed on the host's own machine");
        }
        ClientMessage::Unpair { machine } => {
            let machine = host.unpair(&machine)?;
            send(
                sender,
                HostMessage::Done {
                    message: format!("unpaired {machine}"),
                },
            )?;
        }
        ClientMessage::ListPairings => {
            send(
                sender,
                HostMessage::Pairings {
                    requests: host.pairing.requests(),
                    paired: host.pairing.paired(),
                },
            )?;
        }
        // Inspection tools for the host's own machine (`deck-host list`,
        // `deck-host screen`); a client gets the same through `Welcome` and
        // `Attach`.
        ClientMessage::ListSurfaces | ClientMessage::SurfaceScreen { .. } if !local => {
            anyhow::bail!("deck-host list and screen run on the host's own machine");
        }
        ClientMessage::ListSurfaces => {
            let surfaces = host.lock_surfaces();
            let list = host.surface_list(&surfaces);
            drop(surfaces);
            send(sender, HostMessage::Surfaces { surfaces: list })?;
        }
        ClientMessage::SurfaceScreen { surface } => {
            let text = host.surface(surface)?.program.screen_text()?;
            send(sender, HostMessage::Screen { surface, text })?;
        }
        ClientMessage::ApprovePairing { code } => {
            let machine = host.pairing.approve(&code)?;
            tracing::info!(machine, "paired a machine");
            send(
                sender,
                HostMessage::Done {
                    message: format!("paired {machine}"),
                },
            )?;
        }
        ClientMessage::ListPairingRequests => {
            send(
                sender,
                HostMessage::PairingRequests {
                    requests: host.pairing.requests(),
                },
            )?;
        }
    }
    Ok(())
}

impl Host {
    /// False only on a write failure. A stale snapshot needs no retry.
    fn save_output(&self, id: SurfaceId, launch: Option<&Arc<()>>, text: &str) -> bool {
        // A surface closed since the list was taken must not leave its
        // output behind. Serialize the write with removal, including the
        // file rename. This also covers queued editor checkpoints.
        // A resumed session has the same id but must not restore a late
        // snapshot from the previous terminal. Editor ids are never reused.
        let running = launch.map(|_| self.lock_surfaces());
        if let Some(launch) = launch
            && !running
                .as_ref()
                .and_then(|surfaces| surfaces.get(&id))
                .is_some_and(|surface| Arc::ptr_eq(&surface.launch, launch))
        {
            return true;
        }
        let saved = self.lock_saved();
        drop(running);
        if !saved.surfaces.iter().any(|record| record.id == id) {
            return true;
        }
        let result = if launch.is_some() {
            state::save_output(&self.folder, id, text)
        } else {
            // Never sleep through a Windows sharing violation on the publisher.
            state::save_checkpoint(&self.folder, id, text)
        };
        if let Err(error) = result {
            tracing::warn!(
                surface = id.0,
                error = format!("{error:#}"),
                "could not save output"
            );
            return false;
        }
        true
    }
}

/// Saves each terminal's output when it has changed, every `SAVE_INTERVAL`.
fn save_output_periodically(host: &Host) {
    loop {
        std::thread::sleep(SAVE_INTERVAL);
        let surfaces: Vec<_> = host
            .lock_surfaces()
            .iter()
            .map(|(id, surface)| (*id, Arc::clone(surface)))
            .collect();
        for (id, surface) in surfaces {
            let Some(text) = surface.program.unsaved_output() else {
                continue;
            };
            host.save_output(id, Some(&surface.launch), &text);
        }
        claim_codex_sessions(host);
    }
}

/// Records the session each Codex surface started, once Codex has written
/// it, so a restart can resume it.
fn claim_codex_sessions(host: &Host) {
    let mut saved = host.lock_saved();
    let waiting = saved.surfaces.iter().any(|record| {
        record.agent_session.is_none() && agent_of(&record.kind) == Some(Agent::Codex)
    });
    if !waiting {
        return;
    }
    let Some(sessions) = agents::codex_sessions_dir() else {
        return;
    };
    if claim_codex_sessions_in(&mut saved, &sessions) {
        host.persist(&saved);
    }
}

/// Readies saved state for a restore, before any surface starts: `now` is
/// when their programs start again.
fn prepare_restart(saved: &mut SavedState, codex_sessions: Option<&std::path::Path>, now: u64) {
    // A Codex session the host had not found yet (Codex writes it at its
    // first message, up to the saver's interval before the host stopped) is
    // looked for before the restart, so it is resumed
    // rather than lost. `opened_at` and `ended_at` are kept as they were for
    // this claim: moving `opened_at` to now would put the session out of the
    // search's reach, and a surface that had ended must claim bounded by its
    // end.
    if let Some(sessions) = codex_sessions {
        claim_codex_sessions_in(saved, sessions);
    }
    for record in &mut saved.surfaces {
        record.title = default_title(&record.kind);
        if record.agent_session.is_none() && agent_of(&record.kind) == Some(Agent::Codex) {
            record.codex_link = Some(CodexLink::Waiting);
        }
        // Its program starts again now, and any session it claims from here
        // on is one that program starts. Left at the old opening, a Codex
        // surface still without a session would claim one started while it
        // was not running: a closed tab's, or a `codex` run from a shell.
        record.opened_at = now;
        record.ended_at = None;
    }
}

/// `claim_codex_sessions` on saved state and a Codex sessions folder.
/// Returns whether any surface claimed a session. It reads only saved
/// state, never which surfaces run: at a restore nothing runs yet.
fn claim_codex_sessions_in(saved: &mut SavedState, sessions: &std::path::Path) -> bool {
    let claimed: Vec<String> = saved
        .surfaces
        .iter()
        .filter_map(|record| record.agent_session.clone())
        .collect();
    let unlinked: Vec<usize> = (0..saved.surfaces.len())
        .filter(|&index| {
            let record = &saved.surfaces[index];
            record.kind != SurfaceKind::Codex
                && record.agent_session.is_none()
                && agent_of(&record.kind) == Some(Agent::Codex)
        })
        .collect();
    let tabs: Vec<agents::UnlinkedCodexTab<'_>> = unlinked
        .iter()
        .map(|&index| {
            let record = &saved.surfaces[index];
            agents::UnlinkedCodexTab {
                directory: &record.directory,
                link: record.codex_link.as_ref(),
                opened_at: record.opened_at,
                ended_at: record.ended_at,
            }
        })
        .collect();
    let links = agents::link_codex_sessions(sessions, &tabs, &claimed);
    let mut changed = false;
    for (index, link) in unlinked.into_iter().zip(links) {
        let Some(session) = link else {
            continue;
        };
        let record = &mut saved.surfaces[index];
        tracing::info!(surface = record.id.0, session, "found the Codex session");
        record.agent_session = Some(session);
        record.codex_link = None;
        changed = true;
    }
    changed
}

fn send(sender: &Sender<Outgoing>, message: HostMessage) -> anyhow::Result<()> {
    sender
        .send(Outgoing::Message(message))
        .context("the client's writer stopped")
}

/// Wakes a client's writer to send the frames of its changed views, unless
/// a wake is already queued.
fn wake(views: &views::ClientViews, sender: &Sender<Outgoing>) {
    if views.claim_wake() {
        // A writer that stopped is being removed with its client.
        let _unsent = sender.send(Outgoing::Frames).is_err();
    }
}

fn home_folder() -> anyhow::Result<String> {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .context("neither USERPROFILE nor HOME is set, so there is no home folder")
}

/// Writes a client's messages and, when woken, the frames of its views that
/// changed, at most one round every `FRAME_INTERVAL`: a surface that changes
/// faster is sent as it is at each round, not every change.
fn write_messages(
    mut writer: SecureWriter<BufWriter<secure::SharedStream>>,
    receiver: &Receiver<Outgoing>,
    host: &Host,
    views: &views::ClientViews,
) {
    let mut last_frames: Option<Instant> = None;
    loop {
        let written = match receiver.recv_timeout(WAIT) {
            Ok(Outgoing::Message(message)) => writer.write_frame(&message),
            Ok(Outgoing::Frames) => {
                if let Some(last) = last_frames {
                    std::thread::sleep(FRAME_INTERVAL.saturating_sub(last.elapsed()));
                }
                last_frames = Some(Instant::now());
                write_frames(&mut writer, host, views)
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if let Err(error) = written {
            tracing::info!(error = format!("{error:#}"), "stopped writing to a client");
            let _closed = writer
                .get_ref()
                .get_ref()
                .shutdown(std::net::Shutdown::Both)
                .is_err();
            return;
        }
    }
}

/// One round of frames: each dirty view brought up to date.
fn write_frames(
    writer: &mut SecureWriter<BufWriter<secure::SharedStream>>,
    host: &Host,
    views: &views::ClientViews,
) -> anyhow::Result<()> {
    for surface in views.take_dirty() {
        // Looked up before the views are locked (see `views.rs`). A surface
        // that ended keeps the last frame its tab got.
        let Ok(source) = host.surface(surface) else {
            continue;
        };
        let info = host.info_of(source.program.as_ref());
        if info.kind.native()
            || matches!(
                info.kind,
                SurfaceKind::Git { .. } | SurfaceKind::Markdown { .. }
            )
        {
            if views.shows(surface) {
                writer.write_frame(&HostMessage::DocumentChanged {
                    surface,
                    title: info.title,
                })?;
            }
            continue;
        }
        let title = info.title;
        if let Some(files) = source.program.files() {
            if views.shows(surface) {
                writer.write_frame(&HostMessage::Folder {
                    surface,
                    title,
                    listing: Box::new(files.listing()),
                })?;
            }
            continue;
        }
        if let Some(message) = views.frame(surface, source.program.as_ref(), &title) {
            writer.write_frame(&message)?;
        }
    }
    Ok(())
}

struct PendingCheckpoint {
    text: String,
    due: Instant,
    delays: std::array::IntoIter<u64, 4>,
}

/// Sends each changed surface's grid to the clients attached to it, and
/// tells every client about surfaces that ended.
fn publish(host: &Host, events: &Receiver<SurfaceEvent>) {
    // One writer and one pending snapshot per editor. A new event replaces
    // even a failed save so a late retry can never overwrite newer edits.
    let mut checkpoints = BTreeMap::<SurfaceId, PendingCheckpoint>::new();
    loop {
        let wait = checkpoints
            .values()
            .map(|checkpoint| checkpoint.due)
            .min()
            .map_or(WAIT, |due| due.saturating_duration_since(Instant::now()));
        let first = match events.recv_timeout(wait) {
            Ok(event) => {
                std::thread::sleep(COALESCE);
                Some(event)
            }
            Err(RecvTimeoutError::Timeout) if checkpoints.is_empty() => continue,
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let mut changed = BTreeSet::new();
        let mut exited = Vec::new();
        for event in first.into_iter().chain(events.try_iter()) {
            match event {
                SurfaceEvent::Changed(surface) => {
                    changed.insert(surface);
                }
                SurfaceEvent::BuffersChanged(paths) => {
                    for record in &host.lock_saved().surfaces {
                        if let SurfaceKind::Markdown { path } = &record.kind {
                            let file = dunce::simplified(Path::new(&record.directory)).join(path);
                            if paths.iter().any(|p| Path::new(p) == file) {
                                changed.insert(record.id);
                            }
                        }
                    }
                }
                SurfaceEvent::EditorCheckpoint(surface, text) => {
                    checkpoints.insert(
                        surface,
                        PendingCheckpoint {
                            text,
                            due: Instant::now(),
                            delays: [50, 200, 1000, 5000].into_iter(),
                        },
                    );
                }
                SurfaceEvent::CodexThread(surface, prefix) => {
                    let mut saved = host.lock_saved();
                    if let Some(record) = saved
                        .surfaces
                        .iter_mut()
                        .find(|record| record.id == surface)
                        && record.codex_link == Some(CodexLink::Waiting)
                    {
                        record.codex_link = Some(CodexLink::Prefix(prefix));
                        host.persist(&saved);
                    }
                }
                SurfaceEvent::Exited(surface, launch) => {
                    exited.push((surface, launch));
                }
                SurfaceEvent::Native(id, launch, thread, state) => {
                    if let Err(error) = host.native_status(id, &launch, &thread, state) {
                        tracing::error!(%error,session=id.0,"recording native agent status");
                    }
                }
            }
        }
        checkpoints.retain(|&surface, checkpoint| {
            if checkpoint.due > Instant::now() {
                return true;
            }
            if host.save_output(surface, None, &checkpoint.text) {
                return false;
            }
            let Some(delay) = checkpoint.delays.next() else {
                tracing::error!(surface = surface.0, "editor checkpoint retries exhausted");
                return false;
            };
            checkpoint.due = Instant::now() + Duration::from_millis(delay);
            true
        });
        // Only marked here; each client's writer takes the screens when it
        // is ready (`views.rs`). Collected first so no view is locked while
        // the clients map is.
        let clients: Vec<(Arc<views::ClientViews>, Sender<Outgoing>)> = host
            .lock_clients()
            .values()
            .map(|client| (Arc::clone(&client.views), client.sender.clone()))
            .collect();
        for surface in changed {
            for (views, sender) in &clients {
                if views.changed(surface) {
                    wake(views, sender);
                }
            }
        }
        for (surface, launch) in exited {
            host.exited(surface, &launch);
        }
    }
}

#[cfg(test)]
mod tests {
    use deck_protocol::{Grid, Key, Rgb};

    use super::*;
    use crate::agents::tests::write_session;
    use crate::starter::SurfaceStarter;

    #[test]
    fn host_commands_use_the_dev_instance_unless_given_an_explicit_address() {
        let dev = "127.0.0.1:7712";
        assert_eq!(
            command_address(None, None).unwrap(),
            deck_protocol::DEFAULT_ADDRESS
        );
        assert_eq!(command_address(None, Some(dev)).unwrap(), dev);
        assert_eq!(
            command_address(Some("localhost:9"), Some(dev)).unwrap(),
            "localhost:9"
        );
        assert!(command_address(None, Some("192.0.2.1:7711")).is_err());
    }

    #[test]
    fn screen_text_is_the_visible_rows_without_wide_spacers_or_blank_tails() {
        let mut grid = Grid::blank(4, 4, Rgb::default(), Rgb::default());
        for (index, text) in "ab  漢 x".chars().enumerate() {
            grid.cells[index].text = text;
        }
        // 漢 is wide: its second cell is a spacer holding a space.
        grid.cells[5].style = Style::WIDE_SPACER;
        assert_eq!(screen_text(&grid), "ab\n漢x");
    }

    #[test]
    fn surface_lines_are_tab_separated_for_scripts() {
        let surface = |id, kind, title: &str, running| SurfaceInfo {
            id: SurfaceId(id),
            kind,
            title: title.to_owned(),
            icon: SurfaceIcon::Terminal,
            directory: "/work/deck".to_owned(),
            project: None,
            running,
        };
        let shell = SurfaceKind::Terminal {
            program: None,
            arguments: Vec::new(),
        };
        let codex = SurfaceKind::Terminal {
            program: Some("codex".to_owned()),
            arguments: Vec::new(),
        };
        assert_eq!(
            surface_lines(&[
                surface(1, shell, "zsh", true),
                surface(2, codex, "", false),
                surface(3, SurfaceKind::Neovim, "main.rs", true),
            ]),
            vec![
                "1\tterminal\trunning\tzsh\t/work/deck",
                "2\tterminal:codex\tended\t\t/work/deck",
                "3\tneovim\trunning\tmain.rs\t/work/deck",
            ]
        );
    }

    /// A host on a folder of its own, starting surfaces with `starter`, and
    /// the receiving end of its surface events, for a publisher to drain.
    pub(super) fn test_host(
        folder: &Path,
        starter: impl SurfaceStarter + 'static,
    ) -> (Host, Receiver<SurfaceEvent>) {
        let (events, receiver) = mpsc::channel();
        let identity = Identity::load_or_create_at(&folder.join("identity.key")).unwrap();
        let host = Host {
            monitor: Weak::new(),
            work: workbench::Workbench::load(folder, &identity).unwrap(),
            identity,
            pairing: pairing::Pairing::load_from(folder.join("peers.json")).unwrap(),
            folder: folder.to_path_buf(),
            starter: Box::new(starter),
            surfaces: Mutex::new(BTreeMap::new()),
            clients: Mutex::new(HashMap::new()),
            saved: Mutex::new(SavedState::default()),
            events,
        };
        (host, receiver)
    }

    /// A surface whose program does nothing.
    struct StubSurface<F>(F);

    impl<F: Fn() -> SurfaceInfo + Send + Sync> Surface for StubSurface<F> {
        fn info(&self) -> SurfaceInfo {
            (self.0)()
        }

        fn snapshot(&self) -> Grid {
            Grid::blank(1, 1, Rgb::new(0, 0, 0), Rgb::new(0, 0, 0))
        }

        fn key(&self, _: &Key) -> anyhow::Result<()> {
            Ok(())
        }

        fn paste(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }

        fn resize(&self, _: u16, _: u16) -> anyhow::Result<()> {
            Ok(())
        }

        fn close(&self) {}
    }

    /// A start whose program exits before the start returns, and returns
    /// only well after the publisher could have handled that exit (it
    /// gathers events for `COALESCE`, 3 ms): the widest form of the race
    /// between a program's exit and the host listing it.
    struct ExitsWhileStarting;

    impl SurfaceStarter for ExitsWhileStarting {
        fn start(
            &self,
            _: &SavedSurface,
            info: SurfaceInfo,
            _: Option<&str>,
            notifier: Notifier,
            _: Option<&deck_protocol::control::Checkout>,
        ) -> anyhow::Result<Arc<dyn Surface>> {
            notifier.exited();
            std::thread::sleep(Duration::from_millis(100));
            Ok(Arc::new(StubSurface(move || info.clone())))
        }
    }

    /// A start whose program runs until the test hands its notifier back
    /// and has it report the exit.
    pub(super) struct ExitsWhenTold(pub(super) mpsc::Sender<Notifier>);

    impl SurfaceStarter for ExitsWhenTold {
        fn start(
            &self,
            _: &SavedSurface,
            info: SurfaceInfo,
            _: Option<&str>,
            notifier: Notifier,
            _: Option<&deck_protocol::control::Checkout>,
        ) -> anyhow::Result<Arc<dyn Surface>> {
            self.0.send(notifier)?;
            Ok(Arc::new(StubSurface(move || info.clone())))
        }
    }

    /// A client entry that receives what the host broadcasts, and its views.
    fn listening_client(host: &Host, client: u64) -> (Receiver<Outgoing>, Arc<views::ClientViews>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (sender, receiver) = mpsc::channel();
        let views = Arc::new(views::ClientViews::default());
        host.lock_clients().insert(
            client,
            Client {
                sender,
                views: Arc::clone(&views),
                peer_key: None,
                stream: stream.into(),
            },
        );
        (receiver, views)
    }

    /// The next message (not a frames wake) a listening client gets.
    fn next_message(received: &Receiver<Outgoing>) -> Option<HostMessage> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match received.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Outgoing::Message(message)) => return Some(message),
                Ok(Outgoing::Frames) => {}
                Err(_) => return None,
            }
        }
    }

    #[test]
    fn a_program_that_exits_while_starting_is_announced_then_ended_and_not_left_running() {
        let folder = tempfile::tempdir().unwrap();
        let (host, events) = test_host(folder.path(), ExitsWhileStarting);
        let host = Arc::new(host);
        let publisher_host = Arc::clone(&host);
        // Runs until the test process ends: the host it holds keeps its event
        // channel open.
        std::thread::Builder::new()
            .name("test-publisher".to_owned())
            .spawn(move || publish(&publisher_host, &events))
            .unwrap();
        let (broadcasts, _views) = listening_client(&host, 1);
        host.open(&SurfaceKind::Neovim, folder.path().display().to_string())
            .unwrap();
        let Some(HostMessage::Opened { surface }) = next_message(&broadcasts) else {
            panic!("the first broadcast was not Opened");
        };
        assert_eq!(
            next_message(&broadcasts),
            Some(HostMessage::Exited {
                surface: surface.id
            })
        );
        assert!(host.lock_surfaces().is_empty());
    }

    #[test]
    fn closing_a_surface_forgets_it_on_every_client_before_its_program_exits() {
        let folder = tempfile::tempdir().unwrap();
        let (notifiers, _notifier) = mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(notifiers));
        let clients = [listening_client(&host, 1), listening_client(&host, 2)];
        host.open(&SurfaceKind::Neovim, folder.path().display().to_string())
            .unwrap();
        let id = SurfaceId(1);
        for (received, views) in &clients {
            assert!(matches!(
                next_message(received),
                Some(HostMessage::Opened { .. })
            ));
            views.attach(id);
        }
        host.close(id).unwrap();
        host.exited(id, &Arc::new(()));
        assert_eq!(host.surface_list(&host.lock_surfaces()), Vec::new());
        for (received, views) in &clients {
            assert_eq!(
                next_message(received),
                Some(HostMessage::Closed { surface: id })
            );
            assert!(received.try_recv().is_err());
            assert!(!views.shows(id));
        }
    }

    #[test]
    fn a_surface_that_ends_leaves_no_view_behind_in_its_clients() {
        let folder = tempfile::tempdir().unwrap();
        let (notifiers, notifier) = mpsc::channel();
        let (host, events) = test_host(folder.path(), ExitsWhenTold(notifiers));
        let host = Arc::new(host);
        let publisher_host = Arc::clone(&host);
        // Runs until the test process ends, as above.
        std::thread::Builder::new()
            .name("test-publisher".to_owned())
            .spawn(move || publish(&publisher_host, &events))
            .unwrap();
        let (broadcasts, views) = listening_client(&host, 1);
        host.open(&SurfaceKind::Neovim, folder.path().display().to_string())
            .unwrap();
        let Some(HostMessage::Opened { surface }) = next_message(&broadcasts) else {
            panic!("the first broadcast was not Opened");
        };
        views.attach(surface.id);
        notifier
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .exited();
        assert_eq!(
            next_message(&broadcasts),
            Some(HostMessage::Exited {
                surface: surface.id
            })
        );
        assert!(!views.shows(surface.id));
        assert!(!host.surface_list(&host.lock_surfaces())[0].running);
        host.close(surface.id).unwrap();
        assert!(
            matches!(broadcasts.try_recv(), Ok(Outgoing::Message(HostMessage::Closed { surface: id })) if id == surface.id)
        );
        assert_eq!(host.surface_list(&host.lock_surfaces()), Vec::new());
    }

    #[test]
    fn a_failed_state_write_cannot_launch_rename_or_discard_a_surface() {
        let folder = tempfile::tempdir().unwrap();
        let (notifiers, started) = mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(notifiers));
        let (messages, views) = listening_client(&host, 1);
        let state = folder.path().join("state.json");
        let open = || host.open(&SurfaceKind::Neovim, folder.path().display().to_string());

        std::fs::create_dir(&state).unwrap();
        assert!(open().is_err());
        assert!(started.try_recv().is_err());
        assert!(messages.try_recv().is_err());
        assert_eq!(*host.lock_saved(), SavedState::default());

        std::fs::remove_dir(&state).unwrap();
        let id = open().unwrap();
        assert!(matches!(
            next_message(&messages),
            Some(HostMessage::Opened { .. })
        ));
        views.attach(id);
        host.rename(id, "original").unwrap();
        state::save_output(folder.path(), id, "unsaved edits").unwrap();
        let before = state::load(folder.path()).unwrap();
        std::fs::remove_file(&state).unwrap();
        std::fs::create_dir(&state).unwrap();
        assert!(host.rename(id, "replacement").is_err());
        assert_eq!(*host.lock_saved(), before);
        assert!(host.close(id).is_err());
        assert_eq!(*host.lock_saved(), before);
        assert!(host.surface(id).is_ok());
        assert!(views.shows(id));
        assert!(messages.try_recv().is_err());
        assert_eq!(
            state::load_output(folder.path(), id).unwrap().as_deref(),
            Some("unsaved edits")
        );

        std::fs::remove_dir(&state).unwrap();
        host.close(id).unwrap();
        assert_eq!(state::load(folder.path()).unwrap().surfaces, []);
        assert!(state::load_output(folder.path(), id).unwrap().is_none());
    }

    #[test]
    fn failed_editor_checkpoints_retry_only_the_latest_open_tab_contents() {
        let folder = tempfile::tempdir().unwrap();
        let (notifiers, _started) = mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(notifiers));
        let open = || host.open(&SurfaceKind::Neovim, ".".into()).unwrap();
        let closed = open();
        let editor = open();
        let (messages, views) = listening_client(&host, 1);
        views.attach(editor);
        let output = folder.path().join("output");
        std::fs::write(&output, b"blocked").unwrap();
        std::thread::scope(|scope| {
            let (sender, events) = mpsc::channel();
            let publisher = &host;
            std::thread::Builder::new()
                .name("test-publisher".into())
                .spawn_scoped(scope, move || publish(publisher, &events))
                .unwrap();
            let checkpoint = |id, text: &str| {
                sender
                    .send(SurfaceEvent::EditorCheckpoint(id, text.into()))
                    .unwrap();
            };
            for text in ["old", "current"] {
                checkpoint(closed, text);
                checkpoint(editor, text);
                // A frame wake confirms the publisher processed both saves
                // while the output directory was unavailable.
                sender.send(SurfaceEvent::Changed(editor)).unwrap();
                assert!(matches!(messages.recv_timeout(WAIT), Ok(Outgoing::Frames)));
                views.take_dirty();
            }
            host.close(closed).unwrap();
            std::fs::remove_file(output).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while state::load_output(folder.path(), editor).unwrap().is_none() {
                assert!(
                    Instant::now() < deadline,
                    "no retry while the editor was idle"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        assert_eq!(
            state::load_output(folder.path(), editor)
                .unwrap()
                .as_deref(),
            Some("current")
        );
        assert_eq!(state::load_output(folder.path(), closed).unwrap(), None);
    }

    #[test]
    fn an_exhausted_surface_number_cannot_wrap() {
        let folder = tempfile::tempdir().unwrap();
        let (host, _events) = test_host(folder.path(), ExitsWhileStarting);
        host.lock_saved().next_surface = u64::MAX;
        assert!(host.open(&SurfaceKind::Neovim, ".".to_owned()).is_err());
    }

    #[test]
    fn a_broadcast_during_the_surface_snapshot_cannot_precede_welcome() {
        let folder = tempfile::tempdir().unwrap();
        let (notifiers, _started) = mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(notifiers));
        let host = Arc::new(host);
        let id = host.open(&SurfaceKind::Neovim, ".".into()).unwrap();
        {
            let mut surfaces = host.lock_surfaces();
            let running = Arc::get_mut(surfaces.get_mut(&id).unwrap()).unwrap();
            let info = running.program.info();
            let host = Arc::downgrade(&host);
            running.program = Arc::new(StubSurface(move || {
                host.upgrade().unwrap().broadcast(&HostMessage::Done {
                    message: "during".into(),
                });
                info.clone()
            }));
        }
        let (messages, _views) = listening_client(&host, 1);
        let client = host.lock_clients().remove(&1).unwrap();
        host.welcome_client(1, client).unwrap();
        let after = HostMessage::Done {
            message: "after".into(),
        };
        host.broadcast(&after);
        assert!(matches!(
            next_message(&messages),
            Some(HostMessage::Welcome { .. })
        ));
        assert_eq!(next_message(&messages), Some(after));
    }

    #[test]
    fn a_machine_unpaired_as_it_connects_is_not_listed() {
        let folder = tempfile::tempdir().unwrap();
        let (host, _events) = test_host(folder.path(), starter::ProgramStarter);
        let key = [0xab_u8; 32];
        let code = host
            .pairing
            .request(&key, &[1, 2, 3, 4], "laptop", None)
            .unwrap();
        host.pairing.approve(&code).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (sender, messages) = mpsc::channel();
        let client = || Client {
            sender: sender.clone(),
            views: Arc::default(),
            peer_key: Some(secure::key_to_hex(&key)),
            stream: stream.try_clone().unwrap().into(),
        };
        host.welcome_client(1, client()).unwrap();
        assert!(matches!(
            next_message(&messages),
            Some(HostMessage::Welcome { .. })
        ));
        host.unpair("laptop").unwrap();
        // A connection that passed `serve`'s first check before the
        // unpairing, and is listed only after it looked for connections.
        assert!(host.welcome_client(2, client()).is_err());
        assert!(
            messages.try_recv().is_err(),
            "the unpaired client was sent a welcome"
        );
        let listed: Vec<u64> = host.lock_clients().keys().copied().collect();
        assert_eq!(listed, vec![1]);
    }

    #[test]
    fn pairing_lists_waiting_and_paired_machines_as_they_are_typed_back() {
        let lines = pairing_lines(
            &[PairingRequest {
                code: "868545".to_owned(),
                machine: "GLADOS".to_owned(),
                fingerprint: "7da3213e23a5743d".to_owned(),
            }],
            &[PairedMachine {
                machine: "laptop".to_owned(),
                fingerprint: "abababababababab".to_owned(),
                // 2026-12-16T22:54:32Z.
                paired_at: 1_797_461_672,
            }],
        );
        assert_eq!(
            lines,
            vec![
                "waiting to pair (deck-host approve <code>):",
                "  868545  GLADOS  (key 7da3213e23a5743d)",
                "paired (deck-host unpair <name or key>):",
                "  laptop  (key abababababababab)  paired 2026-12-16",
            ]
        );
        assert_eq!(
            pairing_lines(&[], &[]),
            vec!["no machine is waiting to pair", "no machine is paired"]
        );
    }

    fn codex(id: u64, directory: &str, opened_at: u64, ended_at: Option<u64>) -> SavedSurface {
        SavedSurface {
            id: SurfaceId(id),
            kind: SurfaceKind::Terminal {
                program: Some("codex".to_owned()),
                arguments: Vec::new(),
            },
            directory: directory.to_owned(),
            scope: None,
            title: String::new(),
            agent_session: None,
            forked_from: None,
            resumed: false,
            codex_link: None,
            opened_at,
            custom_title: None,
            ended_at,
        }
    }

    #[test]
    fn simultaneous_codex_tabs_wait_for_their_own_thread_even_across_a_restart() {
        let sessions = tempfile::tempdir().unwrap();
        let now = agents::now();
        let mut saved = SavedState {
            next_surface: 3,
            surfaces: vec![codex(1, "/work", now, None), codex(2, "/work", now, None)],
        };
        let first = "01a28270-e4f9-74e3-9a0d-06a3b8d6e105";
        let second = "01a28270-e4f9-7271-ba2f-12442f729297";
        saved.surfaces[0].codex_link = Some(CodexLink::Prefix(first[..29].to_owned()));
        saved.surfaces[1].codex_link = Some(CodexLink::Waiting);
        write_session(sessions.path(), second, "/work", now * 1000);
        assert!(!claim_codex_sessions_in(&mut saved, sessions.path()));
        saved.surfaces[1].codex_link = Some(CodexLink::Prefix(second[..29].to_owned()));
        assert!(claim_codex_sessions_in(&mut saved, sessions.path()));
        assert_eq!(saved.surfaces[1].agent_session.as_deref(), Some(second));
        assert_eq!(saved.surfaces[0].agent_session, None);
        write_session(sessions.path(), first, "/work", now * 1000);
        prepare_restart(&mut saved, Some(sessions.path()), now + 10);
        assert_eq!(saved.surfaces[0].agent_session.as_deref(), Some(first));
        assert_eq!(saved.surfaces[1].agent_session.as_deref(), Some(second));
    }

    #[test]
    fn an_ended_codex_surface_leaves_a_later_session_to_a_running_one() {
        let sessions = tempfile::tempdir().unwrap();
        let now = agents::now();
        let mut saved = SavedState {
            next_surface: 3,
            surfaces: vec![
                codex(1, "/work/deck", now - 100, Some(now - 60)),
                codex(2, "/work/deck", now - 30, None),
            ],
        };
        // Started by surface 2's Codex, 1.5 s after it opened.
        write_session(
            sessions.path(),
            "later",
            "/work/deck",
            (now - 30) * 1000 + 1500,
        );
        assert!(claim_codex_sessions_in(&mut saved, sessions.path()));
        assert_eq!(saved.surfaces[0].agent_session, None);
        assert_eq!(saved.surfaces[1].agent_session.as_deref(), Some("later"));
    }

    #[test]
    fn a_restore_claims_sessions_with_nothing_running() {
        // A restore claims before it starts anything, from saved state
        // alone: a surface that was running, and one that ended after it
        // started its session, both get theirs.
        let sessions = tempfile::tempdir().unwrap();
        let now = agents::now();
        let mut saved = SavedState {
            next_surface: 3,
            surfaces: vec![
                codex(1, "/work/running", now - 30, None),
                codex(2, "/work/ended", now - 30, Some(now + 60)),
            ],
        };
        write_session(
            sessions.path(),
            "running-session",
            "/work/running",
            (now - 30) * 1000 + 1500,
        );
        write_session(
            sessions.path(),
            "ended-session",
            "/work/ended",
            (now - 30) * 1000 + 1500,
        );
        prepare_restart(&mut saved, Some(sessions.path()), now + 10);
        assert_eq!(
            saved.surfaces[0].agent_session.as_deref(),
            Some("running-session")
        );
        assert_eq!(
            saved.surfaces[1].agent_session.as_deref(),
            Some("ended-session")
        );
    }

    #[test]
    fn a_restarted_codex_surface_claims_no_session_from_before_the_restart() {
        // Surface 1 ended without a session; a session started in its folder
        // after that (a closed tab's, or one run from a shell) is not its,
        // neither at the restore nor once its program runs again.
        let sessions = tempfile::tempdir().unwrap();
        let now = agents::now();
        let mut saved = SavedState {
            next_surface: 2,
            surfaces: vec![codex(1, "/work/deck", now - 100, Some(now - 60))],
        };
        write_session(sessions.path(), "not-mine", "/work/deck", now * 1000);
        prepare_restart(&mut saved, Some(sessions.path()), now + 10);
        assert_eq!(saved.surfaces[0].agent_session, None);
        assert_eq!(saved.surfaces[0].ended_at, None);
        assert!(!claim_codex_sessions_in(&mut saved, sessions.path()));
        assert_eq!(saved.surfaces[0].agent_session, None);
    }
}

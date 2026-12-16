//! The Deck host: owns this machine's surfaces and serves them to clients.
//!
//! Usage: `deck-host [address]`, listening on `127.0.0.1:7711` by default.
//! Surfaces outlive clients: a client that disconnects and returns finds its
//! terminals and editors as it left them. They outlive the host too: it
//! saves them (`state.rs`) and brings them back when it starts.

mod agents;
mod keys;
mod neovim;
mod palette;
mod state;
mod surface;
mod terminal;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufReader, BufWriter};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Context as _;
use deck_protocol::{
    ClientMessage, DEFAULT_ADDRESS, HostMessage, PROTOCOL_VERSION, SurfaceIcon, SurfaceId,
    SurfaceInfo, SurfaceKind, paths, read_frame, write_frame,
};

use crate::agents::{Agent, SessionArguments};
use crate::state::{SavedState, SavedSurface};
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

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
    let address = std::env::args()
        .nth(1)
        .unwrap_or_else(|| DEFAULT_ADDRESS.to_owned());
    let listener =
        TcpListener::bind(&address).with_context(|| format!("listening on {address}"))?;
    let bound = listener.local_addr().context("reading the bound address")?;
    // The one line on stdout, so a caller that asked for port 0 learns the
    // port; logs go to stderr.
    #[expect(
        clippy::print_stdout,
        reason = "the bound address is the host's output"
    )]
    {
        println!("listening on {bound}");
    }
    if let Err(error) =
        paths::host_dir().and_then(|folder| paths::write_pid_file(&folder, "host.pid"))
    {
        tracing::warn!(
            error = format!("{error:#}"),
            "could not record the host's process id"
        );
    }

    // Loaded after the bind, so a second host refused the port never starts
    // a copy of every surface.
    let saved = state::load()?;
    let (events, event_receiver) = mpsc::channel();
    let host = Arc::new(Host {
        surfaces: Mutex::new(BTreeMap::new()),
        clients: Mutex::new(HashMap::new()),
        next_surface: AtomicU64::new(saved.next_surface.max(1)),
        saved: Mutex::new(saved),
        events,
    });
    host.restore();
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

    let mut next_client = 1_u64;
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                tracing::warn!(%error, "could not accept a connection");
                continue;
            }
        };
        let client = next_client;
        next_client += 1;
        let host = Arc::clone(&host);
        let spawned = std::thread::Builder::new()
            .name(format!("client-{client}"))
            .spawn(move || {
                if let Err(error) = serve(&host, stream, client) {
                    tracing::warn!(
                        client,
                        error = format!("{error:#}"),
                        "client connection failed"
                    );
                }
                host.lock_clients().remove(&client);
                tracing::info!(client, "client disconnected");
            });
        if let Err(error) = spawned {
            tracing::error!(%error, "could not start a client thread");
        }
    }
    Ok(())
}

struct Host {
    /// The surfaces whose programs are running.
    surfaces: Mutex<BTreeMap<SurfaceId, Arc<dyn Surface>>>,
    clients: Mutex<HashMap<u64, Client>>,
    next_surface: AtomicU64,
    /// Every surface not closed from a client, running or not, as saved.
    saved: Mutex<SavedState>,
    events: Sender<SurfaceEvent>,
}

struct Client {
    sender: Sender<HostMessage>,
    attached: BTreeSet<SurfaceId>,
}

impl Host {
    fn lock_surfaces(&self) -> std::sync::MutexGuard<'_, BTreeMap<SurfaceId, Arc<dyn Surface>>> {
        self.surfaces.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_clients(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Client>> {
        self.clients.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn surface(&self, id: SurfaceId) -> anyhow::Result<Arc<dyn Surface>> {
        self.lock_surfaces()
            .get(&id)
            .cloned()
            .with_context(|| format!("there is no surface {}", id.0))
    }

    fn broadcast(&self, message: &HostMessage) {
        for client in self.lock_clients().values() {
            // A client whose writer stopped is being removed by its own
            // thread; it no longer needs messages.
            let _unsent = client.sender.send(message.clone()).is_err();
        }
    }

    fn lock_saved(&self) -> std::sync::MutexGuard<'_, SavedState> {
        self.saved.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn open(&self, kind: &SurfaceKind, directory: String) -> anyhow::Result<SurfaceInfo> {
        let id = SurfaceId(self.next_surface.fetch_add(1, Ordering::Relaxed));
        let agent = agent_of(kind);
        let record = SavedSurface {
            id,
            kind: kind.clone(),
            directory,
            title: default_title(kind),
            agent_session: agent.and_then(Agent::new_session),
            opened_at: agents::now(),
            custom_title: None,
        };
        let surface = self.start(&record, false, None)?;
        let info = surface.info();
        self.lock_surfaces().insert(id, surface);
        let mut saved = self.lock_saved();
        saved.next_surface = self.next_surface.load(Ordering::Relaxed);
        saved.surfaces.push(record);
        persist(&saved);
        drop(saved);
        tracing::info!(surface = id.0, title = info.title, "opened a surface");
        Ok(info)
    }

    /// Starts a saved surface's program. `restoring` means the host is
    /// bringing it back after a restart, with the output saved before it.
    fn start(
        &self,
        record: &SavedSurface,
        restoring: bool,
        restored_output: Option<&str>,
    ) -> anyhow::Result<Arc<dyn Surface>> {
        let notifier = Notifier {
            surface: record.id,
            events: self.events.clone(),
        };
        let info = SurfaceInfo {
            id: record.id,
            kind: record.kind.clone(),
            title: record.title.clone(),
            icon: icon_of(&record.kind),
            directory: record.directory.clone(),
        };
        Ok(match &record.kind {
            SurfaceKind::Terminal { program, arguments } => {
                let mut arguments = arguments.clone();
                if let Some(agent) = agent_of(&record.kind) {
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
            SurfaceKind::Neovim => neovim::NeovimSurface::spawn(info, notifier)?,
        })
    }

    /// Brings back every saved surface. One that cannot start (its folder is
    /// gone, its program uninstalled) is logged and dropped, so it does not
    /// fail again on every start.
    fn restore(&self) {
        // A Codex session the host had not found yet (Codex writes it a
        // little after starting) is looked for before the restart, so it is
        // resumed rather than lost. `opened_at` is kept as it was: moving it
        // to now would put the session out of the search's reach.
        claim_codex_sessions(self);
        let records = {
            let mut saved = self.lock_saved();
            for record in &mut saved.surfaces {
                record.title = default_title(&record.kind);
            }
            persist(&saved);
            saved.surfaces.clone()
        };
        let mut failed = Vec::new();
        for record in &records {
            let output = state::load_output(record.id).unwrap_or_else(|error| {
                tracing::warn!(error = format!("{error:#}"), "could not read saved output");
                None
            });
            match self.start(record, true, output.as_deref()) {
                Ok(surface) => {
                    self.lock_surfaces().insert(record.id, surface);
                    tracing::info!(
                        surface = record.id.0,
                        title = record.title,
                        "restored a surface"
                    );
                }
                Err(error) => {
                    tracing::error!(
                        surface = record.id.0,
                        error = format!("{error:#}"),
                        "could not restore a surface; dropping it"
                    );
                    failed.push(record.id);
                }
            }
        }
        if !failed.is_empty() {
            let mut saved = self.lock_saved();
            saved.surfaces.retain(|record| !failed.contains(&record.id));
            persist(&saved);
        }
    }

    /// The surface's info as clients see it: its own, with the name the owner
    /// gave its tab in place of the automatic one.
    fn info_of(&self, surface: &dyn Surface) -> SurfaceInfo {
        let mut info = surface.info();
        let custom = self
            .lock_saved()
            .surfaces
            .iter()
            .find(|record| record.id == info.id)
            .and_then(|record| record.custom_title.clone());
        if let Some(custom) = custom {
            info.title = custom;
        }
        info
    }

    fn rename(&self, id: SurfaceId, name: &str) -> anyhow::Result<()> {
        let name = name.trim();
        let mut saved = self.lock_saved();
        let record = saved
            .surfaces
            .iter_mut()
            .find(|record| record.id == id)
            .with_context(|| format!("there is no surface {}", id.0))?;
        record.custom_title = (!name.is_empty()).then(|| name.to_owned());
        persist(&saved);
        drop(saved);
        // Sends every attached client the grid with the new title.
        let _sent = self.events.send(SurfaceEvent::Changed(id)).is_ok();
        Ok(())
    }

    /// Ends a surface for good: its program, its saved record and its saved
    /// output. A surface whose program already exited is only forgotten.
    fn close(&self, id: SurfaceId) -> anyhow::Result<()> {
        let running = self.lock_surfaces().get(&id).cloned();
        let mut saved = self.lock_saved();
        let was_saved = saved.surfaces.iter().any(|record| record.id == id);
        if running.is_none() && !was_saved {
            anyhow::bail!("there is no surface {}", id.0);
        }
        saved.surfaces.retain(|record| record.id != id);
        persist(&saved);
        drop(saved);
        if let Err(error) = state::remove_output(id) {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not remove saved output"
            );
        }
        if let Some(surface) = running {
            surface.close();
        }
        Ok(())
    }
}

fn agent_of(kind: &SurfaceKind) -> Option<Agent> {
    match kind {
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
        SurfaceKind::Neovim => String::new(),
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
        (_, Some(Agent::Claude)) => SurfaceIcon::ClaudeCode,
        (_, Some(Agent::Codex)) => SurfaceIcon::Codex,
        (SurfaceKind::Neovim, None) => SurfaceIcon::Neovim,
        (SurfaceKind::Terminal { .. }, None) => SurfaceIcon::Terminal,
    }
}

/// Saves the host's state; a failure is logged, since the running surfaces
/// are unaffected and the next change saves again.
fn persist(saved: &SavedState) {
    if let Err(error) = state::save(saved) {
        tracing::error!(
            error = format!("{error:#}"),
            "could not save the host's state"
        );
    }
}

/// Serves one client until it disconnects.
fn serve(host: &Arc<Host>, stream: TcpStream, client: u64) -> anyhow::Result<()> {
    stream.set_nodelay(true).context("setting TCP_NODELAY")?;
    let mut reader = BufReader::new(stream.try_clone().context("cloning the socket")?);
    let (sender, receiver) = mpsc::channel::<HostMessage>();
    let writer = std::thread::Builder::new()
        .name(format!("client-{client}-writer"))
        .spawn(move || write_messages(BufWriter::new(stream), &receiver))
        .context("starting the client's writer thread")?;

    let hello: Option<ClientMessage> = read_frame(&mut reader)?;
    match hello {
        Some(ClientMessage::Hello { protocol_version }) if protocol_version == PROTOCOL_VERSION => {
        }
        Some(ClientMessage::Hello { protocol_version }) => {
            let reason = format!(
                "this host speaks protocol {PROTOCOL_VERSION} and the client speaks {protocol_version}; update the older one"
            );
            let _unsent = sender.send(HostMessage::Refused { reason }).is_err();
            drop(sender);
            let _finished = writer.join();
            return Ok(());
        }
        other => anyhow::bail!("expected Hello first, got {other:?}"),
    }
    let running: Vec<Arc<dyn Surface>> = host.lock_surfaces().values().cloned().collect();
    let surfaces = running
        .iter()
        .map(|surface| host.info_of(surface.as_ref()))
        .collect();
    sender
        .send(HostMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            surfaces,
        })
        .context("the client's writer stopped")?;
    host.lock_clients().insert(
        client,
        Client {
            sender: sender.clone(),
            attached: BTreeSet::new(),
        },
    );
    tracing::info!(client, "client connected");

    while let Some(message) = read_frame::<ClientMessage>(&mut reader)? {
        if let Err(error) = handle(host, client, &sender, message) {
            let message = format!("{error:#}");
            tracing::warn!(client, message, "request failed");
            let _unsent = sender.send(HostMessage::Error { message }).is_err();
        }
    }
    host.lock_clients().remove(&client);
    drop(sender);
    let _finished = writer.join();
    Ok(())
}

fn handle(
    host: &Host,
    client: u64,
    sender: &Sender<HostMessage>,
    message: ClientMessage,
) -> anyhow::Result<()> {
    match message {
        ClientMessage::Hello { .. } => anyhow::bail!("Hello sent twice"),
        ClientMessage::Open { kind, directory } => {
            let surface = host.open(&kind, directory)?;
            host.broadcast(&HostMessage::Opened { surface });
        }
        ClientMessage::Attach { surface } => {
            let source = host.surface(surface)?;
            let grid = source.snapshot();
            let title = host.info_of(source.as_ref()).title;
            if let Some(entry) = host.lock_clients().get_mut(&client) {
                entry.attached.insert(surface);
            }
            sender
                .send(HostMessage::Grid {
                    surface,
                    grid,
                    title,
                })
                .context("the client's writer stopped")?;
        }
        ClientMessage::Detach { surface } => {
            if let Some(entry) = host.lock_clients().get_mut(&client) {
                entry.attached.remove(&surface);
            }
        }
        ClientMessage::Key { surface, key } => host.surface(surface)?.key(&key)?,
        ClientMessage::Paste { surface, text } => host.surface(surface)?.paste(&text)?,
        ClientMessage::Resize {
            surface,
            rows,
            columns,
        } => host.surface(surface)?.resize(rows, columns)?,
        ClientMessage::Close { surface } => host.close(surface)?,
        ClientMessage::Rename { surface, name } => host.rename(surface, &name)?,
    }
    Ok(())
}

/// Saves each terminal's output when it has changed, every `SAVE_INTERVAL`.
fn save_output_periodically(host: &Host) {
    loop {
        std::thread::sleep(SAVE_INTERVAL);
        let surfaces: Vec<(SurfaceId, Arc<dyn Surface>)> = host
            .lock_surfaces()
            .iter()
            .map(|(id, surface)| (*id, Arc::clone(surface)))
            .collect();
        for (id, surface) in surfaces {
            let Some(text) = surface.unsaved_output() else {
                continue;
            };
            // A surface closed since the list was taken must not leave its
            // output behind.
            if !host
                .lock_saved()
                .surfaces
                .iter()
                .any(|record| record.id == id)
            {
                continue;
            }
            if let Err(error) = state::save_output(id, &text) {
                tracing::warn!(
                    surface = id.0,
                    error = format!("{error:#}"),
                    "could not save output"
                );
            }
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
    let mut claimed: Vec<String> = saved
        .surfaces
        .iter()
        .filter_map(|record| record.agent_session.clone())
        .collect();
    let mut changed = false;
    // Oldest surface first, so two Codex tabs opened in one folder take
    // their sessions in the order they started them.
    let mut order: Vec<usize> = (0..saved.surfaces.len()).collect();
    order.sort_by_key(|&index| saved.surfaces[index].opened_at);
    for index in order {
        let record = &saved.surfaces[index];
        if record.agent_session.is_some() || agent_of(&record.kind) != Some(Agent::Codex) {
            continue;
        }
        let Some(session) =
            agents::find_codex_session(&sessions, &record.directory, record.opened_at, &claimed)
        else {
            continue;
        };
        tracing::info!(surface = record.id.0, session, "found the Codex session");
        claimed.push(session.clone());
        saved.surfaces[index].agent_session = Some(session);
        changed = true;
    }
    if changed {
        persist(&saved);
    }
}

fn write_messages(mut writer: BufWriter<TcpStream>, receiver: &Receiver<HostMessage>) {
    loop {
        match receiver.recv_timeout(WAIT) {
            Ok(message) => {
                if let Err(error) = write_frame(&mut writer, &message) {
                    tracing::info!(error = format!("{error:#}"), "stopped writing to a client");
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Sends each changed surface's grid to the clients attached to it, and
/// tells every client about surfaces that ended.
fn publish(host: &Host, events: &Receiver<SurfaceEvent>) {
    loop {
        let first = match events.recv_timeout(WAIT) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        std::thread::sleep(COALESCE);
        let mut changed = BTreeSet::new();
        let mut exited = BTreeSet::new();
        for event in std::iter::once(first).chain(events.try_iter()) {
            match event {
                SurfaceEvent::Changed(surface) => {
                    changed.insert(surface);
                }
                SurfaceEvent::Exited(surface) => {
                    exited.insert(surface);
                }
            }
        }
        for surface in &changed - &exited {
            let Ok(source) = host.surface(surface) else {
                continue;
            };
            let grid = source.snapshot();
            let title = host.info_of(source.as_ref()).title;
            for client in host.lock_clients().values() {
                if client.attached.contains(&surface) {
                    let message = HostMessage::Grid {
                        surface,
                        grid: grid.clone(),
                        title: title.clone(),
                    };
                    let _unsent = client.sender.send(message).is_err();
                }
            }
        }
        for surface in exited {
            host.lock_surfaces().remove(&surface);
            tracing::info!(surface = surface.0, "surface ended");
            host.broadcast(&HostMessage::Closed { surface });
        }
    }
}

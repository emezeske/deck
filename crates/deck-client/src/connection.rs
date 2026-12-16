//! The client's connection to one host: the surfaces the host has, their
//! latest grids, and a way to send it messages.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufReader, BufWriter, ErrorKind};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use deck_protocol::{
    ClientMessage, Grid, HostMessage, PROTOCOL_VERSION, SurfaceId, SurfaceInfo, paths, read_frame,
    write_frame,
};
use futures::StreamExt as _;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global};

/// How long the writer waits for a message before checking whether to stop.
const WAIT: Duration = Duration::from_secs(1);

/// How long a host the client started may take to accept a connection. It
/// restores every saved surface before it accepts, so this is generous.
const HOST_START_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) enum ConnectionEvent {
    /// The host answered; `surfaces` is complete from here on.
    Connected,
    Opened(SurfaceId),
    Grid(SurfaceId),
    Closed(SurfaceId),
}

pub(crate) enum Status {
    Connecting,
    Connected,
    Failed(String),
}

pub(crate) struct Connection {
    pub(crate) status: Status,
    pub(crate) surfaces: BTreeMap<SurfaceId, SurfaceInfo>,
    grids: HashMap<SurfaceId, Arc<Grid>>,
    sender: Sender<ClientMessage>,
}

impl EventEmitter<ConnectionEvent> for Connection {}

/// The connection every panel reaches through the app, so a panel rebuilt
/// from a saved layout can find it.
pub(crate) struct ConnectionGlobal(pub(crate) Entity<Connection>);

impl Global for ConnectionGlobal {}

impl Connection {
    /// Connects to a host in the background. Messages sent before the
    /// connection is up wait in the queue and go out after the handshake.
    pub(crate) fn start(address: String, cx: &mut App) -> Entity<Self> {
        let (sender, outgoing) = mpsc::channel::<ClientMessage>();
        let (incoming_sender, mut incoming) = unbounded::<Result<HostMessage, String>>();
        let connection = cx.new(|_| Self {
            status: Status::Connecting,
            surfaces: BTreeMap::new(),
            grids: HashMap::new(),
            sender,
        });
        let spawned = std::thread::Builder::new()
            .name("connection".to_owned())
            .spawn(move || {
                if let Err(error) = run(&address, outgoing, &incoming_sender) {
                    let _unsent = incoming_sender
                        .unbounded_send(Err(format!("{error:#}")))
                        .is_err();
                }
            });
        if let Err(error) = spawned {
            connection.update(cx, |connection, _| {
                connection.status = Status::Failed(format!("could not start a thread: {error}"));
            });
        }
        let weak = connection.downgrade();
        cx.spawn(async move |cx| {
            while let Some(message) = incoming.next().await {
                let updated = weak.update(cx, |connection, cx| match message {
                    Ok(message) => connection.receive(message, cx),
                    Err(error) => {
                        tracing::error!(error, "connection to the host failed");
                        connection.status = Status::Failed(error);
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
        connection
    }

    pub(crate) fn send(&self, message: ClientMessage) {
        // The writer only stops when the connection has failed, which the
        // status already shows.
        if self.sender.send(message).is_err() {
            tracing::debug!("a message after the connection ended");
        }
    }

    pub(crate) fn grid(&self, surface: SurfaceId) -> Option<Arc<Grid>> {
        self.grids.get(&surface).cloned()
    }

    fn receive(&mut self, message: HostMessage, cx: &mut Context<'_, Self>) {
        match message {
            HostMessage::Welcome { surfaces, .. } => {
                self.status = Status::Connected;
                self.surfaces = surfaces
                    .into_iter()
                    .map(|surface| (surface.id, surface))
                    .collect();
                cx.emit(ConnectionEvent::Connected);
            }
            HostMessage::Refused { reason } => {
                tracing::error!(reason, "the host refused this client");
                self.status = Status::Failed(reason);
            }
            HostMessage::Opened { surface } => {
                let id = surface.id;
                self.surfaces.insert(id, surface);
                cx.emit(ConnectionEvent::Opened(id));
            }
            HostMessage::Grid {
                surface,
                grid,
                title,
            } => {
                if let Some(info) = self.surfaces.get_mut(&surface) {
                    info.title = title;
                }
                self.grids.insert(surface, Arc::new(grid));
                cx.emit(ConnectionEvent::Grid(surface));
            }
            HostMessage::Closed { surface } => {
                // The grid stays, so an ended surface's tab keeps its last
                // screen.
                self.surfaces.remove(&surface);
                cx.emit(ConnectionEvent::Closed(surface));
            }
            HostMessage::Error { message } => tracing::warn!(message, "the host reported an error"),
        }
        cx.notify();
    }
}

/// Connects, says hello, then reads host messages until the connection ends,
/// while a second thread writes the queued client messages.
fn run(
    address: &str,
    outgoing: Receiver<ClientMessage>,
    incoming: &UnboundedSender<Result<HostMessage, String>>,
) -> anyhow::Result<()> {
    let stream = connect_or_start_host(address)?;
    stream.set_nodelay(true).context("setting TCP_NODELAY")?;
    let mut writer = BufWriter::new(stream.try_clone().context("cloning the socket")?);
    write_frame(
        &mut writer,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
    )?;
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("connection-writer".to_owned())
            .spawn_scoped(scope, move || write_messages(writer, &outgoing))
            .context("starting the writer thread")?;
        let mut reader = BufReader::new(stream);
        while let Some(message) = read_frame::<HostMessage>(&mut reader)? {
            if incoming.unbounded_send(Ok(message)).is_err() {
                break;
            }
        }
        // Closing the socket ends the writer's next write, and with it the
        // scope.
        let _closed = reader.get_ref().shutdown(std::net::Shutdown::Both).is_err();
        anyhow::bail!("the host closed the connection")
    })
}

/// Connects to the host, first starting it when it is this machine's and is
/// not running, so starting Deck is starting the client.
fn connect_or_start_host(address: &str) -> anyhow::Result<TcpStream> {
    match TcpStream::connect(address) {
        Ok(stream) => return Ok(stream),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused && is_loopback(address) => {}
        Err(error) => return Err(error).with_context(|| format!("connecting to {address}")),
    }
    let log = start_host(address)?;
    let deadline = Instant::now() + HOST_START_TIMEOUT;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        match TcpStream::connect(address) {
            Ok(stream) => return Ok(stream),
            Err(error) if Instant::now() >= deadline => {
                return Err(error).with_context(|| {
                    format!(
                        "started the host, but it did not accept a connection within {} s; its log is {}",
                        HOST_START_TIMEOUT.as_secs(),
                        log.display()
                    )
                });
            }
            Err(_) => {}
        }
    }
}

fn is_loopback(address: &str) -> bool {
    address
        .parse::<SocketAddr>()
        .is_ok_and(|address| address.ip().is_loopback())
}

/// Starts `deck-host` from beside this client, detached so that it outlives
/// the client, logging to the host's state folder. Returns the log's path.
fn start_host(address: &str) -> anyhow::Result<PathBuf> {
    let host = std::env::current_exe()
        .context("finding the client's own path")?
        .with_file_name(format!("deck-host{}", std::env::consts::EXE_SUFFIX));
    let folder = paths::host_dir()?;
    std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
    let log_path = folder.join("host.log");
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    let spawn = |detach_flags: u32| -> std::io::Result<()> {
        let mut command = Command::new(&host);
        command
            .arg(address)
            .current_dir(&folder)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?);
        detach(&mut command, detach_flags);
        command.spawn().map(drop)
    };
    // Leaving the client's job object keeps the host alive when whatever
    // started the client ends its whole job; a job that forbids leaving
    // refuses the start, and the host then starts inside it.
    spawn(DETACH_FLAGS | BREAKAWAY_FROM_JOB)
        .or_else(|_| spawn(DETACH_FLAGS))
        .with_context(|| format!("starting {}", host.display()))?;
    tracing::info!(host = %host.display(), "started the host");
    Ok(log_path)
}

/// No console, and its own process group, so a Ctrl+C or a closing console
/// never reaches the host.
#[cfg(windows)]
const DETACH_FLAGS: u32 = 0x0000_0008 | 0x0000_0200;
#[cfg(windows)]
const BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
#[cfg(not(windows))]
const DETACH_FLAGS: u32 = 0;
#[cfg(not(windows))]
const BREAKAWAY_FROM_JOB: u32 = 0;

#[cfg(windows)]
fn detach(command: &mut Command, flags: u32) {
    use std::os::windows::process::CommandExt as _;
    command.creation_flags(flags);
}

/// Its own process group, so the terminal's signals never reach the host.
#[cfg(not(windows))]
fn detach(command: &mut Command, _flags: u32) {
    use std::os::unix::process::CommandExt as _;
    command.process_group(0);
}

fn write_messages(mut writer: BufWriter<TcpStream>, outgoing: &Receiver<ClientMessage>) {
    loop {
        match outgoing.recv_timeout(WAIT) {
            Ok(message) => {
                if let Err(error) = write_frame(&mut writer, &message) {
                    tracing::info!(error = format!("{error:#}"), "stopped writing to the host");
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // Notices a dead socket even when there is nothing to send.
                if writer.get_ref().peer_addr().is_err() {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

//! The client's connection to one host: the surfaces the host has, their
//! latest grids, and a way to send it messages.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufReader, BufWriter, ErrorKind, Read as _, Seek as _, SeekFrom};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use deck_protocol::secure::{self, Identity, SecureReader, SecureWriter, key_to_hex};
use deck_protocol::{
    ClientMessage, Grid, HostMessage, PROTOCOL_VERSION, SurfaceId, SurfaceInfo, paths,
};
use futures::StreamExt as _;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global, WindowId};

/// How long the writer waits for a message before checking whether to stop.
const WAIT: Duration = Duration::from_secs(1);

/// How long a host the client started may take to accept a connection. It
/// restores every saved surface before it accepts, so this is generous.
const HOST_START_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the host has to finish the handshake and answer.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the client checks whether a host it started has exited.
const REAP_INTERVAL: Duration = Duration::from_secs(5);

/// How often a machine waiting to be paired asks again.
const PAIRING_RETRY: Duration = Duration::from_secs(3);

/// How long one address may take to accept a connection, when a host has
/// several (one per network it answered discovery on).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// What the connection thread tells the window.
enum Incoming {
    /// The handshake finished: whether the host is on this machine, its key,
    /// and the address that answered.
    Connected {
        local: bool,
        host_key: Vec<u8>,
        address: String,
    },
    /// The host's key is pinned under no address: a host this machine has
    /// not connected to before. Its fingerprint.
    NewHost(String),
    Message(HostMessage),
    Failed(String),
}

pub(crate) enum ConnectionEvent {
    /// The host answered; `surfaces` is complete from here on.
    Connected,
    Opened(SurfaceId),
    Grid(SurfaceId),
    Closed(SurfaceId),
}

pub(crate) enum Status {
    Connecting,
    /// The host does not know this machine yet; approving this code on the
    /// host's machine pairs it.
    Pairing(String),
    Connected,
    Failed(String),
}

pub(crate) struct Connection {
    pub(crate) status: Status,
    /// Whether the host is on this machine, so new surfaces open in the
    /// client's own folder rather than the host's home.
    pub(crate) local: bool,
    /// The host's key and the address that answered, once connected.
    pub(crate) host: Option<(Vec<u8>, String)>,
    /// The host's fingerprint, when this machine had never connected to it
    /// before this connection: a typed address is trusted on first use, so
    /// the window says so.
    pub(crate) new_host: Option<String>,
    pub(crate) surfaces: BTreeMap<SurfaceId, SurfaceInfo>,
    /// Why the host could not open the last tab asked of it (its program
    /// would not start), shown until dismissed or replaced by the next.
    pub(crate) notice: Option<String>,
    grids: HashMap<SurfaceId, Arc<Grid>>,
    sender: Sender<ClientMessage>,
}

impl EventEmitter<ConnectionEvent> for Connection {}

/// Each window's connection, by window: every window shows one host, and a
/// panel rebuilt from a saved layout finds its window's connection here.
#[derive(Default)]
pub(crate) struct Connections(pub(crate) HashMap<WindowId, Entity<Connection>>);

impl Global for Connections {}

impl Connection {
    /// Connects to a host in the background, trying `addresses` in turn (a
    /// host answers discovery from every network it is on). Messages sent
    /// before the connection is up wait in the queue and go out after the
    /// handshake.
    ///
    /// `expected_key`, in hex, is the host the window is for, when known: a
    /// host answering with another key is refused before hello and the next
    /// address is tried, since discovery answers are unauthenticated and
    /// anyone may claim a known host's name and key. `start_host` is for
    /// this machine's own window only: it starts `deck-host` when nothing
    /// answers on a loopback address.
    pub(crate) fn start(
        addresses: Vec<String>,
        expected_key: Option<String>,
        start_host: bool,
        cx: &mut App,
    ) -> Entity<Self> {
        let (sender, outgoing) = mpsc::channel::<ClientMessage>();
        let (incoming_sender, mut incoming) = unbounded::<Incoming>();
        let connection = cx.new(|_| Self {
            status: Status::Connecting,
            // Until the handshake says, a surface opened early goes by the
            // address: one on this machine is almost surely its own host.
            local: addresses
                .first()
                .is_some_and(|address| is_loopback(address)),
            host: None,
            new_host: None,
            surfaces: BTreeMap::new(),
            notice: None,
            grids: HashMap::new(),
            sender,
        });
        let spawned = std::thread::Builder::new()
            .name("connection".to_owned())
            .spawn(move || {
                let destination = Destination {
                    addresses: &addresses,
                    expected_key: expected_key.as_deref(),
                    start_host,
                };
                if let Err(error) = run(&destination, outgoing, &incoming_sender) {
                    let _unsent = incoming_sender
                        .unbounded_send(Incoming::Failed(format!("{error:#}")))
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
                    Incoming::Connected {
                        local,
                        host_key,
                        address,
                    } => {
                        connection.local = local;
                        connection.host = Some((host_key, address));
                    }
                    Incoming::NewHost(fingerprint) => {
                        connection.new_host = Some(fingerprint);
                        cx.notify();
                    }
                    Incoming::Message(message) => connection.receive(message, cx),
                    Incoming::Failed(error) => {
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
                // The surface and its grid stay, so an ended surface's tab
                // keeps its icon and last screen.
                if let Some(info) = self.surfaces.get_mut(&surface) {
                    info.running = false;
                }
                cx.emit(ConnectionEvent::Closed(surface));
            }
            HostMessage::Error { message } => tracing::warn!(message, "the host reported an error"),
            HostMessage::OpenFailed { message } => {
                tracing::warn!(message, "the host could not open a surface");
                self.notice = Some(message);
            }
            HostMessage::PairingRequired { code } => self.status = Status::Pairing(code),
            // Answers to the command-line tools' requests, which a client
            // never sends.
            HostMessage::PairingRequests { .. }
            | HostMessage::Pairings { .. }
            | HostMessage::Done { .. } => {}
        }
        cx.notify();
    }
}

/// Which host a connection is for, and where to find it.
struct Destination<'a> {
    /// Tried in order.
    addresses: &'a [String],
    /// The host's key in hex, when the window knows which host it is for.
    expected_key: Option<&'a str>,
    /// Whether to start `deck-host` when a loopback address refuses: only
    /// for the window on this machine's own host. A typed loopback address
    /// in another window must not start a second host on this state
    /// folder, which would restore every saved surface a second time.
    start_host: bool,
}

/// Connects, says hello, then reads host messages until the connection ends,
/// while a second thread writes the queued client messages.
fn run(
    destination: &Destination<'_>,
    outgoing: Receiver<ClientMessage>,
    incoming: &UnboundedSender<Incoming>,
) -> anyhow::Result<()> {
    let identity = Identity::load_or_create().context("loading this machine's identity")?;
    let known_hosts = known_hosts_path()?;
    let mut shown_code: Option<String> = None;
    let (
        Welcomed {
            stream,
            mut reader,
            writer,
            local,
            host_key,
            welcome,
            ..
        },
        address,
    ) = loop {
        match attempt_any(destination, &identity, &known_hosts, shown_code.as_deref())? {
            (Attempt::Welcomed(welcomed), address) => {
                if let Some(fingerprint) = &welcomed.new_host {
                    send(incoming, Incoming::NewHost(fingerprint.clone()))?;
                }
                break (*welcomed, address);
            }
            (Attempt::Pairing { code, new_host }, _) => {
                if let Some(fingerprint) = new_host {
                    send(incoming, Incoming::NewHost(fingerprint))?;
                }
                send(
                    incoming,
                    Incoming::Message(HostMessage::PairingRequired { code: code.clone() }),
                )?;
                shown_code = Some(code);
                std::thread::sleep(PAIRING_RETRY);
            }
        }
    };
    send(
        incoming,
        Incoming::Connected {
            local,
            host_key,
            address,
        },
    )?;
    send(incoming, Incoming::Message(welcome))?;
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("connection-writer".to_owned())
            .spawn_scoped(scope, move || write_messages(writer, &outgoing))
            .context("starting the writer thread")?;
        while let Some(message) = reader.read_frame::<HostMessage>()? {
            if incoming.unbounded_send(Incoming::Message(message)).is_err() {
                break;
            }
        }
        // Closing the socket ends the writer's next write, and with it the
        // scope.
        let _closed = stream.shutdown(std::net::Shutdown::Both).is_err();
        anyhow::bail!("the host closed the connection")
    })
}

fn send(incoming: &UnboundedSender<Incoming>, message: Incoming) -> anyhow::Result<()> {
    incoming
        .unbounded_send(message)
        .map_err(|_| anyhow::anyhow!("the window closed"))
}

/// A connection the host accepted, with its first message.
struct Welcomed {
    stream: TcpStream,
    reader: SecureReader<BufReader<TcpStream>>,
    writer: SecureWriter<BufWriter<TcpStream>>,
    /// Whether the host is on this machine.
    local: bool,
    host_key: Vec<u8>,
    /// The host's fingerprint, when it was pinned under no address before
    /// this connection.
    new_host: Option<String>,
    welcome: HostMessage,
}

/// How one connection to the host ended up.
enum Attempt {
    Welcomed(Box<Welcomed>),
    /// The host does not know this machine; it closes the connection after
    /// telling it the code to approve.
    Pairing {
        code: String,
        /// As in `Welcomed`.
        new_host: Option<String>,
    },
}

/// Connects to the first of the destination's addresses that accepts and
/// answers the handshake as the expected host, in the order given (the
/// order it answered discovery in). Each gets `CONNECT_TIMEOUT` to accept,
/// so an address on a network this machine cannot reach costs seconds, not
/// the system's minutes-long connect timeout. An address where something
/// else answers (another machine given the host's old address, or one
/// claiming its key in discovery) is passed over for the next.
fn attempt_any(
    destination: &Destination<'_>,
    identity: &Identity,
    known_hosts: &Path,
    shown_code: Option<&str>,
) -> anyhow::Result<(Attempt, String)> {
    let mut failures = Vec::new();
    for address in destination.addresses {
        let connected = if destination.start_host && is_loopback(address) {
            connect_or_start_host(address)
        } else {
            connect_within(address, CONNECT_TIMEOUT)
        };
        let attempted = connected.and_then(|stream| {
            attempt(
                stream,
                identity,
                known_hosts,
                address,
                destination.expected_key,
                shown_code,
            )
        });
        match attempted {
            Ok(attempt) => return Ok((attempt, address.clone())),
            Err(error) => failures.push(format!("{error:#}")),
        }
    }
    if failures.is_empty() {
        anyhow::bail!("no address to connect to");
    }
    anyhow::bail!("{}", failures.join("; "))
}

/// Runs the handshake and says hello on a new connection. `expected_key`
/// is the host's key in hex, when the window knows which host it is for.
/// `shown_code` is the pairing code the window already shows, if it is
/// waiting to be approved: the host keeps it while it is still waiting
/// under it.
fn attempt(
    stream: TcpStream,
    identity: &Identity,
    known_hosts: &Path,
    address: &str,
    expected_key: Option<&str>,
    shown_code: Option<&str>,
) -> anyhow::Result<Attempt> {
    stream.set_nodelay(true).context("setting TCP_NODELAY")?;
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .context("setting the handshake timeout")?;
    let mut handshake_stream = stream.try_clone().context("cloning the socket")?;
    let (session, handshake) = secure::initiate(&mut handshake_stream, identity).with_context(|| {
        format!(
            "the handshake with the host at {address} failed; a host older than protocol 6, from before connections were encrypted, ends it this way: restart that host so it runs the same version as this client"
        )
    })?;
    // A host on this machine reads the same identity file.
    let local = handshake.remote_key == identity.public_key();
    // Before hello, so a host that is not the one chosen learns nothing,
    // not even this machine's name. The address pin below does not cover
    // this: an address seen first in discovery is pinned to nothing.
    if let Some(expected) = expected_key
        && key_to_hex(&handshake.remote_key) != expected
    {
        anyhow::bail!(
            "the host at {address} is not the one this window is for: its key differs from the key it was found or saved with"
        );
    }
    if !local {
        check_known_host(known_hosts, address, &handshake.remote_key)?;
    }
    // Decided before the key is pinned below: whether this machine has ever
    // connected to this host, at any address. The window says so when it
    // has not, since a typed address is trusted on first use.
    let new_host = if local {
        None
    } else {
        let key = key_to_hex(&handshake.remote_key);
        let pinned = self::known_hosts(known_hosts)?
            .values()
            .any(|known| *known == key);
        (!pinned).then(|| secure::fingerprint(&handshake.remote_key))
    };
    // One reader and one writer for the whole connection: each counts
    // its messages, and a second one would repeat the count.
    let (mut reader, mut writer) = session.split(
        BufReader::new(stream.try_clone().context("cloning the socket")?),
        BufWriter::new(stream.try_clone().context("cloning the socket")?),
    );
    writer.write_frame(&ClientMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        machine: paths::machine_name(),
        shown_code: shown_code.map(ToOwned::to_owned),
    })?;
    let first = reader
        .read_frame::<HostMessage>()?
        .context("the host closed the connection before answering")?;
    match first {
        HostMessage::PairingRequired { code } => {
            // The code must be this handshake's, or the one already shown
            // (which an earlier handshake's checked): a machine in the
            // middle could otherwise pass on the code the real host gave
            // it, and the person approving it would let that machine in.
            if code != secure::pairing_code(&handshake.hash) && Some(code.as_str()) != shown_code {
                anyhow::bail!(
                    "the host at {address} sent a pairing code this connection did not produce: another machine may be in the middle, so this machine will not ask to pair"
                );
            }
            Ok(Attempt::Pairing { code, new_host })
        }
        HostMessage::Welcome { .. } => {
            if !local {
                remember_host(known_hosts, address, &handshake.remote_key)?;
            }
            stream
                .set_read_timeout(None)
                .context("clearing the handshake timeout")?;
            Ok(Attempt::Welcomed(Box::new(Welcomed {
                stream,
                reader,
                writer,
                local,
                host_key: handshake.remote_key.clone(),
                new_host,
                welcome: first,
            })))
        }
        HostMessage::Refused { reason } => anyhow::bail!("{reason}"),
        HostMessage::Error { message } => anyhow::bail!("{message}"),
        _ => anyhow::bail!("the host answered hello with something other than a welcome"),
    }
}

fn known_hosts_path() -> anyhow::Result<PathBuf> {
    Ok(paths::client_dir()?.join("known_hosts.json"))
}

fn known_hosts(path: &Path) -> anyhow::Result<BTreeMap<String, String>> {
    match std::fs::read_to_string(path) {
        Ok(json) => {
            serde_json::from_str(&json).with_context(|| format!("parsing {}", path.display()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Refuses a host at a known address whose key changed: another machine
/// answering there, or one in the middle. The pin is in
/// `client/known_hosts.json`; deleting its line accepts the new key.
fn check_known_host(path: &Path, address: &str, key: &[u8]) -> anyhow::Result<()> {
    match known_hosts(path)?.get(address) {
        Some(known) if *known != key_to_hex(key) => anyhow::bail!(
            "the host at {address} has a different key than when this machine paired with it; if it was reinstalled, remove its line from {}",
            path.display()
        ),
        _ => Ok(()),
    }
}

/// Pins `address` to `key`. A host is one key wherever it answers, so any
/// other address pinned to the same key is dropped: a host whose address
/// changed is followed there, and its old address, which another machine
/// may be given, is not left pinned to it.
///
/// The trade-off, chosen on purpose: after host K moves from address A to
/// B, A is pinned to nothing, so whatever answers at A later is trusted on
/// first use by someone who types A. Keeping A's pin instead would refuse
/// every machine a DHCP server gives A afterwards. A known host is reached
/// by key from the host list, where its key is checked; a typed address
/// answering with a key never pinned is a new host either way, and its
/// window says so (`Connection::new_host`).
fn remember_host(path: &Path, address: &str, key: &[u8]) -> anyhow::Result<()> {
    let hosts = known_hosts(path)?;
    let key = key_to_hex(key);
    let mut updated: BTreeMap<String, String> = hosts
        .iter()
        .filter(|(known_address, known_key)| {
            known_address.as_str() == address || **known_key != key
        })
        .map(|(known_address, known_key)| (known_address.clone(), known_key.clone()))
        .collect();
    updated.insert(address.to_owned(), key);
    if updated != hosts {
        let json = serde_json::to_vec_pretty(&updated).context("encoding the known hosts")?;
        paths::write_atomically(path, &json)?;
    }
    Ok(())
}

/// The pinned hosts, as address and key.
pub(crate) fn pinned_hosts() -> anyhow::Result<BTreeMap<String, String>> {
    known_hosts(&known_hosts_path()?)
}

fn connect_within(address: &str, timeout: Duration) -> anyhow::Result<TcpStream> {
    let resolved: Vec<SocketAddr> = address
        .to_socket_addrs()
        .with_context(|| format!("looking up {address}"))?
        .collect();
    let mut last_error = None;
    for socket_address in resolved {
        match TcpStream::connect_timeout(&socket_address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    match last_error {
        Some(error) => Err(error).with_context(|| format!("connecting to {address}")),
        None => anyhow::bail!("{address} names no address"),
    }
}

/// Connects to the host, first starting it when it is this machine's and is
/// not running, so starting Deck is starting the client.
fn connect_or_start_host(address: &str) -> anyhow::Result<TcpStream> {
    match TcpStream::connect(address) {
        Ok(stream) => return Ok(stream),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused && is_loopback(address) => {}
        Err(error) => return Err(error).with_context(|| format!("connecting to {address}")),
    }
    let StartedHost {
        mut process,
        log,
        log_start,
    } = start_host(address)?;
    let deadline = Instant::now() + HOST_START_TIMEOUT;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let error = match TcpStream::connect(address) {
            Ok(stream) => {
                reap(process);
                return Ok(stream);
            }
            Err(error) => error,
        };
        // A host that exits at once (another host already runs on this
        // state folder, say) has said why in its log: that is the error,
        // rather than a wait until the deadline. Checked after the
        // connection attempt, so a client whose host lost the start to
        // another client's still connects to the winner once it listens.
        if let Ok(Some(status)) = process.try_wait() {
            anyhow::bail!(
                "the host this client started exited ({status}): {}",
                exit_reason(&log, log_start)
                    .unwrap_or_else(|| format!("see its log, {}", log.display()))
            );
        }
        if Instant::now() >= deadline {
            reap(process);
            return Err(error).with_context(|| {
                format!(
                    "started the host, but it did not accept a connection within {} s; its log is {}",
                    HOST_START_TIMEOUT.as_secs(),
                    log.display()
                )
            });
        }
    }
}

/// The error a host that failed to start printed, from what it wrote to
/// its log after `log_start`. Only this run's: the log keeps every run, and
/// an earlier run's error would be a wrong reason.
fn exit_reason(log: &Path, log_start: u64) -> Option<String> {
    let mut file = std::fs::File::open(log).ok()?;
    file.seek(SeekFrom::Start(log_start)).ok()?;
    let mut output = Vec::new();
    file.read_to_end(&mut output).ok()?;
    last_error(&String::from_utf8_lossy(&output))
}

/// Rust's `Error: ...` from `main` in a host's output, with anyhow's chain
/// after it joined into one line. `None` when it printed none (a panic, a
/// signal): the last line then is a timestamped, colored log line or a
/// panic's note, no reason to show.
fn last_error(output: &str) -> Option<String> {
    let lines: Vec<&str> = output.lines().collect();
    let start = lines.iter().rposition(|line| line.starts_with("Error: "))?;
    let mut rest = lines.iter().skip(start).map(|line| line.trim());
    let mut parts = vec![rest.next()?.strip_prefix("Error: ")?];
    let mut rest = rest.skip_while(|line| line.is_empty());
    if rest.next() == Some("Caused by:") {
        let causes: Vec<&str> = rest.take_while(|line| !line.is_empty()).collect();
        // anyhow numbers the causes ("0: ...") only when there are several.
        let numbered = causes.len() > 1;
        parts.extend(causes.into_iter().map(|cause| {
            cause
                .split_once(": ")
                .filter(|(number, _)| numbered && number.parse::<usize>().is_ok())
                .map_or(cause, |(_, text)| text)
        }));
    }
    Some(parts.join(": "))
}

/// Waits for a host this client started to exit, on a thread of its own,
/// so that an exited host does not stay a zombie under the client on Unix
/// for the client's whole life. It checks every few seconds rather than
/// blocking, which keeps every wait bounded.
fn reap(mut host: std::process::Child) {
    let spawned = std::thread::Builder::new()
        .name("host-reaper".to_owned())
        .spawn(move || {
            loop {
                match host.try_wait() {
                    Ok(None) => std::thread::sleep(REAP_INTERVAL),
                    Ok(Some(_)) | Err(_) => return,
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not watch the host this client started");
    }
}

fn is_loopback(address: &str) -> bool {
    address
        .parse::<SocketAddr>()
        .is_ok_and(|address| address.ip().is_loopback())
}

/// A host this client started.
struct StartedHost {
    process: std::process::Child,
    log: PathBuf,
    /// Where this run's output starts in the log, which keeps every run.
    log_start: u64,
}

/// Starts `deck-host` from beside this client, detached so that it outlives
/// the client, logging to the host's state folder.
fn start_host(address: &str) -> anyhow::Result<StartedHost> {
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
    let log_start = log
        .metadata()
        .with_context(|| format!("reading the length of {}", log_path.display()))?
        .len();
    let spawn = |detach_flags: u32| -> std::io::Result<std::process::Child> {
        let mut command = Command::new(&host);
        // The everyday host is started with no address, so it listens on
        // every interface and other machines can reach it; any other
        // address (a dev instance's) it listens on as given.
        if address != deck_protocol::DEFAULT_ADDRESS {
            command.arg(address);
        }
        command
            .current_dir(&folder)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?);
        detach(&mut command, detach_flags);
        command.spawn()
    };
    // Leaving the client's job object keeps the host alive when whatever
    // started the client ends its whole job; a job that forbids leaving
    // refuses the start, and the host then starts inside it.
    let process = spawn(DETACH_FLAGS | BREAKAWAY_FROM_JOB)
        .or_else(|_| spawn(DETACH_FLAGS))
        .with_context(|| format!("starting {}", host.display()))?;
    tracing::info!(host = %host.display(), "started the host");
    Ok(StartedHost {
        process,
        log: log_path,
        log_start,
    })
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

fn write_messages(
    mut writer: SecureWriter<BufWriter<TcpStream>>,
    outgoing: &Receiver<ClientMessage>,
) {
    loop {
        match outgoing.recv_timeout(WAIT) {
            Ok(message) => {
                if let Err(error) = writer.write_frame(&message) {
                    tracing::info!(error = format!("{error:#}"), "stopped writing to the host");
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // Notices a dead socket even when there is nothing to send.
                if writer.get_ref().get_ref().peer_addr().is_err() {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                // The window closed. The reader, on the connection thread,
                // waits for the host's next frame with no timeout, which an
                // idle host may never send. Shutting the socket down ends it
                // at once on Linux and macOS. On Windows it does not wake a
                // receive already blocked on the cloned socket in another
                // thread; it sends the FIN, the host reads the end and
                // closes its side, and that wakes the reader. A host that
                // hangs without reading could hold the reader there; a hung
                // host is not served anyway, and the thread ends with the
                // client.
                let _closed = writer
                    .get_ref()
                    .get_ref()
                    .shutdown(std::net::Shutdown::Both)
                    .is_err();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    use deck_protocol::secure::Handshake;

    use super::*;

    struct Machines {
        folder: tempfile::TempDir,
        client: Identity,
    }

    impl Machines {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let client = Identity::load_or_create_at(&folder.path().join("client.key")).unwrap();
            Self { folder, client }
        }

        fn known_hosts(&self) -> PathBuf {
            self.folder.path().join("known_hosts.json")
        }

        fn host_identity(&self) -> Identity {
            self.identity_of("host")
        }

        fn identity_of(&self, machine: &str) -> Identity {
            Identity::load_or_create_at(&self.folder.path().join(format!("{machine}.key"))).unwrap()
        }

        /// A host that answers the client's hello with `answer`, given the
        /// handshake and the hello. Returns its address and, once done, the
        /// hello it got.
        fn host(
            &self,
            answer: impl FnOnce(&Handshake, &ClientMessage) -> HostMessage + Send + 'static,
        ) -> (String, JoinHandle<Option<ClientMessage>>) {
            self.host_as("host", answer)
        }

        /// `host`, for the machine with this name's identity.
        fn host_as(
            &self,
            machine: &str,
            answer: impl FnOnce(&Handshake, &ClientMessage) -> HostMessage + Send + 'static,
        ) -> (String, JoinHandle<Option<ClientMessage>>) {
            let identity = self.identity_of(machine);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let host = std::thread::Builder::new()
                .name("test-host".to_owned())
                .spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let (session, handshake) = secure::respond(&mut stream, &identity).unwrap();
                    let (mut reader, mut writer) =
                        session.split(stream.try_clone().unwrap(), stream);
                    // A client that gives up after the handshake sends nothing.
                    let hello: ClientMessage = reader.read_frame().ok()??;
                    writer.write_frame(&answer(&handshake, &hello)).unwrap();
                    Some(hello)
                })
                .unwrap();
            (address, host)
        }

        fn attempt(&self, address: &str, shown_code: Option<&str>) -> anyhow::Result<Attempt> {
            let stream = TcpStream::connect(address).unwrap();
            attempt(
                stream,
                &self.client,
                &self.known_hosts(),
                address,
                None,
                shown_code,
            )
        }

        fn attempt_any(
            &self,
            addresses: &[String],
            expected_key: Option<&str>,
            start_host: bool,
        ) -> anyhow::Result<(Attempt, String)> {
            let destination = Destination {
                addresses,
                expected_key,
                start_host,
            };
            attempt_any(&destination, &self.client, &self.known_hosts(), None)
        }
    }

    fn welcome() -> HostMessage {
        HostMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
            surfaces: Vec::new(),
        }
    }

    #[test]
    fn a_pairing_code_this_connection_did_not_produce_is_refused() {
        let machines = Machines::new();
        // What a machine in the middle would do: pass on the code the real
        // host gave it for its own handshake.
        let (address, host) = machines.host(|handshake, _| {
            let own = secure::pairing_code(&handshake.hash);
            let relayed = if own == "000000" { "000001" } else { "000000" };
            HostMessage::PairingRequired {
                code: relayed.to_owned(),
            }
        });
        let error = machines.attempt(&address, None).err().unwrap();
        assert!(format!("{error:#}").contains("in the middle"), "{error:#}");
        host.join().unwrap();
    }

    #[test]
    fn the_host_s_code_for_this_handshake_or_the_one_shown_is_accepted() {
        let machines = Machines::new();
        let (address, host) = machines.host(|handshake, _| HostMessage::PairingRequired {
            code: secure::pairing_code(&handshake.hash),
        });
        let Attempt::Pairing { code, .. } = machines.attempt(&address, None).unwrap() else {
            panic!("expected a pairing code");
        };
        host.join().unwrap();

        let (address, host) = machines.host(|_, hello| {
            let ClientMessage::Hello {
                shown_code: Some(code),
                ..
            } = hello
            else {
                panic!("a retry sends the code it shows, got {hello:?}");
            };
            HostMessage::PairingRequired { code: code.clone() }
        });
        let Attempt::Pairing { code: again, .. } = machines.attempt(&address, Some(&code)).unwrap()
        else {
            panic!("expected a pairing code");
        };
        assert_eq!(again, code);
        host.join().unwrap();
    }

    #[test]
    fn a_refusal_s_reason_is_the_error_the_window_shows() {
        let machines = Machines::new();
        let (address, host) = machines.host(|_, _| HostMessage::Refused {
            reason: "this host speaks protocol 99".to_owned(),
        });
        let error = machines.attempt(&address, None).err().unwrap();
        assert_eq!(format!("{error:#}"), "this host speaks protocol 99");
        host.join().unwrap();
    }

    #[test]
    fn a_host_is_pinned_once_it_welcomes() {
        let machines = Machines::new();
        let (address, host) = machines.host(|handshake, _| HostMessage::PairingRequired {
            code: secure::pairing_code(&handshake.hash),
        });
        // Not pinned while only asking to pair.
        assert!(matches!(
            machines.attempt(&address, None).unwrap(),
            Attempt::Pairing { .. }
        ));
        host.join().unwrap();
        assert!(!machines.known_hosts().exists());

        let (address, host) = machines.host(|_, _| welcome());
        assert!(matches!(
            machines.attempt(&address, None).unwrap(),
            Attempt::Welcomed(_)
        ));
        host.join().unwrap();
        let pinned = known_hosts(&machines.known_hosts()).unwrap();
        assert_eq!(
            pinned.get(&address),
            Some(&key_to_hex(machines.host_identity().public_key()))
        );
    }

    #[test]
    fn a_host_never_connected_to_is_reported_new_until_pinned() {
        let machines = Machines::new();
        let fingerprint = secure::fingerprint(machines.host_identity().public_key());
        let (address, host) = machines.host(|_, _| welcome());
        let Attempt::Welcomed(first) = machines.attempt(&address, None).unwrap() else {
            panic!("expected a welcome");
        };
        assert_eq!(first.new_host, Some(fingerprint));
        host.join().unwrap();
        // Pinned now, so at another address too it is not new.
        let (address, host) = machines.host(|_, _| welcome());
        let Attempt::Welcomed(again) = machines.attempt(&address, None).unwrap() else {
            panic!("expected a welcome");
        };
        assert_eq!(again.new_host, None);
        host.join().unwrap();
    }

    #[test]
    fn a_host_whose_key_changed_is_refused_before_hello() {
        let machines = Machines::new();
        let (address, host) = machines.host(|_, _| welcome());
        let pins = BTreeMap::from([(address.clone(), "00".repeat(32))]);
        std::fs::write(machines.known_hosts(), serde_json::to_vec(&pins).unwrap()).unwrap();
        let error = machines.attempt(&address, None).err().unwrap();
        assert!(format!("{error:#}").contains("different key"), "{error:#}");
        // It told that machine nothing, not even its name.
        assert!(host.join().unwrap().is_none());
    }

    #[test]
    fn a_host_from_before_encryption_gets_a_message_saying_so() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        // What a protocol 5 host does with a handshake: reads a frame
        // length it cannot accept, and closes the connection.
        let host = std::thread::Builder::new()
            .name("test-old-host".to_owned())
            .spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut length = [0_u8; 4];
                stream.read_exact(&mut length).unwrap();
            })
            .unwrap();
        let machines = Machines::new();
        let error = machines.attempt(&address, None).err().unwrap();
        // Protocol 6 brought encryption, whatever the current version is.
        assert!(
            format!("{error:#}").contains("older than protocol 6,"),
            "{error:#}"
        );
        host.join().unwrap();
    }

    /// What Rust prints for an error returned from `main`.
    fn printed(error: &anyhow::Error) -> String {
        format!("\u{1b}[2m2026-12-16T01:31:44Z\u{1b}[0m  INFO starting\nError: {error:?}\n")
    }

    #[test]
    fn a_host_s_error_and_its_causes_are_its_exit_reason() {
        let single = anyhow::anyhow!("another deck-host is already running");
        assert_eq!(
            last_error(&printed(&single)).as_deref(),
            Some("another deck-host is already running")
        );
        let one_cause = Err::<(), _>(std::io::Error::other("Address already in use"))
            .context("listening on 0.0.0.0:7711")
            .err()
            .unwrap();
        assert_eq!(
            last_error(&printed(&one_cause)).as_deref(),
            Some("listening on 0.0.0.0:7711: Address already in use")
        );
        let two_causes = one_cause.context("starting");
        assert_eq!(
            last_error(&printed(&two_causes)).as_deref(),
            Some("starting: listening on 0.0.0.0:7711: Address already in use")
        );
        // A panic prints no `Error:`; its note or a log line is no reason.
        assert_eq!(
            last_error(
                "thread 'main' panicked at main.rs:1:1:\nboom\nnote: run with `RUST_BACKTRACE=1`\n"
            ),
            None
        );
    }

    #[test]
    fn a_host_with_another_key_than_the_window_s_is_passed_over_for_the_next_address() {
        let machines = Machines::new();
        // A machine that answered discovery with the host's name and key,
        // first: it cannot finish the handshake as that key.
        let (impostor_address, impostor) = machines.host_as("impostor", |_, _| welcome());
        let (address, host) = machines.host(|_, _| welcome());
        let expected = key_to_hex(machines.host_identity().public_key());
        let (attempt, answered) = machines
            .attempt_any(
                &[impostor_address.clone(), address.clone()],
                Some(&expected),
                false,
            )
            .unwrap();
        assert!(matches!(attempt, Attempt::Welcomed(_)));
        assert_eq!(answered, address);
        // The impostor was told nothing, and is pinned to nothing.
        assert!(impostor.join().unwrap().is_none());
        host.join().unwrap();
        let pinned = known_hosts(&machines.known_hosts()).unwrap();
        assert_eq!(pinned.get(&impostor_address), None);
        assert_eq!(pinned.get(&address), Some(&expected));
    }

    #[test]
    fn a_window_whose_host_answers_nowhere_with_its_key_fails() {
        let machines = Machines::new();
        let (address, impostor) = machines.host_as("impostor", |_, _| welcome());
        let expected = key_to_hex(machines.host_identity().public_key());
        let error = machines
            .attempt_any(&[address], Some(&expected), false)
            .err()
            .unwrap();
        assert!(
            format!("{error:#}").contains("not the one this window is for"),
            "{error:#}"
        );
        assert!(impostor.join().unwrap().is_none());
    }

    #[test]
    fn a_loopback_address_in_another_host_s_window_does_not_start_a_host() {
        // A port nothing listens on any more.
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        let machines = Machines::new();
        let error = machines
            .attempt_any(std::slice::from_ref(&address), None, false)
            .err()
            .unwrap();
        assert!(
            format!("{error:#}").starts_with(&format!("connecting to {address}")),
            "{error:#}"
        );
    }

    #[test]
    fn an_earlier_run_s_error_is_not_this_run_s_exit_reason() {
        let folder = tempfile::tempdir().unwrap();
        let log = folder.path().join("host.log");
        std::fs::write(&log, printed(&anyhow::anyhow!("an earlier run's error"))).unwrap();
        let log_start = std::fs::metadata(&log).unwrap().len();
        let mut file = std::fs::File::options().append(true).open(&log).unwrap();
        std::io::Write::write_all(&mut file, b"thread 'main' panicked\n").unwrap();
        assert_eq!(exit_reason(&log, log_start), None);
        std::io::Write::write_all(
            &mut file,
            printed(&anyhow::anyhow!("this run's")).as_bytes(),
        )
        .unwrap();
        assert_eq!(exit_reason(&log, log_start).as_deref(), Some("this run's"));
    }

    #[test]
    fn closing_the_window_ends_a_connection_the_host_is_quiet_on() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let host_identity = Machines::new().host_identity();
        // Says nothing, as an idle host does, and like a real host closes
        // its end once it reads the client's: on Windows that close is what
        // wakes a blocked reader (see `write_messages`).
        let host = std::thread::Builder::new()
            .name("test-quiet-host".to_owned())
            .spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let _session = secure::respond(&mut stream, &host_identity).unwrap();
                let mut rest = Vec::new();
                let _read = stream.read_to_end(&mut rest).is_ok();
            })
            .unwrap();
        let machines = Machines::new();
        let mut stream = TcpStream::connect(address).unwrap();
        let (session, _) = secure::initiate(&mut stream, &machines.client).unwrap();
        let (mut reader, writer) =
            session.split(stream.try_clone().unwrap(), BufWriter::new(stream));
        // Long enough that the reader, without the writer closing the
        // socket, is still waiting when the assertion below gives up.
        reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (sender, outgoing) = mpsc::channel::<ClientMessage>();
        let writer = std::thread::Builder::new()
            .name("test-writer".to_owned())
            .spawn(move || write_messages(writer, &outgoing))
            .unwrap();
        drop(sender);
        let started = Instant::now();
        let read = reader.read_frame::<HostMessage>();
        assert!(matches!(read, Ok(None)), "{:?}", read.err());
        assert!(started.elapsed() < Duration::from_secs(2));
        writer.join().unwrap();
        host.join().unwrap();
    }
}

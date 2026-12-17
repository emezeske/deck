//! The client's connection to one host: the surfaces the host has, their
//! latest grids, and a way to send it messages.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufReader, BufWriter, ErrorKind};
use std::net::{SocketAddr, TcpStream};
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
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global};

/// How long the writer waits for a message before checking whether to stop.
const WAIT: Duration = Duration::from_secs(1);

/// How long a host the client started may take to accept a connection. It
/// restores every saved surface before it accepts, so this is generous.
const HOST_START_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the host has to finish the handshake and answer.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a machine waiting to be paired asks again.
const PAIRING_RETRY: Duration = Duration::from_secs(3);

/// What the connection thread tells the window.
enum Incoming {
    /// The handshake finished; whether the host is on this machine.
    Connected {
        local: bool,
    },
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
    pub(crate) surfaces: BTreeMap<SurfaceId, SurfaceInfo>,
    /// Why the host could not open the last tab asked of it (its program
    /// would not start), shown until dismissed or replaced by the next.
    pub(crate) notice: Option<String>,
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
        let (incoming_sender, mut incoming) = unbounded::<Incoming>();
        let connection = cx.new(|_| Self {
            status: Status::Connecting,
            // Until the handshake says, a surface opened early goes by the
            // address: one on this machine is almost surely its own host.
            local: is_loopback(&address),
            surfaces: BTreeMap::new(),
            notice: None,
            grids: HashMap::new(),
            sender,
        });
        let spawned = std::thread::Builder::new()
            .name("connection".to_owned())
            .spawn(move || {
                if let Err(error) = run(&address, outgoing, &incoming_sender) {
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
                    Incoming::Connected { local } => connection.local = local,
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

/// Connects, says hello, then reads host messages until the connection ends,
/// while a second thread writes the queued client messages.
fn run(
    address: &str,
    outgoing: Receiver<ClientMessage>,
    incoming: &UnboundedSender<Incoming>,
) -> anyhow::Result<()> {
    let identity = Identity::load_or_create().context("loading this machine's identity")?;
    let known_hosts = known_hosts_path()?;
    let mut shown_code: Option<String> = None;
    let Welcomed {
        stream,
        mut reader,
        writer,
        local,
        welcome,
    } = loop {
        let stream = connect_or_start_host(address)?;
        match attempt(
            stream,
            &identity,
            &known_hosts,
            address,
            shown_code.as_deref(),
        )? {
            Attempt::Welcomed(welcomed) => break *welcomed,
            Attempt::Pairing { code } => {
                send(
                    incoming,
                    Incoming::Message(HostMessage::PairingRequired { code: code.clone() }),
                )?;
                shown_code = Some(code);
                std::thread::sleep(PAIRING_RETRY);
            }
        }
    };
    send(incoming, Incoming::Connected { local })?;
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
    welcome: HostMessage,
}

/// How one connection to the host ended up.
enum Attempt {
    Welcomed(Box<Welcomed>),
    /// The host does not know this machine; it closes the connection after
    /// telling it the code to approve.
    Pairing {
        code: String,
    },
}

/// Runs the handshake and says hello on a new connection. `shown_code` is
/// the pairing code the window already shows, if it is waiting to be
/// approved: the host keeps it while it is still waiting under it.
fn attempt(
    stream: TcpStream,
    identity: &Identity,
    known_hosts: &Path,
    address: &str,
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
    if !local {
        check_known_host(known_hosts, address, &handshake.remote_key)?;
    }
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
            Ok(Attempt::Pairing { code })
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

fn remember_host(path: &Path, address: &str, key: &[u8]) -> anyhow::Result<()> {
    let mut hosts = known_hosts(path)?;
    if hosts.insert(address.to_owned(), key_to_hex(key)).is_none() {
        let json = serde_json::to_vec_pretty(&hosts).context("encoding the known hosts")?;
        paths::write_atomically(path, &json)?;
    }
    Ok(())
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
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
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
            Identity::load_or_create_at(&self.folder.path().join("host.key")).unwrap()
        }

        /// A host that answers the client's hello with `answer`, given the
        /// handshake and the hello. Returns its address and, once done, the
        /// hello it got.
        fn host(
            &self,
            answer: impl FnOnce(&Handshake, &ClientMessage) -> HostMessage + Send + 'static,
        ) -> (String, JoinHandle<Option<ClientMessage>>) {
            let identity = self.host_identity();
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
                shown_code,
            )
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
        let Attempt::Pairing { code } = machines.attempt(&address, None).unwrap() else {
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
        let Attempt::Pairing { code: again } = machines.attempt(&address, Some(&code)).unwrap()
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
}

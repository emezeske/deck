//! The client's connection to one host: the surfaces the host has, their
//! latest grids, and a way to send it messages.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufReader, BufWriter, ErrorKind, Read as _, Seek as _, SeekFrom};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use deck_protocol::secure::{self, Identity, SecureReader, SecureWriter, key_to_hex};
use deck_protocol::{
    ClientMessage, Grid, HostMessage, PROTOCOL_VERSION, SurfaceId, SurfaceInfo, paths, unit,
};
use futures::StreamExt as _;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global, Task, WindowId};

use crate::hosts::{self, FoundHost};
use crate::screens::{Received, Screens};

#[cfg(feature = "test-support")]
pub(crate) mod test_ui;

/// How long the writer waits for a message before checking whether to stop.
const WAIT: Duration = Duration::from_secs(1);

/// How long a host the client started may take to accept a connection. It
/// restores every saved surface before it accepts, so this is generous.
const HOST_START_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the host has to finish the handshake and answer.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the client checks whether a host it started has exited.
const REAP_INTERVAL: Duration = Duration::from_secs(5);

/// How long a window whose addresses all failed listens for its host's
/// discovery answer.
const REDISCOVER_WAIT: Duration = Duration::from_millis(700);

/// The first pause before reconnecting, and the longest.
const FIRST_RECONNECT_WAIT: Duration = Duration::from_millis(500);
const MAX_RECONNECT_WAIT: Duration = Duration::from_secs(30);

/// How long a connection must stay up after its welcome for the next pause
/// to start over from `FIRST_RECONNECT_WAIT`.
const STABLE_CONNECTION: Duration = Duration::from_secs(10);

/// How often a machine waiting to be paired asks again.
const PAIRING_RETRY: Duration = Duration::from_secs(3);

/// How long one address may take to accept a connection, when a host has
/// several (one per network it answered discovery on).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// How long the window says a host is new, unless dismissed sooner: long
/// enough to compare the key, and it must not stay for good.
const NEW_HOST_NOTICE: Duration = Duration::from_secs(30);

/// The notice for a request made while the connection is lost.
const NOT_DELIVERED: &str = "Not connected to the host: that did not reach it";

/// Whether a request sent now reaches the host: not while the connection is
/// lost (the reconnect drops what was sent meanwhile) or failed for good.
fn reaches_host(status: &Status, message: &ClientMessage) -> bool {
    // Never queue terminal input for a later session, even while pairing.
    if matches!(
        message,
        ClientMessage::Key { .. } | ClientMessage::Paste { .. }
    ) {
        return matches!(status, Status::Connected);
    }
    !matches!(status, Status::Retrying { .. } | Status::Failed(_))
}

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
    /// The connection ended or could not be made; the next attempt is in
    /// `retry_in`.
    Lost {
        reason: String,
        retry_in: Duration,
    },
    /// The connection cannot be made at all (this machine's identity is
    /// unreadable); nothing is retried.
    Failed(String),
}

pub(crate) enum ConnectionEvent {
    /// The host answered; `surfaces` is complete from here on.
    Connected,
    Disconnected,
    SurfacesChanged,
    Select(SurfaceId, Option<crate::workspace::OpenTarget>),
    Split(
        gpui_kit::component::dock::PanelId,
        gpui_kit::component::Placement,
    ),
    DocumentChanged(SurfaceId),
    Grid(SurfaceId),
    Folder(SurfaceId, Box<deck_protocol::files::Listing>),
    Exited(SurfaceId),
    Restarted(SurfaceId),
}

pub(crate) enum Status {
    Connecting,
    /// The host does not know this machine yet; approving this code on the
    /// host's machine pairs it.
    Pairing(String),
    Connected,
    /// Not connected, for `reason`; trying again in `retry_in`. `was_connected`
    /// says the host had welcomed this window before.
    Retrying {
        reason: String,
        retry_in: Duration,
        was_connected: bool,
    },
    Failed(String),
}

struct PendingOpen {
    target: Option<crate::workspace::OpenTarget>,
    // An existing singleton (Git or Output) is selected where it lives.
    // A new tab is announced before its reply, possibly among peer opens.
    created: Vec<SurfaceId>,
}

pub(crate) struct Connection {
    pub(crate) machine: String,
    pub(crate) controls: Option<Entity<crate::controls::Controls>>,
    /// The window's tabs, for the ones that list their neighbors.
    pub(crate) dock: Option<gpui_kit::WeakEntity<gpui_kit::component::dock::DockArea>>,
    pub(crate) status: Status,
    /// Whether the host is on this machine, so new surfaces open in the
    /// client's own folder rather than the host's home.
    pub(crate) local: bool,
    /// The host's key and the address that answered, once connected.
    pub(crate) host: Option<(Vec<u8>, String)>,
    /// The host's fingerprint, when this machine had never connected to it
    /// before this connection: a typed address is trusted on first use, so
    /// the window says so, until dismissed or for `NEW_HOST_NOTICE`. Set
    /// whether or not the host asked to pair first: a host decides whether
    /// to welcome, so an impostor would simply welcome. Not set again on a
    /// reconnect, since the first welcome pinned the key.
    pub(crate) new_host: Option<String>,
    /// Clears `new_host` when it runs out; replacing or dropping it cancels
    /// that.
    new_host_expiry: Option<Task<()>>,
    pub(crate) surfaces: BTreeMap<SurfaceId, SurfaceInfo>,
    /// Why the host could not open the last tab asked of it (its program
    /// would not start), shown until dismissed or replaced by the next.
    pub(crate) notice: Option<String>,
    screens: Screens,
    // Only open commands use Reply on this connection. The host answers
    // in request order, even when other windows announce tabs in between.
    opens: VecDeque<PendingOpen>,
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
    /// host answers discovery from every network it is on), and again
    /// whenever the connection is lost, until the window closes. Messages
    /// sent before the first connection is up wait in the queue and go out
    /// after the handshake; those sent after one is lost and before the next
    /// welcome are dropped (`pause`).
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
            machine: String::new(),
            controls: None,
            dock: None,
            status: Status::Connecting,
            // Until the handshake says, a surface opened early goes by the
            // address: one on this machine is almost surely its own host.
            local: addresses
                .first()
                .is_some_and(|address| is_loopback(address)),
            host: None,
            new_host: None,
            new_host_expiry: None,
            surfaces: BTreeMap::new(),
            notice: None,
            screens: Screens::default(),
            opens: VecDeque::new(),
            sender,
        });
        let target = addresses.join(", ");
        let spawned = std::thread::Builder::new()
            .name("connection".to_owned())
            .spawn(move || {
                let destination = Destination {
                    addresses: &addresses,
                    expected_key: expected_key.as_deref(),
                    start_host,
                    discover: &hosts::discover,
                };
                let prepared = Identity::load_or_create()
                    .context("loading this machine's identity")
                    .and_then(|identity| Ok((identity, known_hosts_path()?)));
                match prepared {
                    Ok((identity, known_hosts)) => run(
                        &destination,
                        &identity,
                        &known_hosts,
                        &Mutex::new(outgoing),
                        &incoming_sender,
                    ),
                    Err(error) => {
                        let _unsent = incoming_sender
                            .unbounded_send(Incoming::Failed(format!("{error:#}")))
                            .is_err();
                    }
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
                        tracing::info!(%address, "connected to the host");
                        connection.local = local;
                        connection.host = Some((host_key, address));
                    }
                    Incoming::NewHost(fingerprint) => connection.show_new_host(fingerprint, cx),
                    Incoming::Message(message) => connection.receive(message, cx),
                    Incoming::Lost { reason, retry_in } => {
                        // Once per change of reason: a host away for hours
                        // fails the same way every 30 s.
                        let repeated = matches!(
                            &connection.status,
                            Status::Retrying { reason: shown, .. } if *shown == reason
                        );
                        let address = connection.host.as_ref().map_or(&target, |(_, address)| address);
                        if repeated {
                            tracing::debug!(%address, reason, ?retry_in, "still not connected to the host");
                        } else {
                            tracing::warn!(%address, reason, ?retry_in, "not connected to the host");
                        }
                        let was_connected = connection.host.is_some();
                        connection.opens.clear();
                        if matches!(connection.status, Status::Connected) {
                            cx.emit(ConnectionEvent::Disconnected);
                        }
                        connection.status = Status::Retrying {
                            reason,
                            retry_in,
                            was_connected,
                        };
                        cx.notify();
                    }
                    Incoming::Failed(error) => {
                        tracing::error!(%target, error, "connection to the host failed");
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
        // The queue's other end goes only with a connection that cannot be
        // made at all (`Status::Failed`), which the status already shows.
        if self.sender.send(message).is_err() {
            tracing::debug!("a message after the connection ended");
        }
    }

    pub(crate) fn open(
        &mut self,
        command: deck_protocol::control::Command,
        target: Option<crate::workspace::OpenTarget>,
        cx: &mut Context<'_, Self>,
    ) {
        let message = ClientMessage::Command(Box::new(command));
        if self.request(message, cx) {
            self.opens.push_back(PendingOpen {
                target,
                created: Vec::new(),
            });
        }
    }

    /// Sends a request the person made (input or a tab action) or, with
    /// the connection lost, tells them it did not reach the host: such a
    /// message would be dropped, and a tab closed meanwhile would come back
    /// on reconnect with no hint why. Before the first welcome only tab
    /// actions may wait in the queue.
    pub(crate) fn request(&mut self, message: ClientMessage, cx: &mut Context<'_, Self>) -> bool {
        if reaches_host(&self.status, &message) {
            self.send(message);
            return true;
        }
        self.notice = Some(NOT_DELIVERED.to_owned());
        cx.notify();
        false
    }

    /// Draws a surface's new screen, or asks for a whole frame of one whose
    /// frame could not apply.
    fn received_frame(
        &mut self,
        surface: SurfaceId,
        received: Received,
        cx: &mut Context<'_, Self>,
    ) {
        match received {
            Received::Changed => cx.emit(ConnectionEvent::Grid(surface)),
            Received::AskForWholeFrame => self.send(ClientMessage::Resync { surface }),
            Received::Waiting => {}
        }
    }

    pub(crate) fn grid(&self, surface: SurfaceId) -> Option<Arc<Grid>> {
        self.screens.grid(surface)
    }

    /// Says the host is new for `NEW_HOST_NOTICE`, from now: a pairing
    /// window hears it at each attempt and again at the welcome, so it lasts
    /// that long past the welcome.
    fn show_new_host(&mut self, fingerprint: String, cx: &mut Context<'_, Self>) {
        self.new_host = Some(fingerprint);
        self.new_host_expiry = Some(cx.spawn(async move |connection, cx| {
            cx.background_executor().timer(NEW_HOST_NOTICE).await;
            // The window may have closed meanwhile; then nothing is shown.
            let _closed = connection
                .update(cx, |connection, cx| {
                    connection.new_host = None;
                    cx.notify();
                })
                .is_err();
        }));
        cx.notify();
    }

    pub(crate) fn dismiss_new_host(&mut self, cx: &mut Context<'_, Self>) {
        self.new_host = None;
        self.new_host_expiry = None;
        cx.notify();
    }

    fn receive(&mut self, message: HostMessage, cx: &mut Context<'_, Self>) {
        match message {
            HostMessage::Welcome { surfaces, .. } => {
                self.status = Status::Connected;
                // A new connection numbers its frames from the start, each
                // surface's first a whole frame.
                self.surfaces = surfaces
                    .into_iter()
                    .map(|surface| (surface.id, surface))
                    .collect();
                self.screens.connected(|id| self.surfaces.contains_key(&id));
                cx.emit(ConnectionEvent::Connected);
            }
            HostMessage::Refused { reason } => {
                tracing::error!(reason, "the host refused this client");
                self.status = Status::Failed(reason);
            }
            HostMessage::Opened { surface } => {
                let id = surface.id;
                tracing::info!(surface = id.0, kind = ?surface.icon, "opened tab");
                if let Some(request) = self.opens.front_mut() {
                    request.created.push(id);
                }
                if self.surfaces.insert(id, surface).is_some() {
                    self.screens.remove(id);
                    cx.emit(ConnectionEvent::Restarted(id));
                }
                cx.emit(ConnectionEvent::SurfacesChanged);
            }
            HostMessage::Grid {
                surface,
                seq,
                frame,
                title,
            } => {
                let received = self.screens.whole(surface, seq, &frame);
                if received == Received::Changed
                    && let Some(info) = self.surfaces.get_mut(&surface)
                {
                    info.title = title;
                }
                self.received_frame(surface, received, cx);
            }
            HostMessage::GridUpdate {
                surface,
                seq,
                update,
                title,
            } => {
                let received = self.screens.update(surface, seq, &update);
                if received == Received::Changed
                    && let (Some(title), Some(info)) = (title, self.surfaces.get_mut(&surface))
                {
                    info.title = title;
                }
                self.received_frame(surface, received, cx);
            }
            HostMessage::ProjectRun(job) => {
                if let Some(controls) = &self.controls {
                    controls.update(cx, |controls, cx| controls.started(*job, cx));
                }
            }
            HostMessage::DocumentChanged { surface, title } => {
                if let Some(info) = self.surfaces.get_mut(&surface)
                    && info.title != title
                {
                    info.title = title;
                    cx.emit(ConnectionEvent::SurfacesChanged);
                }
                cx.emit(ConnectionEvent::DocumentChanged(surface));
            }
            HostMessage::Folder {
                surface,
                title,
                listing,
            } => {
                if let Some(info) = self.surfaces.get_mut(&surface) {
                    info.title = title;
                    info.directory.clone_from(&listing.path);
                    cx.emit(ConnectionEvent::Folder(surface, listing));
                }
            }
            HostMessage::Closed { surface } => {
                tracing::info!(surface = surface.0, "closed tab");
                // Forget the id before the dock reconciles its panels.
                self.surfaces.remove(&surface);
                self.screens.remove(surface);
                cx.emit(ConnectionEvent::SurfacesChanged);
            }
            HostMessage::Exited { surface } => {
                // The surface and its grid stay, so an ended surface's tab
                // keeps its icon and last screen.
                if let Some(info) = self.surfaces.get_mut(&surface) {
                    info.running = false;
                }
                cx.emit(ConnectionEvent::Exited(surface));
            }
            HostMessage::Error { message } => tracing::warn!(message, "the host reported an error"),
            HostMessage::OpenFailed { message } => {
                tracing::warn!(message, "the host could not open a surface");
                self.notice = Some(message);
            }
            HostMessage::PairingRequired { code } => self.status = Status::Pairing(code),
            HostMessage::Reply(result) => {
                let request = self.opens.pop_front();
                match *result {
                    Ok(deck_protocol::control::Reply::Opened(id)) => {
                        let target = request
                            .filter(|r| r.created.contains(&id))
                            .and_then(|r| r.target);
                        cx.emit(ConnectionEvent::Select(id, target));
                    }
                    Ok(_) => tracing::warn!("unexpected response to open"),
                    Err(error) => self.notice = Some(error),
                }
            }
            // Answers to the command-line tools' requests, which a client
            // never sends.
            HostMessage::PairingRequests { .. }
            | HostMessage::Pairings { .. }
            | HostMessage::Done { .. }
            | HostMessage::Surfaces { .. }
            | HostMessage::Screen { .. } => {}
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
    /// Looks hosts up on the network, for a window with `expected_key`
    /// whose addresses all fail: `hosts::discover`, which tests replace so
    /// they neither broadcast on the real network nor depend on it.
    discover: &'a dyn Fn(Duration) -> anyhow::Result<Vec<FoundHost>>,
}

/// Keeps a window connected to its host: connects, serves the connection
/// until it ends, and connects again after a pause that grows with each
/// failure (`Backoff`), until the window closes. A host that goes away (a
/// restart, a reboot, a network change) is picked up again when it is
/// back, and the window says meanwhile that it is reconnecting.
fn run(
    destination: &Destination<'_>,
    identity: &Identity,
    known_hosts: &Path,
    outgoing: &Mutex<Receiver<ClientMessage>>,
    incoming: &UnboundedSender<Incoming>,
) {
    let mut backoff = Backoff::default();
    let mut host = WindowHost::default();
    loop {
        let mut welcomed_at = None;
        let served = serve_once(
            destination,
            identity,
            known_hosts,
            outgoing,
            incoming,
            &mut host,
            &mut welcomed_at,
        );
        let reason = match served {
            Ok(()) => "the host closed the connection".to_owned(),
            Err(error) => format!("{error:#}"),
        };
        backoff.connection_lasted(welcomed_at.map(|at: Instant| at.elapsed()));
        let retry_in = backoff.next_wait();
        if send(incoming, Incoming::Lost { reason, retry_in }).is_err()
            || !pause(retry_in, Some(outgoing), incoming)
        {
            return;
        }
    }
}

/// Waits `wait` unless the window closes meanwhile (its ends of both
/// channels go). Drain stale input after a loss. The first pairing keeps
/// queued tab actions until Welcome, and cannot queue keys or pastes.
fn pause(
    wait: Duration,
    discard: Option<&Mutex<Receiver<ClientMessage>>>,
    incoming: &UnboundedSender<Incoming>,
) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        if incoming.is_closed() {
            return false;
        }
        if let Some(outgoing) = discard {
            let queue = outgoing.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                match queue.try_recv() {
                    Ok(_) => {}
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return false,
                }
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// The pause before each attempt to reconnect: short at first, so a host
/// restarting is back at once, doubling to `MAX_RECONNECT_WAIT` for one
/// that stays away, and short again after a connection that lasted
/// `STABLE_CONNECTION`.
struct Backoff {
    next: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            next: FIRST_RECONNECT_WAIT,
        }
    }
}

impl Backoff {
    fn next_wait(&mut self) -> Duration {
        let wait = self.next;
        self.next = (self.next * 2).min(MAX_RECONNECT_WAIT);
        wait
    }

    /// Starts over after a connection that stayed up, given how long it
    /// lasted after its welcome (`None`: never welcomed). Not after any
    /// welcome: a host that welcomes and then drops the window at once (one
    /// that crashes on its tabs' attach, which the first window would start
    /// again each time) would otherwise be reconnected to twice a second
    /// for good.
    fn connection_lasted(&mut self, lasted: Option<Duration>) {
        if lasted.is_some_and(|lasted| lasted >= STABLE_CONNECTION) {
            self.next = FIRST_RECONNECT_WAIT;
        }
    }
}

/// A typed address identifies a window only until its first pairing request
/// or welcome. Another window can move the address pin while this one stays
/// open, and a host that takes over the address must not get the code.
#[derive(Default)]
struct WindowHost {
    key: Option<String>,
    welcomed: bool,
}

/// Connects, says hello, then reads host messages until the connection ends,
/// while a second thread writes the queued client messages. Sets
/// `welcomed_at` when the host welcomes the window.
fn serve_once(
    destination: &Destination<'_>,
    identity: &Identity,
    known_hosts: &Path,
    outgoing: &Mutex<Receiver<ClientMessage>>,
    incoming: &UnboundedSender<Incoming>,
    host: &mut WindowHost,
    welcomed_at: &mut Option<Instant>,
) -> anyhow::Result<()> {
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
        let destination = Destination {
            expected_key: host.key.as_deref().or(destination.expected_key),
            ..*destination
        };
        match attempt_any(&destination, identity, known_hosts, shown_code.as_deref())? {
            (Attempt::Welcomed(welcomed), address) => {
                if let Some(fingerprint) = &welcomed.new_host {
                    send(incoming, Incoming::NewHost(fingerprint.clone()))?;
                }
                break (*welcomed, address);
            }
            (
                Attempt::Pairing {
                    code,
                    new_host,
                    key,
                },
                _,
            ) => {
                host.key = Some(key);
                if let Some(fingerprint) = new_host {
                    send(incoming, Incoming::NewHost(fingerprint))?;
                }
                send(
                    incoming,
                    Incoming::Message(HostMessage::PairingRequired { code: code.clone() }),
                )?;
                shown_code = Some(code);
                let discard = host.welcomed.then_some(outgoing);
                if !pause(PAIRING_RETRY, discard, incoming) {
                    anyhow::bail!("the window closed");
                }
            }
        }
    };
    *welcomed_at = Some(Instant::now());
    if host.welcomed {
        // What the window sent since the last connection ended was meant for
        // it. A reconnected window attaches its tabs again once welcomed.
        let queue = outgoing.lock().unwrap_or_else(PoisonError::into_inner);
        while queue.try_recv().is_ok() {}
    }
    host.key = Some(key_to_hex(&host_key));
    host.welcomed = true;
    send(
        incoming,
        Incoming::Connected {
            local,
            host_key,
            address,
        },
    )?;
    send(incoming, Incoming::Message(welcome))?;
    let reader_ended = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let reader_ended = &reader_ended;
        std::thread::Builder::new()
            .name("connection-writer".to_owned())
            // The writer holds the queue while the connection lives; the
            // pauses between connections take it back.
            .spawn_scoped(scope, move || {
                let queue = outgoing.lock().unwrap_or_else(PoisonError::into_inner);
                write_messages(writer, &queue, reader_ended);
            })
            .context("starting the writer thread")?;
        let read = loop {
            match reader.read_frame::<HostMessage>() {
                Ok(Some(message)) => {
                    if incoming.unbounded_send(Incoming::Message(message)).is_err() {
                        break Ok(());
                    }
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        // The scope joins the writer before the window can reconnect, so it
        // must stop whatever the host does: the flag stops it within `WAIT`
        // when idle, and closing the socket ends a write it is in. Neither
        // waits for the host to close its end, which a hung host never does.
        reader_ended.store(true, Ordering::Relaxed);
        let _closed = stream.shutdown(std::net::Shutdown::Both).is_err();
        read
    })
}

fn send(incoming: &UnboundedSender<Incoming>, message: Incoming) -> anyhow::Result<()> {
    incoming
        .unbounded_send(message)
        .map_err(|_| anyhow::anyhow!("the window closed"))
}

/// A connection the host accepted, with its first message.
struct Welcomed {
    stream: secure::SharedStream,
    reader: SecureReader<BufReader<secure::SharedStream>>,
    writer: SecureWriter<BufWriter<secure::SharedStream>>,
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
        key: String,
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
    let try_address = |address: &String, failures: &mut Vec<String>| {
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
            Ok(attempt) => Some((attempt, address.clone())),
            Err(error) => {
                failures.push(format!("{error:#}"));
                None
            }
        }
    };
    for address in destination.addresses {
        if let Some(answered) = try_address(address, &mut failures) {
            return Ok(answered);
        }
    }
    // None of the addresses the window knew worked; a host with a known key
    // may answer elsewhere now (a new DHCP lease, another network), so it is
    // looked for by its key, and its new addresses tried (still checked
    // against the key in the handshake).
    if let Some(key) = destination.expected_key
        && key != key_to_hex(identity.public_key())
    {
        match (destination.discover)(REDISCOVER_WAIT) {
            Ok(found) => {
                let moved = found
                    .into_iter()
                    .filter(|host| key_to_hex(&host.announcement.public_key) == key)
                    .flat_map(|host| host.addresses)
                    .filter(|address| !destination.addresses.contains(address));
                for address in moved {
                    if let Some(answered) = try_address(&address, &mut failures) {
                        return Ok(answered);
                    }
                }
            }
            Err(error) => failures.push(format!("looking for the host: {error:#}")),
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
    // So a peer that vanishes without closing is noticed in seconds, not
    // never (`deck_protocol::keepalive`). The connection works without it.
    if let Err(error) = deck_protocol::keepalive::enable(&stream) {
        tracing::warn!(%error, "could not turn on keepalive for the connection to the host");
    }
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .context("setting the handshake timeout")?;
    // A quiet peer is healthy. A peer that stops reading can otherwise
    // hold the writer and its outgoing queue forever.
    stream
        .set_write_timeout(Some(HANDSHAKE_TIMEOUT))
        .context("bounding writes to the host")?;
    let stream = secure::SharedStream::from(stream);
    let mut handshake_stream = stream.clone();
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
        BufReader::new(stream.clone()),
        BufWriter::new(stream.clone()),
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
            Ok(Attempt::Pairing {
                code,
                new_host,
                key: key_to_hex(&handshake.remote_key),
            })
        }
        HostMessage::Welcome {
            protocol_version, ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                anyhow::bail!(
                    "this host speaks protocol {protocol_version} and the client speaks {PROTOCOL_VERSION}; update the older one"
                );
            }
            if !local {
                remember_host(known_hosts, address, &handshake.remote_key)?;
            }
            // Only reads become unbounded after the handshake. The shared
            // socket keeps its independent timeout on writes.
            reader
                .get_ref()
                .get_ref()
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
    check_pin(&known_hosts(path)?, path, address, &key_to_hex(key))
}

fn check_pin(
    hosts: &BTreeMap<String, String>,
    path: &Path,
    address: &str,
    key: &str,
) -> anyhow::Result<()> {
    match hosts.get(address) {
        Some(known) if known != key => anyhow::bail!(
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
    // Each window connects on its own thread. Recheck inside the update:
    // another welcome may have pinned the address since our handshake.
    static UPDATING: Mutex<()> = Mutex::new(());
    let _guard = UPDATING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut hosts = known_hosts(path)?;
    let key = key_to_hex(key);
    check_pin(&hosts, path, address, &key)?;
    let before = hosts.len();
    hosts.retain(|known_address, known_key| known_address == address || *known_key != key);
    if hosts.len() == before && hosts.contains_key(address) {
        return Ok(());
    }
    hosts.insert(address.to_owned(), key);
    let json = serde_json::to_vec_pretty(&hosts).context("encoding the known hosts")?;
    paths::write_atomically(path, &json)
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
pub(crate) fn connect_or_start_host(address: &str) -> anyhow::Result<TcpStream> {
    match TcpStream::connect(address) {
        Ok(stream) => return Ok(stream),
        Err(error) if error.kind() == ErrorKind::ConnectionRefused && is_loopback(address) => {}
        Err(error) => return Err(error).with_context(|| format!("connecting to {address}")),
    }
    if crate::service::managed() {
        let deadline = Instant::now() + HOST_START_TIMEOUT;
        loop {
            std::thread::sleep(Duration::from_millis(100));
            match TcpStream::connect(address) {
                Ok(stream) => return Ok(stream),
                Err(error) if Instant::now() >= deadline => return Err(error.into()),
                Err(_) => {}
            }
        }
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
/// its startup log after `log_start`. Only this run's:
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
pub(super) struct StartedHost {
    pub(super) process: std::process::Child,
    log: PathBuf,
    /// Where this run's output starts in the startup log.
    log_start: u64,
}

/// Starts `deck-host` from beside this client, detached so that it outlives
/// the client, logging to the host's state folder.
fn start_host(address: &str) -> anyhow::Result<StartedHost> {
    start_beside(address, &crate::service::executable()?)
}

pub(super) fn start_beside(address: &str, client: &std::path::Path) -> anyhow::Result<StartedHost> {
    let host = client.with_file_name(format!("deck-host{}", std::env::consts::EXE_SUFFIX));
    let folder = paths::host_dir()?;
    std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
    // Startup errors can precede the host lock and its rotating log.
    let log_path = folder.join("host-start.log");
    if log_path
        .metadata()
        .is_ok_and(|file| file.len() > 1024 * 1024)
    {
        std::fs::rename(&log_path, folder.join("host-start.previous.log"))?;
    }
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
        let mut command = unit::command(
            &host,
            None,
            None,
            &format!("deck-host-{}", uuid::Uuid::new_v4()),
            unit::Kind::Deck,
        );
        // The everyday host is started with no address, so it listens on
        // every interface and other machines can reach it; any other
        // address (a dev instance's) it listens on as given.
        if address == "127.0.0.1:7712" && std::env::var_os("DECK_NETWORK_DEV").is_some() {
            command.arg("0.0.0.0:7712");
        } else if address != deck_protocol::DEFAULT_ADDRESS {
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

/// Sends the window's messages until the window closes, a write fails, or
/// `reader_ended` is set.
fn write_messages(
    mut writer: SecureWriter<BufWriter<secure::SharedStream>>,
    outgoing: &Receiver<ClientMessage>,
    reader_ended: &AtomicBool,
) {
    loop {
        match outgoing.recv_timeout(WAIT) {
            Ok(message) => {
                if let Err(error) = writer.write_frame(&message) {
                    tracing::info!(error = format!("{error:#}"), "stopped writing to the host");
                    // The reader owns reconnect. A failed writer must end
                    // both halves even if the peer is still sending frames.
                    let _closed = writer
                        .get_ref()
                        .get_ref()
                        .shutdown(std::net::Shutdown::Both)
                        .is_err();
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                // Notices a dead connection even when there is nothing to
                // send: the reader sees it end. Not the socket's state: after
                // the reader's shutdown a socket whose host has not closed its
                // end still has a peer address (FIN_WAIT2 on Linux), and no
                // platform's rules for when it loses it are relied on.
                if reader_ended.load(Ordering::Relaxed) {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                // The window closed. The reader, on the connection thread,
                // waits for the host's next frame with no timeout, which an
                // idle host may never send. Shutting the socket down ends it
                // at once on Linux and macOS. On Windows it does not wake a
                // receive already blocked on the socket in another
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
pub(crate) mod tests {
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
            self.attempt_any_finding(addresses, expected_key, start_host, &|_| Ok(Vec::new()))
        }

        /// `attempt_any`, where discovery finds what `discover` returns.
        fn attempt_any_finding(
            &self,
            addresses: &[String],
            expected_key: Option<&str>,
            start_host: bool,
            discover: &dyn Fn(Duration) -> anyhow::Result<Vec<FoundHost>>,
        ) -> anyhow::Result<(Attempt, String)> {
            let destination = Destination {
                addresses,
                expected_key,
                start_host,
                discover,
            };
            attempt_any(&destination, &self.client, &self.known_hosts(), None)
        }
    }

    /// Binding port zero always assigns a real port. Dropping a listener
    /// and using its old port lets another parallel test claim it.
    fn dead_address() -> String {
        "127.0.0.1:0".to_owned()
    }

    /// A discovery answer from the host with `key`, at `addresses`.
    fn found(key: &[u8], addresses: &[&String]) -> FoundHost {
        FoundHost {
            announcement: deck_protocol::discovery::Announcement {
                machine: "host".to_owned(),
                public_key: key.to_vec(),
                port: 0,
                protocol_version: PROTOCOL_VERSION,
            },
            addresses: addresses.iter().map(|address| (*address).clone()).collect(),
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
    fn the_reader_can_stay_idle_after_welcome() {
        let machines = Machines::new();
        let (address, host) = machines.host(|_, _| welcome());
        let Attempt::Welcomed(connection) = machines.attempt(&address, None).unwrap() else {
            panic!("expected a welcome");
        };
        host.join().unwrap();
        let socket = connection.reader.get_ref().get_ref();
        assert_eq!(socket.read_timeout().unwrap(), None);
        let writer = connection.writer.get_ref().get_ref();
        assert_eq!(writer.write_timeout().unwrap(), Some(HANDSHAKE_TIMEOUT));
    }

    #[test]
    fn a_mismatched_welcome_is_refused_before_pinning() {
        let machines = Machines::new();
        let (address, host) = machines.host(|_, _| HostMessage::Welcome {
            protocol_version: PROTOCOL_VERSION - 1,
            surfaces: Vec::new(),
        });
        let reason = machines.attempt(&address, None).err().unwrap().to_string();
        assert!(reason.contains(&format!("protocol {}", PROTOCOL_VERSION - 1)));
        assert!(reason.contains(&format!("client speaks {PROTOCOL_VERSION}")));
        assert!(!machines.known_hosts().exists());
        host.join().unwrap();
    }

    #[test]
    fn simultaneous_welcomes_preserve_all_pins() {
        let machines = Machines::new();
        let path = machines.known_hosts();
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for index in 0..8 {
                let (barrier, path) = (&barrier, &path);
                std::thread::Builder::new()
                    .name(format!("test-pin-{index}"))
                    .spawn_scoped(scope, move || {
                        barrier.wait();
                        remember_host(path, &format!("host-{index}"), &[index; 32]).unwrap();
                    })
                    .unwrap();
            }
        });
        assert_eq!(known_hosts(&path).unwrap().len(), 8);
        assert!(remember_host(&path, "host-0", &[1; 32]).is_err());
        assert_eq!(known_hosts(&path).unwrap()["host-0"], "00".repeat(32));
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
    fn a_known_host_whose_addresses_all_fail_is_looked_up_by_its_key() {
        let machines = Machines::new();
        let saved = dead_address();
        let (moved, host) = machines.host(|_, _| welcome());
        let key = machines.host_identity().public_key().to_vec();
        let other_key = machines.identity_of("other").public_key().to_vec();
        let other_address = dead_address();
        let (attempt, answered) = machines
            .attempt_any_finding(
                std::slice::from_ref(&saved),
                Some(&key_to_hex(&key)),
                false,
                // Another host first, which is not tried, then this one at
                // its saved address, which is not tried again, and its new.
                &|_| {
                    Ok(vec![
                        found(&other_key, &[&other_address]),
                        found(&key, &[&saved, &moved]),
                    ])
                },
            )
            .unwrap();
        assert!(matches!(attempt, Attempt::Welcomed(_)));
        assert_eq!(answered, moved);
        host.join().unwrap();
    }

    #[test]
    fn a_window_whose_host_is_not_found_either_says_why_each_address_failed() {
        let machines = Machines::new();
        let saved = dead_address();
        let key = key_to_hex(machines.host_identity().public_key());
        let error = machines
            .attempt_any_finding(std::slice::from_ref(&saved), Some(&key), false, &|_| {
                anyhow::bail!("no network")
            })
            .err()
            .unwrap();
        let error = format!("{error:#}");
        assert!(
            error.starts_with(&format!("connecting to {saved}")),
            "{error}"
        );
        assert!(
            error.ends_with("looking for the host: no network"),
            "{error}"
        );
    }

    #[test]
    fn a_loopback_address_in_another_host_s_window_does_not_start_a_host() {
        let address = dead_address();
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
    fn a_paste_cannot_wait_for_a_connection() {
        let paste = ClientMessage::Paste {
            surface: SurfaceId(1),
            text: "run this now".to_owned(),
        };
        assert!(!reaches_host(&Status::Connecting, &paste));
        assert!(!reaches_host(&Status::Pairing("123456".to_owned()), &paste));
        assert!(reaches_host(&Status::Connected, &paste));
        assert!(!reaches_host(
            &Status::Retrying {
                reason: "lost".to_owned(),
                retry_in: FIRST_RECONNECT_WAIT,
                was_connected: true,
            },
            &paste
        ));
    }

    #[test]
    fn a_request_reaches_the_host_unless_the_connection_is_lost() {
        let close = ClientMessage::Close {
            surface: SurfaceId(1),
        };
        assert!(reaches_host(&Status::Connecting, &close));
        assert!(reaches_host(&Status::Pairing("123456".to_owned()), &close));
        assert!(reaches_host(&Status::Connected, &close));
        assert!(!reaches_host(
            &Status::Retrying {
                reason: "the host closed the connection".to_owned(),
                retry_in: Duration::from_secs(1),
                was_connected: true,
            },
            &close
        ));
        assert!(!reaches_host(
            &Status::Failed("no identity".to_owned()),
            &close
        ));
    }

    #[test]
    fn reconnect_waits_grow_to_their_cap_and_start_over_after_a_lasting_connection() {
        let mut backoff = Backoff::default();
        let waits: Vec<Duration> = (0..8).map(|_| backoff.next_wait()).collect();
        assert_eq!(waits[0], FIRST_RECONNECT_WAIT);
        assert_eq!(waits[1], FIRST_RECONNECT_WAIT * 2);
        assert!(waits.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(*waits.last().unwrap(), MAX_RECONNECT_WAIT);
        backoff.connection_lasted(None);
        backoff.connection_lasted(STABLE_CONNECTION.checked_sub(Duration::from_millis(1)));
        assert_eq!(backoff.next_wait(), MAX_RECONNECT_WAIT);
        backoff.connection_lasted(Some(STABLE_CONNECTION));
        assert_eq!(backoff.next_wait(), FIRST_RECONNECT_WAIT);
    }

    /// A window's connection, run on a thread, with the window's ends of its
    /// channels.
    struct Window {
        sender: Sender<ClientMessage>,
        incoming: futures::channel::mpsc::UnboundedReceiver<Incoming>,
        thread: JoinHandle<()>,
    }

    impl Window {
        fn open(machines: Machines, address: String) -> Self {
            let (sender, outgoing) = mpsc::channel::<ClientMessage>();
            let (incoming_sender, incoming) = unbounded::<Incoming>();
            let thread = std::thread::Builder::new()
                .name("test-window-connection".to_owned())
                .spawn(move || {
                    let destination = Destination {
                        addresses: &[address],
                        expected_key: None,
                        start_host: false,
                        discover: &|_| Ok(Vec::new()),
                    };
                    run(
                        &destination,
                        &machines.client,
                        &machines.known_hosts(),
                        &Mutex::new(outgoing),
                        &incoming_sender,
                    );
                })
                .unwrap();
            Self {
                sender,
                incoming,
                thread,
            }
        }

        /// The next message from the window's connection, within a few
        /// seconds.
        fn next(&mut self) -> Incoming {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(message) = self.incoming.try_recv() {
                    return message;
                }
                assert!(Instant::now() < deadline, "no message from the connection");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// Asserts what the connection says next on welcome: whether the
        /// host is new, then connected, then the welcome.
        fn expect_welcome(&mut self, new_host: bool) {
            if new_host {
                assert!(matches!(self.next(), Incoming::NewHost(_)));
            }
            assert!(matches!(self.next(), Incoming::Connected { .. }));
            assert!(matches!(
                self.next(),
                Incoming::Message(HostMessage::Welcome { .. })
            ));
        }

        /// The pause before the next attempt, from the `Lost` that must come
        /// next.
        fn expect_lost(&mut self) -> Duration {
            match self.next() {
                Incoming::Lost { retry_in, .. } => retry_in,
                _ => panic!("expected the connection to be lost"),
            }
        }

        /// Closes the window, asserting that its connection's thread ends
        /// promptly.
        fn close(self) {
            drop(self.sender);
            drop(self.incoming);
            let closed = Instant::now();
            while !self.thread.is_finished() {
                assert!(
                    closed.elapsed() < Duration::from_secs(5),
                    "the connection kept running"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            self.thread.join().unwrap();
        }
    }

    fn accept_next(listener: &TcpListener) -> TcpStream {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    return stream;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "no connection from the window");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("could not accept a connection: {error}"),
            }
        }
    }

    /// Accepts the next connection on `listener` as `identity`'s host and
    /// welcomes it, after `before_handshake`.
    pub(crate) fn welcome_next(
        listener: &TcpListener,
        identity: &Identity,
        before_handshake: impl FnOnce(),
    ) -> (SecureReader<TcpStream>, SecureWriter<TcpStream>, TcpStream) {
        let mut stream = accept_next(listener);
        before_handshake();
        let (session, _) = secure::respond(&mut stream, identity).unwrap();
        let (mut reader, mut writer) =
            session.split(stream.try_clone().unwrap(), stream.try_clone().unwrap());
        let _hello: ClientMessage = reader.read_frame().unwrap().unwrap();
        writer.write_frame(&welcome()).unwrap();
        (reader, writer, stream)
    }

    fn pairing_window() -> (Window, TcpListener, Identity, ClientMessage) {
        let machines = Machines::new();
        let identity = machines.host_identity();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut window = Window::open(machines, listener.local_addr().unwrap().to_string());
        let mut stream = accept_next(&listener);
        let (session, handshake) = secure::respond(&mut stream, &identity).unwrap();
        let (mut reader, mut writer) = session.split(stream.try_clone().unwrap(), stream);
        let _hello: ClientMessage = reader.read_frame().unwrap().unwrap();
        let open = ClientMessage::Open {
            kind: deck_protocol::SurfaceKind::Neovim,
            directory: None,
        };
        window.sender.send(open.clone()).unwrap();
        writer
            .write_frame(&HostMessage::PairingRequired {
                code: secure::pairing_code(&handshake.hash),
            })
            .unwrap();
        drop((reader, writer));
        assert!(matches!(window.next(), Incoming::NewHost(_)));
        assert!(matches!(
            window.next(),
            Incoming::Message(HostMessage::PairingRequired { .. })
        ));
        (window, listener, identity, open)
    }

    #[test]
    fn another_host_cannot_receive_the_pending_pairing_code_or_tab_request() {
        let (window, listener, _, _) = pairing_window();
        let mut stream = accept_next(&listener);
        let replacement = Machines::new().host_identity();
        let (session, _) = secure::respond(&mut stream, &replacement).unwrap();
        let (mut reader, _) = session.split(stream, std::io::sink());
        assert!(reader.read_frame::<ClientMessage>().unwrap().is_none());
        window.close();
    }

    #[test]
    fn a_tab_requested_before_the_first_welcome_survives_pairing() {
        let (mut window, listener, identity, open) = pairing_window();
        let (mut reader, writer, stream) = welcome_next(&listener, &identity, || {});
        window.expect_welcome(true);
        let surface = SurfaceId(1);
        window
            .sender
            .send(ClientMessage::Attach { surface })
            .unwrap();
        assert_eq!(reader.read_frame::<ClientMessage>().unwrap(), Some(open));
        drop((reader, writer, stream));
        window.close();
    }

    #[test]
    fn a_typed_window_keeps_its_host_even_when_another_window_moves_the_pin() {
        let machines = Machines::new();
        let host_identity = machines.host_identity();
        let replacement = machines.identity_of("replacement");
        let path = machines.known_hosts();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let mut window = Window::open(machines, address);
        let first = welcome_next(&listener, &host_identity, || {});
        window.expect_welcome(true);
        remember_host(&path, "new-address", host_identity.public_key()).unwrap();
        drop(first);
        window.expect_lost();
        let mut stream = accept_next(&listener);
        let (session, _) = secure::respond(&mut stream, &replacement).unwrap();
        let (mut reader, _) = session.split(stream, std::io::sink());
        assert!(reader.read_frame::<ClientMessage>().unwrap().is_none());
        window.close();
    }

    #[test]
    fn a_window_reconnects_when_its_host_comes_back_and_drops_what_was_typed_meanwhile() {
        let machines = Machines::new();
        let host_identity = machines.host_identity();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (accepted, accepted_by_host) = mpsc::channel::<()>();
        let (proceed_with_host, proceed) = mpsc::channel::<()>();
        // Welcomes the window, goes away, then accepts it again, waits for
        // the test before the handshake, welcomes it and reports the first
        // message it gets on the new connection.
        let host = std::thread::Builder::new()
            .name("test-returning-host".to_owned())
            .spawn(move || {
                drop(welcome_next(&listener, &host_identity, || {}));
                let (mut reader, _writer, _stream) =
                    welcome_next(&listener, &host_identity, || {
                        accepted.send(()).unwrap();
                        proceed.recv_timeout(Duration::from_secs(10)).unwrap();
                    });
                reader.read_frame::<ClientMessage>().unwrap()
            })
            .unwrap();
        let mut window = Window::open(machines, address);
        let surface = SurfaceId(1);
        let stale = |text: &str| ClientMessage::Paste {
            surface,
            text: text.to_owned(),
        };
        window.expect_welcome(true);
        window.expect_lost();
        // Typed while the host was away, in the pause and then while
        // connecting again: never sent.
        window.sender.send(stale("in the pause")).unwrap();
        accepted_by_host
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        window.sender.send(stale("while connecting")).unwrap();
        proceed_with_host.send(()).unwrap();
        window.expect_welcome(false);
        window
            .sender
            .send(ClientMessage::Attach { surface })
            .unwrap();
        assert_eq!(
            host.join().unwrap(),
            Some(ClientMessage::Attach { surface })
        );
        window.close();
    }

    #[test]
    fn a_host_that_drops_the_window_right_after_its_welcome_is_retried_ever_more_slowly() {
        let machines = Machines::new();
        let host_identity = machines.host_identity();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let host = std::thread::Builder::new()
            .name("test-dropping-host".to_owned())
            .spawn(move || {
                for _ in 0..2 {
                    drop(welcome_next(&listener, &host_identity, || {}));
                }
            })
            .unwrap();
        let mut window = Window::open(machines, address);
        window.expect_welcome(true);
        assert_eq!(window.expect_lost(), FIRST_RECONNECT_WAIT);
        window.expect_welcome(false);
        assert_eq!(window.expect_lost(), FIRST_RECONNECT_WAIT * 2);
        host.join().unwrap();
        window.close();
    }

    #[test]
    fn a_connection_whose_host_keeps_it_open_after_an_unreadable_message_still_ends() {
        let machines = Machines::new();
        let host_identity = machines.host_identity();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (release_host, released) = mpsc::channel::<()>();
        // Sends a message that does not verify, then holds the connection
        // open without reading, as a hung host would.
        let host = std::thread::Builder::new()
            .name("test-hung-host".to_owned())
            .spawn(move || {
                let (_reader, _writer, mut stream) = welcome_next(&listener, &host_identity, || {});
                let mut garbage = 32_u16.to_be_bytes().to_vec();
                garbage.extend([0_u8; 32]);
                std::io::Write::write_all(&mut stream, &garbage).unwrap();
                let _released = released.recv_timeout(Duration::from_secs(10)).is_ok();
            })
            .unwrap();
        let mut window = Window::open(machines, address);
        window.expect_welcome(true);
        let welcomed = Instant::now();
        window.expect_lost();
        // The writer stops within `WAIT` of the reader, not when the host
        // lets go.
        assert!(
            welcomed.elapsed() < WAIT * 3,
            "lost only after {:?}",
            welcomed.elapsed()
        );
        release_host.send(()).unwrap();
        host.join().unwrap();
        window.close();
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
        let stream = secure::SharedStream::from(stream);
        let (mut reader, writer) = session.split(stream.clone(), BufWriter::new(stream));
        // Long enough that the reader, without the writer closing the
        // socket, is still waiting when the assertion below gives up.
        reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (sender, outgoing) = mpsc::channel::<ClientMessage>();
        let writer = std::thread::Builder::new()
            .name("test-writer".to_owned())
            .spawn(move || write_messages(writer, &outgoing, &AtomicBool::new(false)))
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

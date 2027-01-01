//! A PTY lives in a separate invocation of deck-host. Only its owning
//! machine can attach. The kernel lock, never a stale PID or port file,
//! decides whether starting another program is safe.
use std::ffi::OsStr;
use std::fs::File;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use crate::surface::{Notifier, ScrollPlace, Surface, SurfaceEvent};
use crate::terminal::TerminalSurface;
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    Grid, Key, SurfaceId, SurfaceInfo,
    control::Project,
    frames::Frame,
    paths,
    secure::{self, Identity, SecureReader, SecureWriter},
    unit,
};
use serde::{Deserialize, Serialize};

pub(crate) mod live;

// Version 2 appends the live command. Keep the terminal subset usable
// across updates in both directions, including a supervised rollback.
const TERMINAL_VERSION: u32 = 1;
const VERSION: u32 = 2;
// Only an inbox wake with a saved preference requires the newer control
// contract. Its digest has the same encoding, so a surviving owner can
// decline it without losing its connection or blocking ordinary controls.
const SELECTED_INBOX_VERSION: u16 = 6;
const TIMEOUT: Duration = Duration::from_secs(5);
type Reader = SecureReader<secure::SharedStream>;
type Writer = SecureWriter<secure::SharedStream>;

#[derive(Serialize, Deserialize)]
struct Launch {
    info: SurfaceInfo,
    program: Option<String>,
    arguments: Vec<String>,
    restored: Option<String>,
    project: Option<Project>,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Key(Key),
    Paste(String),
    Wheel(i32, u16, u16),
    Resize(u16, u16),
    Grid(ScrollPlace),
    Output,
    Stop,
    Live(String, Box<deck_protocol::live::Request>),
}

#[derive(Serialize, Deserialize)]
enum Answer {
    Done,
    Scrolled(bool),
    Grid(Frame, ScrollPlace),
    Output(Option<String>),
    Live(Box<deck_protocol::live::Page>),
}

#[derive(Serialize, Deserialize)]
enum Packet {
    Answer(Result<Answer, String>),
    Changed(String),
    Codex(String),
    // Conversation UUID and activity. A startup failure can lack a UUID.
    Native(String, String),
}

/// What a running owner was started with, so the host can tell when an
/// agent session predates the installed CLI or Deck.
#[derive(Serialize, Deserialize)]
pub(crate) struct Running {
    pub(crate) generation: String,
    /// [`SOURCE`] of the Deck that started it.
    pub(crate) source: Option<String>,
    /// The agent CLI's version, once its handshake reported one.
    pub(crate) version: Option<String>,
}

/// Identifies the code a session process runs. Unlike the Deck revision, it
/// changes only when that code does, so most updates leave sessions current.
pub(crate) const SOURCE: Option<&str> = option_env!("DECK_SESSION_SOURCE");

impl Running {
    fn save(&self, id: SurfaceId) -> anyhow::Result<()> {
        paths::write_atomically(&base(id)?.join("running.json"), &serde_json::to_vec(self)?)
    }

    /// The live owner's record. `None` for an owner from before the record
    /// existed, whose generation cannot match one left by a later launch.
    pub(crate) fn load(host: &Path, id: SurfaceId) -> anyhow::Result<Option<Self>> {
        let folder = host.join("sessions").join(id.0.to_string());
        let bytes = match std::fs::read(folder.join("running.json")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("reading session launch record"),
        };
        let running: Self =
            serde_json::from_slice(&bytes).context("invalid session launch record")?;
        let generation = std::fs::read_to_string(folder.join("generation"))?;
        Ok((running.generation == generation).then_some(running))
    }
}

/// Records the CLI version from an agent's handshake. Losing it only means
/// the session is never offered an update, so it can't fail the launch.
fn record_version(id: SurfaceId, generation: &str, version: Option<&str>) {
    let Some(version) = version.filter(|version| version.len() <= 128) else {
        tracing::warn!(session = id.0, "agent did not report its version");
        return;
    };
    let running = Running {
        generation: generation.into(),
        source: SOURCE.map(str::to_owned),
        version: Some(version.into()),
    };
    if let Err(error) = running.save(id) {
        tracing::warn!(%error, session = id.0, "recording agent version");
    }
}

fn base(id: SurfaceId) -> anyhow::Result<PathBuf> {
    Ok(paths::host_dir()?.join("sessions").join(id.0.to_string()))
}

pub(crate) fn pristine(host: &Path, id: SurfaceId) -> PathBuf {
    host.join("sessions")
        .join(id.0.to_string())
        .join("unsubmitted")
}

/// Only a positively identified, never-submitted tab may start again
/// without a transcript. Missing or damaged metadata cannot prove this.
pub(super) fn unsubmitted(host: &Path, record: &crate::state::SavedSurface) -> bool {
    (record.kind == deck_protocol::SurfaceKind::Claude
        || (record.kind == deck_protocol::SurfaceKind::Codex && record.forked_from.is_none()))
        && !record.resumed
        && record.agent_session.as_ref().is_some_and(|thread| {
            std::fs::read_to_string(pristine(host, record.id)).is_ok_and(|id| id == *thread)
        })
}

fn acquire(folder: &Path) -> anyhow::Result<Option<File>> {
    try_acquire(&folder.join("lock"))
}

pub(crate) fn try_acquire(path: &Path) -> anyhow::Result<Option<File>> {
    std::fs::create_dir_all(path.parent().context("missing lock directory")?)?;
    let file = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn live(host: &Path, id: SurfaceId) -> anyhow::Result<bool> {
    let folder = host.join("sessions").join(id.0.to_string());
    Ok(folder.try_exists()? && acquire(&folder)?.is_none())
}

pub(super) fn wait_for_stop(host: &Path, id: SurfaceId) -> anyhow::Result<()> {
    let deadline = Instant::now() + TIMEOUT;
    while live(host, id)? {
        ensure!(
            Instant::now() < deadline,
            "Session owner {} is still running",
            id.0
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn channel(
    mut socket: TcpStream,
    identity: &Identity,
    server: bool,
) -> anyhow::Result<(Reader, Writer)> {
    socket.set_nodelay(true)?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    let (session, handshake) = if server {
        secure::respond(&mut socket, identity)?
    } else {
        secure::initiate(&mut socket, identity)?
    };
    ensure!(
        handshake.remote_key == identity.public_key(),
        "session belongs to a different user"
    );
    let socket = secure::SharedStream::from(socket);
    Ok(session.split(socket.clone(), socket))
}

pub(crate) fn detach(command: &mut Command) {
    // Detached owners skip platform initialization. Keep the login shell's
    // PATH resolved by the host, including for project jobs on macOS.
    if let Some(path) = crate::platform::surface_path() {
        command.env("PATH", path);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000);
    }
}

fn start(
    id: SurfaceId,
    folder: &Path,
    checkout: Option<&deck_protocol::control::Checkout>,
) -> anyhow::Result<u16> {
    let endpoint = folder.join("port");
    let mut child = if let Some(lock) = acquire(folder)? {
        match std::fs::remove_file(&endpoint) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        // The agent or shell and all it starts share the owner's unit.
        let mut command = unit::command(
            std::env::current_exe()?,
            crate::platform::surface_path().map(OsStr::new),
            None,
            &format!("deck-session-{}-{}", id.0, uuid::Uuid::new_v4()),
            unit::Kind::Program,
        );
        // Use the live registration on the first launch. Attaching to an
        // existing owner never changes its ports or reopens project files.
        for key in deck_protocol::resources::inherited_keys() {
            command.env_remove(key);
        }
        if let Some(item) = checkout {
            crate::workbench::data::prepare(item);
            command.envs(crate::workbench::ports::environment(item)?);
        }
        command
            .arg("--session")
            .arg(id.0.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(folder.join("session.log"))?);
        detach(&mut command);
        drop(lock);
        Some(command.spawn().context("starting terminal owner")?)
    } else {
        None
    };
    let deadline = Instant::now() + TIMEOUT;
    let port = loop {
        if let Some(process) = child.as_mut()
            && let Some(exit) = process.try_wait()?
        {
            bail!("session owner exited {exit}, see {}", folder.display());
        }
        if let Ok(value) = std::fs::read_to_string(&endpoint) {
            break value.parse()?;
        }
        ensure!(Instant::now() < deadline, "session {} did not start", id.0);
        std::thread::sleep(Duration::from_millis(5));
    };
    #[cfg(unix)]
    if let Some(mut process) = child {
        std::thread::Builder::new()
            .name(format!("session-{}-wait", id.0))
            .spawn(move || {
                if let Err(error) = process.wait() {
                    tracing::warn!(%error,"waiting for terminal owner");
                }
            })?;
    }
    Ok(port)
}

pub(super) fn attach(
    info: SurfaceInfo,
    program: Option<&str>,
    arguments: &[String],
    restored: Option<&str>,
    notifier: Notifier,
    checkout: Option<&deck_protocol::control::Checkout>,
) -> anyhow::Result<Arc<dyn Surface>> {
    let id = info.id;
    let legacy = program.and_then(crate::agents::Agent::of).is_some();
    ensure!(
        !legacy || live(&paths::host_dir()?, id)?,
        "agent requires the native session driver"
    );
    let folder = base(id)?;
    let port = start(id, &folder, checkout)?;
    let identity = Identity::load_or_create()?;
    let connect = |offer| -> anyhow::Result<_> {
        let socket = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), TIMEOUT)?;
        let (mut reader, mut writer) = channel(socket, &identity, false)?;
        writer.write_frame(&(offer, id))?;
        let (version, running) = reader
            .read_frame::<(u32, bool)>()?
            .context("session owner refused connection")?;
        Ok((reader, writer, version, running))
    };
    let mut connection = connect(VERSION)?;
    if connection.2 == TERMINAL_VERSION {
        // Old owners reply with their version before closing on mismatch.
        // Only retry this handshake, before sending any launch or input.
        drop(connection);
        connection = connect(TERMINAL_VERSION)?;
        ensure!(
            connection.2 == TERMINAL_VERSION,
            "session version changed during handshake"
        );
    }
    let (mut reader, mut writer, version, running) = connection;
    ensure!(
        (TERMINAL_VERSION..=VERSION).contains(&version),
        "session protocol {version}, expected {TERMINAL_VERSION} or {VERSION}"
    );
    if !running {
        ensure!(!legacy, "agent requires the native session driver");
        writer.write_frame(&Launch {
            info: info.clone(),
            program: program.map(str::to_owned),
            arguments: arguments.to_vec(),
            restored: restored.map(str::to_owned),
            project: checkout.map(|item| item.project.clone()),
        })?;
    }
    let title = reader
        .read_frame::<Result<String, String>>()?
        .context("terminal did not start")?
        .map_err(anyhow::Error::msg)?;
    reader.get_ref().set_read_timeout(None)?;
    let (sender, answers) = mpsc::sync_channel(1);
    let title = Arc::new(Mutex::new(title));
    let label = title.clone();
    std::thread::Builder::new()
        .name(format!("session-{}-events", id.0))
        .spawn(move || {
            let mut receive = || -> anyhow::Result<()> {
                while let Some(packet) = reader.read_frame::<Packet>()? {
                    match packet {
                        Packet::Changed(value) => {
                            *label.lock().unwrap_or_else(PoisonError::into_inner) = value;
                            notifier.changed();
                        }
                        Packet::Codex(prefix) => notifier
                            .events
                            .send(SurfaceEvent::CodexThread(id, prefix))
                            .context("host stopped")?,
                        Packet::Answer(value) => {
                            sender.try_send(value).context("unexpected session reply")?;
                        }
                        Packet::Native(thread, state) => notifier
                            .events
                            .send(SurfaceEvent::Native(
                                id,
                                notifier.launch.clone(),
                                thread,
                                state,
                            ))
                            .context("host stopped")?,
                    }
                }
                Ok(())
            };
            if let Err(error) = receive() {
                tracing::warn!(%error,session=id.0,"session link closed");
            }
            notifier.exited();
        })?;
    Ok(Arc::new(Proxy {
        version,
        live_compatible: AtomicBool::new(false),
        info,
        title,
        link: Mutex::new((writer, answers)),
    }))
}

struct Proxy {
    version: u32,
    live_compatible: AtomicBool,
    info: SurfaceInfo,
    title: Arc<Mutex<String>>,
    link: Mutex<(Writer, mpsc::Receiver<Result<Answer, String>>)>,
}

impl Proxy {
    fn call(&self, request: &Request) -> anyhow::Result<Answer> {
        let mut link = self.link.lock().unwrap_or_else(PoisonError::into_inner);
        let result = link
            .0
            .write_frame(request)
            .and_then(|()| Ok(link.1.recv_timeout(TIMEOUT)?));
        if result.is_err() {
            // A late reply must never be interpreted as a later call's answer.
            let _closed = link.0.get_ref().shutdown(Shutdown::Both);
        }
        result?.map_err(anyhow::Error::msg)
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _closed = self
            .link
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .get_ref()
            .shutdown(Shutdown::Both);
    }
}

impl Surface for Proxy {
    fn live(
        &self,
        conversation: String,
        request: Box<deck_protocol::live::Request>,
    ) -> anyhow::Result<Box<deck_protocol::live::Page>> {
        ensure!(
            self.version >= VERSION,
            "session protocol {}, native conversations require {VERSION}, restart this session",
            self.version
        );
        live_request(&self.live_compatible, request, |request| {
            let Answer::Live(page) = self.call(&Request::Live(conversation.clone(), request))?
            else {
                bail!("unexpected conversation response")
            };
            Ok(page)
        })
    }
    fn info(&self) -> SurfaceInfo {
        let mut info = self.info.clone();
        info.title
            .clone_from(&self.title.lock().unwrap_or_else(PoisonError::into_inner));
        info
    }
    fn snapshot(&self) -> Grid {
        self.snapshot_scrolled(&mut ScrollPlace::default())
    }
    fn snapshot_scrolled(&self, place: &mut ScrollPlace) -> Grid {
        if self.info.kind.native() {
            return Grid::blank(
                1,
                2,
                deck_protocol::palette::FOREGROUND,
                deck_protocol::palette::BACKGROUND,
            );
        }
        match self.call(&Request::Grid(*place)) {
            Ok(Answer::Grid(frame, position)) => {
                *place = position;
                if let Some(grid) = frame.to_grid() {
                    return grid;
                }
                tracing::error!("invalid terminal frame");
            }
            Err(error) => tracing::warn!(%error,"reading terminal"),
            Ok(_) => tracing::error!("unexpected terminal response"),
        }
        Grid::blank(
            1,
            2,
            deck_protocol::palette::FOREGROUND,
            deck_protocol::palette::BACKGROUND,
        )
    }
    fn key(&self, key: &Key) -> anyhow::Result<()> {
        self.call(&Request::Key(key.clone())).map(drop)
    }
    fn paste(&self, text: &str) -> anyhow::Result<()> {
        self.call(&Request::Paste(text.to_owned())).map(drop)
    }
    fn resize(&self, rows: u16, columns: u16) -> anyhow::Result<()> {
        self.call(&Request::Resize(rows, columns)).map(drop)
    }
    fn wheel(&self, lines: i32, row: u16, column: u16) -> anyhow::Result<bool> {
        let Answer::Scrolled(sent) = self.call(&Request::Wheel(lines, row, column))? else {
            bail!("expected wheel reply")
        };
        Ok(sent)
    }
    fn unsaved_output(&self) -> Option<String> {
        match self.call(&Request::Output) {
            Ok(Answer::Output(output)) => output,
            Err(error) => {
                tracing::warn!(%error,"saving terminal output");
                None
            }
            Ok(_) => None,
        }
    }
    fn close(&self) {
        if let Err(error) = self.call(&Request::Stop) {
            tracing::warn!(%error,"stopping terminal");
        }
    }
}

// Session protocol 2 spans multiple live schemas. An older owner can
// decode a cursorless Read and refuse it by version. An unknown action
// or a changed cursor breaks its socket before it can check the version.
// One successful read suffices for the lifetime of this connection.
fn live_request(
    compatible: &AtomicBool,
    mut request: Box<deck_protocol::live::Request>,
    mut send: impl FnMut(
        Box<deck_protocol::live::Request>,
    ) -> anyhow::Result<Box<deck_protocol::live::Page>>,
) -> anyhow::Result<Box<deck_protocol::live::Page>> {
    use deck_protocol::live::{Action, Request, VERSION, check_version};
    check_version(request.version)?;
    let mut call = |request| {
        send(request).map_err(|error| {
            // Detached owners from previous releases return a plain
            // version diagnostic. Preserve it for CLI troubleshooting.
            if error.to_string().starts_with("conversation version ") {
                anyhow::anyhow!(
                    "When the agent is idle, right-click the tab and choose Restart session ({error})"
                )
            } else {
                error
            }
        })
    };
    if !compatible.load(Ordering::Relaxed)
        && !matches!(request.action, Action::Read { after: None })
    {
        let page = call(Box::new(Request {
            version: VERSION,
            action: Action::Read { after: None },
        }))?;
        check_version(page.version)?;
        compatible.store(true, Ordering::Relaxed);
    }
    if matches!(
        request.action,
        Action::Control {
            command: deck_protocol::live::AgentAction::Inbox(_, Some(_)),
            ..
        }
    ) {
        request.version = SELECTED_INBOX_VERSION;
    }
    let page = call(request)?;
    check_version(page.version)?;
    compatible.store(true, Ordering::Relaxed);
    Ok(page)
}

#[test]
fn a_legacy_owner_must_refuse_an_inbox_wake_with_a_saved_selection() {
    use deck_protocol::live::{Action, AgentAction, Launch, Provider, Request, Selection, VERSION};
    let request = Box::new(Request {
        version: VERSION,
        action: Action::Control {
            launch: Launch {
                provider: Provider::Codex,
                conversation: "thread".into(),
                generation: "old".into(),
            },
            revision: 0,
            command: AgentAction::Inbox(
                [1; 32],
                Some(Selection {
                    model: "model".into(),
                    effort: Some("low".into()),
                }),
            ),
        },
    });
    let result = live_request(&AtomicBool::new(true), request, |request| {
        assert_ne!(
            request.version, 5,
            "legacy owner would dispatch using its defaults"
        );
        bail!("conversation version {}, expected 5", request.version)
    });
    assert!(result.unwrap_err().to_string().contains("Restart session"));
}

#[test]
fn old_owner_refuses_new_actions_before_decoding_them() {
    use deck_protocol::live::{Action, Edit, Launch, Provider, Request, VERSION};
    let request = Box::new(Request {
        version: VERSION,
        action: Action::Compose(Box::new(Edit {
            launch: Launch {
                provider: Provider::Codex,
                conversation: "thread".into(),
                generation: "old".into(),
            },
            draft: deck_protocol::live::Draft::default(),
            uploads: vec![],
            submit: None,
        })),
    });
    let compatible = AtomicBool::new(false);
    let result = live_request(&compatible, request, |probe| {
        assert!(matches!(probe.action, Action::Read { after: None }));
        bail!("conversation version {}, expected 3", probe.version)
    });
    let error = result.unwrap_err().to_string();
    assert!(error.contains("expected 3"));
    assert!(error.contains("Restart session"));
    assert!(!compatible.load(Ordering::Relaxed));
}

enum Program {
    Terminal(Arc<TerminalSurface>),
    Native(SurfaceInfo),
}

impl Program {
    fn info(&self) -> SurfaceInfo {
        match self {
            Self::Terminal(terminal) => terminal.info(),
            Self::Native(info) => info.clone(),
        }
    }
}

fn execute(program: &Program, request: Request) -> anyhow::Result<Answer> {
    let Program::Terminal(program) = program else {
        // An old terminal client cannot act on a native decision.
        return match request {
            Request::Output => Ok(Answer::Output(None)),
            _ => bail!("this session requires a native conversation viewer"),
        };
    };
    match request {
        Request::Grid(mut place) => {
            return Ok(Answer::Grid(
                Frame::of(&program.snapshot_scrolled(&mut place)),
                place,
            ));
        }
        Request::Output => return Ok(Answer::Output(program.unsaved_output())),
        Request::Key(key) => program.key(&key)?,
        Request::Paste(text) => program.paste(&text)?,
        Request::Resize(rows, columns) => program.resize(rows, columns)?,
        Request::Wheel(lines, row, column) => {
            return Ok(Answer::Scrolled(program.wheel(lines, row, column)?));
        }
        Request::Stop => program.close(),
        Request::Live(..) => bail!("not a terminal operation"),
    }
    Ok(Answer::Done)
}

#[derive(Default)]
struct Sink {
    native: Option<(String, String)>,
    thread_name: Option<String>,
    writer: Option<Writer>,
    prefix: Option<String>,
    ended: bool,
}

impl Sink {
    fn thread_name(&mut self, name: &str) {
        let title = crate::workbench::archive::transcript::short(name);
        self.thread_name = Some(title.clone());
        self.send(&Packet::Changed(title));
    }

    fn activity(&mut self, thread: &str, state: &str) {
        if self
            .native
            .as_ref()
            .is_some_and(|(id, previous)| id == thread && previous == state)
        {
            return;
        }
        self.native = Some((thread.into(), state.into()));
        self.send(&Packet::Native(thread.into(), state.into()));
    }

    fn send(&mut self, packet: &Packet) {
        if let Some(writer) = self.writer.as_mut()
            && let Err(error) = writer.write_frame(packet)
        {
            tracing::debug!(%error,"host detached");
            let _closed = writer.get_ref().shutdown(Shutdown::Both);
            self.writer = None;
        }
    }
}

fn serve(
    id: SurfaceId,
    stream: TcpStream,
    identity: &Identity,
    running: &mut Option<Program>,
    sink: &Arc<Mutex<Sink>>,
    live: &mut live::Session,
) -> anyhow::Result<()> {
    let (mut reader, mut writer) = channel(stream, identity, true)?;
    let (version, requested) = reader
        .read_frame::<(u32, SurfaceId)>()?
        .context("missing session id")?;
    ensure!(id == requested, "wrong terminal");
    // A rollback can still drive a PTY. A native launch has no terminal
    // grid or input, so an old host must refuse it before attaching.
    let negotiated = if version == TERMINAL_VERSION && !matches!(running, Some(Program::Native(_)))
    {
        TERMINAL_VERSION
    } else {
        VERSION
    };
    writer.write_frame(&(negotiated, running.is_some()))?;
    ensure!(
        negotiated == version,
        "host protocol {version}, expected {VERSION}"
    );
    let mut events = None;
    if running.is_none() {
        let launch = reader.read_frame::<Launch>()?.context("missing launch")?;
        ensure!(launch.info.id == id, "invalid launch id");
        let (sender, receiver) = mpsc::channel();
        let notifier = Notifier {
            surface: id,
            launch: Arc::new(()),
            events: sender,
        };
        let program = live
            .start(
                &launch.info,
                launch.project.as_ref(),
                negotiated == VERSION,
                sink.clone(),
            )
            .and_then(|native| {
                if native {
                    return Ok(Program::Native(launch.info));
                }
                TerminalSurface::spawn(
                    launch.info,
                    launch.program.as_deref(),
                    &launch.arguments,
                    launch.restored.as_deref(),
                    notifier,
                    launch.project.as_ref(),
                )
                .map(Program::Terminal)
            });
        match program {
            Ok(program) => {
                if let Program::Terminal(terminal) = &program {
                    events = Some((receiver, terminal.clone()));
                }
                *running = Some(program);
            }
            Err(error) => {
                writer.write_frame(&Err::<String, _>(format!("{error:#}")))?;
                sink.lock().unwrap_or_else(PoisonError::into_inner).ended = true;
                return Err(error);
            }
        }
    }
    let program = running.as_ref().context("no running session")?;
    if let Some((events, program)) = events {
        let sink = sink.clone();
        // Never wait for the host while consuming PTY output. Remember the
        // first Codex title even if it arrived between host versions.
        std::thread::Builder::new()
            .name("terminal-events".into())
            .spawn(move || {
                loop {
                    let event = match events.recv_timeout(Duration::from_secs(60)) {
                        Ok(event) => event,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(_) => break,
                    };
                    let mut output = sink.lock().unwrap_or_else(PoisonError::into_inner);
                    let packet = match event {
                        SurfaceEvent::Exited(..) => {
                            output.ended = true;
                            if let Some(writer) = output.writer.take() {
                                let _closed = writer.get_ref().shutdown(Shutdown::Both);
                            }
                            break;
                        }
                        SurfaceEvent::Changed(_) => Packet::Changed(program.info().title),
                        SurfaceEvent::CodexThread(_, prefix) => {
                            output.prefix = Some(prefix.clone());
                            Packet::Codex(prefix)
                        }
                        _ => continue,
                    };
                    output.send(&packet);
                }
            })?;
    }
    {
        let mut output = sink.lock().unwrap_or_else(PoisonError::into_inner);
        let title = output
            .thread_name
            .clone()
            .unwrap_or_else(|| program.info().title);
        writer.write_frame(&Ok::<_, String>(title))?;
        if let Some((thread, state)) = &output.native {
            writer.write_frame(&Packet::Native(thread.clone(), state.clone()))?;
        }
        if let Some(prefix) = &output.prefix {
            writer.write_frame(&Packet::Codex(prefix.clone()))?;
        }
        if output.ended {
            return Ok(());
        }
        output.writer = Some(writer);
    }
    reader.get_ref().set_read_timeout(None)?;
    while let Some(request) = reader.read_frame::<Request>()? {
        let stop = matches!(request, Request::Stop);
        if stop {
            let mut output = sink.lock().unwrap_or_else(PoisonError::into_inner);
            output.ended = true;
            if let Some(mut writer) = output.writer.take() {
                writer.write_frame(&Packet::Answer(Ok(Answer::Done)))?;
            }
            break;
        }
        let answer = match request {
            Request::Live(conversation, request) if negotiated == VERSION => live
                .handle(id, program.info().icon, &conversation, *request)
                .map(Answer::Live),
            other => execute(program, other),
        }
        .map_err(|error| format!("{error:#}"));
        let mut output = sink.lock().unwrap_or_else(PoisonError::into_inner);
        output
            .writer
            .as_mut()
            .context("host detached")?
            .write_frame(&Packet::Answer(answer))?;
    }
    Ok(())
}

pub(super) fn run(id: SurfaceId) -> anyhow::Result<()> {
    let folder = base(id)?;
    let _lock = acquire(&folder)?.context("session already running")?;
    let identity = Identity::load_or_create()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    paths::write_pid_file(&folder, "owner.pid")?;
    let generation = uuid::Uuid::new_v4().to_string();
    paths::write_atomically(&folder.join("generation"), generation.as_bytes())?;
    // Before the port: the host attaches once that exists, and must not
    // mistake this owner for one that predates the record.
    Running {
        generation: generation.clone(),
        source: SOURCE.map(str::to_owned),
        version: None,
    }
    .save(id)?;
    let mut live = live::Session::new(generation);
    paths::write_atomically(
        &folder.join("port"),
        listener.local_addr()?.port().to_string().as_bytes(),
    )?;
    let sink = Arc::new(Mutex::new(Sink::default()));
    let mut running = None;
    let startup = Instant::now();
    let mut check = Instant::now() + Duration::from_secs(1);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                if let Err(error) = serve(id, stream, &identity, &mut running, &sink, &mut live) {
                    tracing::debug!(%error,"session connection closed");
                }
                let mut output = sink.lock().unwrap_or_else(PoisonError::into_inner);
                output.writer = None;
                if output.ended {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if running.is_none() && startup.elapsed() > TIMEOUT {
                    break;
                }
                if Instant::now() >= check {
                    if sink.lock().unwrap_or_else(PoisonError::into_inner).ended
                        || crate::state::load(&paths::host_dir()?)
                            .is_ok_and(|saved| !saved.surfaces.iter().any(|s| s.id == id))
                    {
                        break;
                    }
                    check = Instant::now() + Duration::from_secs(2);
                }
                std::thread::sleep(if running.is_some() {
                    Duration::from_millis(40)
                } else {
                    Duration::from_millis(2)
                });
            }
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(Program::Terminal(program)) = running {
        program.close();
        program.wait_for_exit()?;
    }
    Ok(())
}

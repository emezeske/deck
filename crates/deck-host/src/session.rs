//! A PTY lives in a separate invocation of deck-host. Only its owning
//! machine can attach. The kernel lock, never a stale PID or port file,
//! decides whether starting another program is safe.
use std::fs::File;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
};
use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;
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
}

#[derive(Serialize, Deserialize)]
enum Answer {
    Done,
    Scrolled(bool),
    Grid(Frame, ScrollPlace),
    Output(Option<String>),
}

#[derive(Serialize, Deserialize)]
enum Packet {
    Answer(Result<Answer, String>),
    Changed(String),
    Codex(String),
}

fn base(id: SurfaceId) -> anyhow::Result<PathBuf> {
    Ok(paths::host_dir()?.join("sessions").join(id.0.to_string()))
}

fn acquire(folder: &Path) -> anyhow::Result<Option<File>> {
    std::fs::create_dir_all(folder)?;
    let file = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(folder.join("lock"))?;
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

fn start(id: SurfaceId, folder: &Path) -> anyhow::Result<u16> {
    let endpoint = folder.join("port");
    let mut child = if let Some(lock) = acquire(folder)? {
        match std::fs::remove_file(&endpoint) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--session")
            .arg(id.0.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(folder.join("session.log"))?);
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
    project: Option<&Project>,
) -> anyhow::Result<Arc<dyn Surface>> {
    let id = info.id;
    let folder = base(id)?;
    let port = start(id, &folder)?;
    let socket = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), TIMEOUT)?;
    let (mut reader, mut writer) = channel(socket, &Identity::load_or_create()?, false)?;
    writer.write_frame(&(VERSION, id))?;
    let (version, running) = reader
        .read_frame::<(u32, bool)>()?
        .context("session owner refused connection")?;
    ensure!(
        version == VERSION,
        "session protocol {version}, expected {VERSION}"
    );
    if !running {
        // A running Claude has already loaded its settings. A missing
        // launch dependency must never prevent attaching to that PTY.
        let mut arguments = arguments.to_vec();
        if info.icon == deck_protocol::SurfaceIcon::ClaudeCode {
            let settings = crate::starter::claude_settings()?;
            arguments.extend([
                "--settings".to_owned(),
                settings
                    .to_str()
                    .context("invalid Claude settings path")?
                    .to_owned(),
            ]);
        }
        writer.write_frame(&Launch {
            info: info.clone(),
            program: program.map(str::to_owned),
            arguments,
            restored: restored.map(str::to_owned),
            project: project.cloned(),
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
        info,
        title,
        link: Mutex::new((writer, answers)),
    }))
}

struct Proxy {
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

fn execute(program: &TerminalSurface, request: Request) -> anyhow::Result<Answer> {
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
    }
    Ok(Answer::Done)
}

#[derive(Default)]
struct Sink {
    writer: Option<Writer>,
    prefix: Option<String>,
    ended: bool,
}

fn serve(
    id: SurfaceId,
    stream: TcpStream,
    identity: &Identity,
    terminal: &mut Option<Arc<TerminalSurface>>,
    sink: &Arc<Mutex<Sink>>,
) -> anyhow::Result<()> {
    let (mut reader, mut writer) = channel(stream, identity, true)?;
    let (version, requested) = reader
        .read_frame::<(u32, SurfaceId)>()?
        .context("missing session id")?;
    ensure!(id == requested, "wrong terminal");
    writer.write_frame(&(VERSION, terminal.is_some()))?;
    ensure!(
        VERSION == version,
        "host protocol {version}, expected {VERSION}"
    );
    let mut events = None;
    if terminal.is_none() {
        let launch = reader.read_frame::<Launch>()?.context("missing launch")?;
        ensure!(launch.info.id == id, "invalid launch id");
        let (sender, receiver) = mpsc::channel();
        let notifier = Notifier {
            surface: id,
            launch: Arc::new(()),
            events: sender,
        };
        let program = TerminalSurface::spawn(
            launch.info,
            launch.program.as_deref(),
            &launch.arguments,
            launch.restored.as_deref(),
            notifier,
            launch.project.as_ref(),
        );
        match program {
            Ok(program) => {
                *terminal = Some(program);
                events = Some(receiver);
            }
            Err(error) => {
                writer.write_frame(&Err::<String, _>(format!("{error:#}")))?;
                sink.lock().unwrap_or_else(PoisonError::into_inner).ended = true;
                return Err(error);
            }
        }
    }
    let program = terminal.as_ref().context("no terminal")?.clone();
    if let Some(events) = events {
        let sink = sink.clone();
        let program = program.clone();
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
                    if let Some(writer) = output.writer.as_mut()
                        && let Err(error) = writer.write_frame(&packet)
                    {
                        tracing::debug!(%error,"host detached");
                        let _closed = writer.get_ref().shutdown(Shutdown::Both);
                        output.writer = None;
                    }
                }
            })?;
    }
    {
        let mut output = sink.lock().unwrap_or_else(PoisonError::into_inner);
        writer.write_frame(&Ok::<_, String>(program.info().title))?;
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
        let answer = execute(&program, request).map_err(|error| format!("{error:#}"));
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
    paths::write_atomically(
        &folder.join("generation"),
        uuid::Uuid::new_v4().to_string().as_bytes(),
    )?;
    paths::write_atomically(
        &folder.join("port"),
        listener.local_addr()?.port().to_string().as_bytes(),
    )?;
    let sink = Arc::new(Mutex::new(Sink::default()));
    let mut terminal = None;
    let startup = Instant::now();
    let mut check = Instant::now() + Duration::from_secs(1);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                if let Err(error) = serve(id, stream, &identity, &mut terminal, &sink) {
                    tracing::debug!(%error,"session connection closed");
                }
                let mut output = sink.lock().unwrap_or_else(PoisonError::into_inner);
                output.writer = None;
                if output.ended {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if terminal.is_none() && startup.elapsed() > TIMEOUT {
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
                std::thread::sleep(if terminal.is_some() {
                    Duration::from_millis(40)
                } else {
                    Duration::from_millis(2)
                });
            }
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(program) = terminal {
        program.close();
        program.wait_for_exit()?;
    }
    Ok(())
}

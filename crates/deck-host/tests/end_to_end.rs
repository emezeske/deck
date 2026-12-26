//! Drives the real host binary over TCP, as a client would. Every host here
//! keeps its state in a temporary folder (`DECK_STATE_DIR`), never the real
//! one.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use deck_protocol::secure::{self, Identity, SecureReader, SecureWriter};
use deck_protocol::{ClientMessage, Grid, HostMessage, PROTOCOL_VERSION, SurfaceId, SurfaceKind};
use tempfile::TempDir;

#[path = "end_to_end/workbench.rs"]
mod workbench;

#[cfg(feature = "test-support")]
#[path = "end_to_end/fuzz.rs"]
mod fuzz;

const TIMEOUT: Duration = Duration::from_secs(15);

/// The host process, killed when the test ends, also on failure.
struct Host {
    child: Child,
    address: String,
    state: std::path::PathBuf,
}

impl Drop for Host {
    fn drop(&mut self) {
        // Some tests deliberately kill the host to check reattachment.
        // On a failed assertion, no next host will reclaim the owners.
        if std::thread::panicking()
            && !self.address.is_empty()
            && let Err(error) = shutdown_sessions(self, true)
        {
            tracing::warn!(%error, "stopping sessions of a failed test");
        }
        let _killed = self.child.kill().is_err();
        let _reaped = self.child.wait().is_err();
    }
}

fn start_host(state: &Path) -> Host {
    start_host_with_root(state, state)
}

fn start_host_with_root(state: &Path, root: &Path) -> Host {
    start_host_at(state, root, None)
}

fn start_host_at(state: &Path, root: &Path, home: Option<&Path>) -> Host {
    launch(server_command(state, root, home), state)
}

fn server_command(state: &Path, root: &Path, home: Option<&Path>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_deck-host"));
    if let Some(home) = home {
        command.env("USERPROFILE", home).env("HOME", home);
    }
    if root.is_relative() {
        command.current_dir(state.parent().expect("the test state has a parent"));
    }
    command
        .arg("127.0.0.1:0")
        .env("DECK_STATE_DIR", root)
        .env("CODEX_HOME", state.join("codex"))
        .env("CLAUDE_CONFIG_DIR", state.join("claude"))
        // Neovim's history.
        .env("XDG_STATE_HOME", state.join("xdg"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

fn launch(mut command: Command, state: &Path) -> Host {
    let mut child = command.spawn().expect("the host binary starts");
    let stdout = child.stdout.take().expect("stdout is piped");
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("host-stdout".to_owned())
        .spawn(move || {
            let mut line = String::new();
            let _read = BufReader::new(stdout).read_line(&mut line);
            let _sent = sender.send(line);
        })
        .expect("the stdout thread starts");
    // Built before the wait, so a host that never answers is still killed.
    let mut host = Host {
        child,
        address: String::new(),
        state: state.to_owned(),
    };
    let line = receiver
        .recv_timeout(TIMEOUT)
        .expect("the host prints its address");
    line.trim()
        .strip_prefix("listening on ")
        .unwrap_or_else(|| panic!("unexpected first line: {line:?}"))
        .clone_into(&mut host.address);
    host
}

/// A connection to the host, encrypted as a client's is.
struct Peer {
    reader: SecureReader<TcpStream>,
    writer: SecureWriter<TcpStream>,
    /// Each attached surface's screen, kept from its frames as a client
    /// keeps it.
    screens: HashMap<SurfaceId, Grid>,
}

/// Connects as a client on the host's own machine: with the identity in
/// the host's state folder.
fn connect(host: &Host, state: &Path) -> Peer {
    connect_as(host, &state.join("identity.key"))
}

/// Connects as the machine whose identity is in `identity`.
fn connect_as(host: &Host, identity: &Path) -> Peer {
    let identity = Identity::load_or_create_at(identity).expect("an identity can be made");
    let mut stream = TcpStream::connect(&host.address).expect("the host accepts");
    stream
        .set_read_timeout(Some(TIMEOUT))
        .expect("a read timeout can be set");
    let (session, _) = secure::initiate(&mut stream, &identity).expect("the handshake completes");
    let (reader, writer) = session.split(stream.try_clone().expect("the socket clones"), stream);
    Peer {
        reader,
        writer,
        screens: HashMap::new(),
    }
}

impl Peer {
    fn send(&mut self, message: &ClientMessage) {
        self.writer
            .write_frame(message)
            .expect("the host accepts a message");
    }

    fn receive(&mut self) -> HostMessage {
        self.reader
            .read_frame()
            .unwrap_or_else(|error| {
                let screens: Vec<_> = self
                    .screens
                    .keys()
                    .map(|&id| {
                        self.screen_text(id)
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .collect();
                panic!("reading a frame: {error:#}, last screens: {screens:?}");
            })
            .expect("the host keeps the connection open")
    }

    fn say_hello(&mut self, protocol_version: u32) -> HostMessage {
        self.say_hello_showing(protocol_version, None)
    }

    /// Says hello as a client already showing a pairing code would.
    fn say_hello_showing(
        &mut self,
        protocol_version: u32,
        shown_code: Option<&str>,
    ) -> HostMessage {
        self.send(&ClientMessage::Hello {
            protocol_version,
            machine: "test machine".to_owned(),
            shown_code: shown_code.map(ToOwned::to_owned),
        });
        self.receive()
    }

    fn hello(&mut self) -> Vec<deck_protocol::SurfaceInfo> {
        match self.say_hello(PROTOCOL_VERSION) {
            HostMessage::Welcome { surfaces, .. } => surfaces,
            other => panic!("expected Welcome, got {other:?}"),
        }
    }
}

/// A program that prints a marker and stays running.
fn marker_program() -> (String, Vec<String>) {
    if cfg!(windows) {
        (
            "cmd.exe".to_owned(),
            vec!["/k".to_owned(), "echo deck-probe-marker".to_owned()],
        )
    } else {
        (
            "sh".to_owned(),
            vec![
                "-c".to_owned(),
                "echo deck-probe-marker; sleep 60".to_owned(),
            ],
        )
    }
}

fn open_terminal(stream: &mut Peer, directory: &Path) -> SurfaceId {
    let (program, arguments) = marker_program();
    stream.send(&ClientMessage::Open {
        kind: SurfaceKind::Terminal {
            program: Some(program),
            arguments,
        },
        directory: Some(directory.to_string_lossy().into_owned()),
    });
    loop {
        match stream.receive() {
            HostMessage::Opened { surface } => return surface.id,
            HostMessage::OpenFailed { message } => panic!("the host could not open it: {message}"),
            _ => {}
        }
    }
}

impl Peer {
    /// Receives one message, keeping the screen a frame of it brings.
    fn receive_tracking(&mut self) -> HostMessage {
        let message = self.receive();
        match &message {
            HostMessage::Grid { surface, frame, .. } => {
                let grid = frame.to_grid().expect("a whole frame fills its size");
                self.screens.insert(*surface, grid);
            }
            HostMessage::GridUpdate {
                surface, update, ..
            } => {
                let screen = self
                    .screens
                    .get_mut(surface)
                    .expect("an update comes after a whole frame");
                deck_protocol::frames::apply(screen, update).expect("the update fits the screen");
            }
            _ => {}
        }
        message
    }

    fn screen_text(&self, surface: SurfaceId) -> String {
        self.screens.get(&surface).map_or_else(String::new, |grid| {
            grid.cells.iter().map(|cell| cell.text).collect()
        })
    }
}

fn wait_for_text(stream: &mut Peer, surface: SurfaceId, needle: &str) {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if stream.screen_text(surface).contains(needle) {
            return;
        }
        stream.receive_tracking();
    }
    panic!("{needle:?} never appeared in surface {}", surface.0);
}

fn temporary_folder() -> TempDir {
    tempfile::tempdir().expect("a temporary folder can be made")
}

#[test]
fn a_terminal_program_s_output_reaches_an_attached_client() {
    let state = temporary_folder();
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    assert_eq!(stream.hello(), Vec::new());
    let surface = open_terminal(&mut stream, state.path());
    stream.send(&ClientMessage::Attach { surface });
    wait_for_text(&mut stream, surface, "deck-probe-marker");
    park_sessions(&host);
}

/// Request a fresh screen after preceding inputs, without relying on the
/// shell printing anything or a resize producing any PTY output.
fn fresh_size(peer: &mut Peer, surface: SurfaceId) -> (u16, u16) {
    // ListSurfaces is answered on this same writer. Frames before that
    // answer might have been in flight before our last request.
    peer.send(&ClientMessage::ListSurfaces);
    let deadline = Instant::now() + TIMEOUT;
    while !matches!(peer.receive(), HostMessage::Surfaces { .. }) {
        assert!(Instant::now() < deadline);
    }
    peer.send(&ClientMessage::Resync { surface });
    loop {
        assert!(Instant::now() < deadline);
        if let HostMessage::Grid { frame, .. } = peer.receive() {
            let grid = frame.to_grid().expect("a whole frame fills its size");
            return (grid.rows, grid.columns);
        }
    }
}

#[test]
fn a_terminal_follows_the_client_using_it() {
    let state = temporary_folder();
    let host = start_host(state.path());
    let mut first = connect(&host, state.path());
    first.hello();
    let surface = open_terminal(&mut first, state.path());
    let mut second = connect(&host, state.path());
    second.hello();
    first.send(&ClientMessage::Attach { surface });
    first.send(&ClientMessage::Resize {
        surface,
        rows: 30,
        columns: 96,
    });
    first.send(&ClientMessage::Paste {
        surface,
        text: "a".to_owned(),
    });
    assert_eq!(fresh_size(&mut first, surface), (30, 96));
    second.send(&ClientMessage::Attach { surface });
    second.send(&ClientMessage::Resize {
        surface,
        rows: 35,
        columns: 111,
    });
    assert_eq!(fresh_size(&mut second, surface), (30, 96));
    second.send(&ClientMessage::Paste {
        surface,
        text: "b".to_owned(),
    });
    assert_eq!(fresh_size(&mut second, surface), (35, 111));
    first.send(&ClientMessage::Key {
        surface,
        key: deck_protocol::Key {
            name: "c".to_owned(),
            text: Some("c".to_owned()),
            control: false,
            alt: false,
            shift: false,
            platform: false,
        },
    });
    assert_eq!(fresh_size(&mut first, surface), (30, 96));
    second.send(&ClientMessage::TakeSize { surface });
    assert_eq!(fresh_size(&mut second, surface), (35, 111));
    // A newly selected tab can be clicked before its first draw.
    let mut third = connect(&host, state.path());
    third.hello();
    third.send(&ClientMessage::Attach { surface });
    third.send(&ClientMessage::TakeSize { surface });
    third.send(&ClientMessage::Resize {
        surface,
        rows: 38,
        columns: 140,
    });
    assert_eq!(fresh_size(&mut third, surface), (38, 140));
    first.send(&ClientMessage::Close { surface });
    park_sessions(&host);
}

/// The client shows this message to the owner, so it must say what is
/// wrong in a line, not dump the PATH. Unix only: Windows looks programs up
/// its own way.
#[cfg(unix)]
#[test]
fn opening_a_program_that_is_not_installed_says_so() {
    let state = temporary_folder();
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    stream.hello();
    stream.send(&ClientMessage::Open {
        kind: SurfaceKind::Terminal {
            program: Some("deck-no-such-program".to_owned()),
            arguments: Vec::new(),
        },
        directory: Some(state.path().to_string_lossy().into_owned()),
    });
    loop {
        match stream.receive() {
            // OpenFailed, which the client shows; an Error would only be
            // logged there.
            HostMessage::OpenFailed { message } => {
                assert_eq!(
                    message,
                    "could not start deck-no-such-program: it was not found on the PATH"
                );
                break;
            }
            HostMessage::Opened { .. } => panic!("a missing program opened a surface"),
            _ => {}
        }
    }
}

/// A Neovim tab is named after its buffer: the host turns on Neovim's
/// 'title' and passes on the title Neovim reports. Needs a real Neovim, on
/// PATH or named by `DECK_NVIM`, like every machine Deck is developed on.
#[test]
fn a_neovim_surface_is_named_after_its_buffer() {
    let state = temporary_folder();
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    stream.hello();
    let surface = open_neovim(&mut stream, state.path());
    wait_for_title(&mut stream, surface, "[No Name]");
    std::fs::write(state.path().join("click.md"), "first\nsecond\nthird\n").unwrap();
    type_keys(
        &mut stream,
        surface,
        ":set mouse=a nonumber norelativenumber signcolumn=no\n:edit click.md\n",
    );
    let deadline = Instant::now() + TIMEOUT;
    while !stream.screens.get(&surface).is_some_and(|grid| {
        grid.editor_path
            .as_deref()
            .is_some_and(|path| path.ends_with("click.md"))
    }) {
        assert!(Instant::now() < deadline);
        stream.receive_tracking();
    }
    stream.send(&ClientMessage::EditorClick {
        surface,
        row: 1,
        column: 2,
    });
    while !stream.screens[&surface]
        .cursor
        .is_some_and(|cursor| cursor.row == 1 && cursor.column == 2)
    {
        assert!(Instant::now() < deadline);
        stream.receive_tracking();
    }
}

#[test]
fn editor_dictation_requires_one_unchanged_insert_position() {
    use deck_protocol::control::{Command, Reply};
    let state = temporary_folder();
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    stream.hello();
    let surface = open_neovim(&mut stream, state.path());
    wait_for_title(&mut stream, surface, "[No Name]");
    let mut link = workbench::local(&host, state.path());
    let mut request = |edit| {
        link.call(Command::EditorDictation { surface, edit })
            .unwrap()
    };
    assert_eq!(request(None), Reply::EditorTicket(None));
    type_keys(&mut stream, surface, "ivoice");
    wait_for_text(&mut stream, surface, "voice");
    let Reply::EditorTicket(Some(stale)) = request(None) else {
        panic!("insert capture")
    };
    type_keys(&mut stream, surface, "change");
    wait_for_text(&mut stream, surface, "voicechange");
    assert_eq!(
        request(Some((stale, "lost".into()))),
        Reply::EditorTicket(None)
    );
    let Reply::EditorTicket(Some(stale)) = request(None) else {
        panic!("capture before leaving Insert mode")
    };
    // A second viewer can leave Insert mode and then return to exactly
    // the same buffer, insertion point and revision.
    for (keys, column) in [("\x1b", 10), ("a", 11)] {
        type_keys(&mut stream, surface, keys);
        let deadline = Instant::now() + TIMEOUT;
        while stream.screens[&surface]
            .cursor
            .is_none_or(|cursor| cursor.column != column)
        {
            assert!(Instant::now() < deadline);
            stream.receive_tracking();
        }
    }
    assert_eq!(
        request(Some((stale, "wrong insert session".into()))),
        Reply::EditorTicket(None)
    );
    let Reply::EditorTicket(Some(ticket)) = request(None) else {
        panic!("capture after reentering Insert mode")
    };
    let paste = Some((ticket, " λ <Esc>\nsecond".into()));
    assert_eq!(request(paste.clone()), Reply::Done);
    assert_eq!(request(paste), Reply::EditorTicket(None));
    type_keys(&mut stream, surface, "line");
    wait_for_text(&mut stream, surface, "secondline");
    assert!(stream.screen_text(surface).contains("voicechange λ <Esc>"));
}

#[cfg(target_os = "linux")]
#[test]
fn closing_an_editor_reaps_its_process() {
    let state = temporary_folder();
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    stream.hello();
    let surface = open_neovim(&mut stream, state.path());
    wait_for_title(&mut stream, surface, "[No Name]");
    type_keys(
        &mut stream,
        surface,
        ":echo 'editor:' . getpid() . ':ready'\n",
    );
    wait_for_text(&mut stream, surface, ":ready");
    let deadline = Instant::now() + Duration::from_secs(3);
    let pid = loop {
        if let Some((_, text)) = stream.screen_text(surface).split_once("editor:")
            && let Some((pid, _)) = text.split_once(":ready")
            && let Ok(pid) = pid.parse::<u32>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline);
        stream.receive_tracking();
    };
    let process = std::path::PathBuf::from(format!("/proc/{pid}"));
    assert!(process.exists());
    stream.send(&ClientMessage::Close { surface });
    while process.exists() {
        assert!(
            Instant::now() < deadline,
            "editor remains: {:?}",
            std::fs::read_to_string(process.join("stat"))
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn open_neovim(stream: &mut Peer, directory: &Path) -> SurfaceId {
    stream.send(&ClientMessage::Open {
        kind: SurfaceKind::Neovim,
        directory: Some(directory.to_string_lossy().into_owned()),
    });
    let surface = loop {
        match stream.receive_tracking() {
            HostMessage::Opened { surface } => break surface.id,
            HostMessage::OpenFailed { message } => panic!(
                "Neovim did not start, and this test needs it: install Neovim, or set DECK_NVIM \
                 to its path ({message})"
            ),
            _ => {}
        }
    };
    stream.send(&ClientMessage::Attach { surface });
    surface
}

fn wait_for_title(stream: &mut Peer, surface: SurfaceId, expected: &str) {
    let deadline = Instant::now() + TIMEOUT;
    let mut last_title = None;
    while Instant::now() < deadline {
        // The name comes in the first full frame, or later in an update
        // when Neovim names its buffer after that frame went out.
        let title = match stream.receive_tracking() {
            HostMessage::Grid {
                surface: id, title, ..
            } if id == surface => Some(title),
            HostMessage::GridUpdate {
                surface: id, title, ..
            } if id == surface => title,
            _ => None,
        };
        if let Some(title) = title {
            if title == expected {
                return;
            }
            last_title = Some(title);
        }
    }
    panic!("the Neovim tab was never named {expected:?}; its last title was {last_title:?}");
}

fn type_keys(stream: &mut Peer, surface: SurfaceId, keys: &str) {
    for character in keys.chars() {
        let name = match character {
            '\n' => "enter".to_owned(),
            '\x1b' => "escape".to_owned(),
            _ => character.to_string(),
        };
        stream.send(&ClientMessage::Key {
            surface,
            key: deck_protocol::Key {
                name,
                text: Some(character.to_string()),
                control: false,
                alt: false,
                shift: false,
                platform: false,
            },
        });
    }
}

#[test]
fn unavailable_editor_work_survives_until_its_folder_and_checkpoint_are_readable() {
    let state = temporary_folder();
    let work = state.path().join("work");
    let surface = SurfaceId(1);
    let output = state.path().join(format!("host/output/{}.txt", surface.0));
    std::fs::create_dir_all(output.parent().unwrap()).unwrap();
    let saved = serde_json::json!({
        "next_surface": 2,
        "surfaces": [{"id": surface, "kind": SurfaceKind::Neovim, "directory": work, "title": ""}]
    });
    std::fs::write(state.path().join("host/state.json"), saved.to_string()).unwrap();
    let recovery =
        r#"{"version":1,"buffers":[{"path":"","active":true,"lines":["pending work"]}]}"#;
    std::fs::write(&output, recovery).unwrap();
    let check_ended = || {
        let host = start_host(state.path());
        let surfaces = connect(&host, state.path()).hello();
        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces[0].id, surface);
        assert!(!surfaces[0].running);
    };
    check_ended();
    assert_eq!(std::fs::read_to_string(&output).unwrap(), recovery);
    std::fs::create_dir(&work).unwrap();
    std::fs::write(&output, [0xff]).unwrap();
    check_ended();
    std::fs::write(&output, "{broken").unwrap();
    check_ended();
    let invalid = r#"{"version":1,"buffers":{"work":{"path":"","lines":["unsaved"]}}}"#;
    std::fs::write(&output, invalid).unwrap();
    check_ended();
    assert_eq!(std::fs::read_to_string(&output).unwrap(), invalid);
    let first = work.join("one.txt");
    let second = work.join("two.txt");
    std::fs::write(&first, "saved").unwrap();
    std::fs::hard_link(&first, &second).unwrap();
    let linked = serde_json::json!({
        "version": 1,
        "buffers": [
            {"path": first, "active": true, "lines": ["first edit"]},
            {"path": second, "lines": ["second edit"]},
        ],
    })
    .to_string();
    std::fs::write(&output, &linked).unwrap();
    check_ended();
    assert_eq!(std::fs::read_to_string(&output).unwrap(), linked);
    std::fs::write(&output, recovery).unwrap();
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    assert!(stream.hello()[0].running);
    stream.send(&ClientMessage::Attach { surface });
    wait_for_text(&mut stream, surface, "pending work");
}

#[test]
fn a_restarted_neovim_restores_dirty_buffers_and_positions_without_writing_files() {
    let state = temporary_folder();
    let file = state.path().join("first file.txt");
    std::fs::write(&file, "first line\nabcdef\n").unwrap();
    let surface = {
        let host = start_host(state.path());
        let mut stream = connect(&host, state.path());
        stream.hello();
        let id = open_neovim(&mut stream, state.path());
        wait_for_title(&mut stream, id, "[No Name]");
        type_keys(&mut stream, id, ":edit first\\ file.txt\n2G0lliUNSAVED\x1b");
        wait_for_text(&mut stream, id, "abUNSAVEDcdef");
        type_keys(&mut stream, id, ":hide enew\niSECOND\x1b0ll");
        wait_for_text(&mut stream, id, "SECOND");
        let output = state.path().join(format!("host/output/{}.txt", id.0));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !std::fs::read_to_string(&output).is_ok_and(|text| text.contains("SECOND")) {
            assert!(Instant::now() < deadline, "no editor recovery checkpoint");
            std::thread::sleep(Duration::from_millis(20));
        }
        id
    };
    std::fs::write(&file, "a change outside the editor\n").unwrap();
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    assert_eq!(stream.hello()[0].id, surface);
    stream.send(&ClientMessage::Attach { surface });
    wait_for_text(&mut stream, surface, "SECOND");
    type_keys(&mut stream, surface, "i!\x1b");
    wait_for_text(&mut stream, surface, "SE!COND");
    type_keys(&mut stream, surface, ":hide bnext\n");
    wait_for_text(&mut stream, surface, "abUNSAVEDcdef");
    type_keys(&mut stream, surface, "i!\x1b");
    wait_for_text(&mut stream, surface, "abUNSAVE!Dcdef");
    type_keys(&mut stream, surface, ":echo 'guard=' . &readonly\n");
    wait_for_text(&mut stream, surface, "guard=1");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "a change outside the editor\n"
    );
    stream.send(&ClientMessage::Close { surface });
    let deadline = Instant::now() + TIMEOUT;
    while !matches!(stream.receive(), HostMessage::Closed { surface: id } if id == surface) {
        assert!(Instant::now() < deadline);
    }
    let output = state.path().join(format!("host/output/{}.txt", surface.0));
    while output.exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Keep the fixture reading its input until shutdown. An immediate exit can
/// interleave with the next open reply or leave an owner still draining
/// after the host observes Exited.
fn agent_host(directory: &Path, root: &Path) -> Host {
    let bin = directory.join("bin");
    std::fs::create_dir_all(&bin).expect("fixture executables");
    let hello = serde_json::json!({"type":"control_response","response":{
        "request_id":"deck","subtype":"success","response":{"claude_code_version":"test",
        "models":[{"value":"default"},{"value":"sonnet","resolvedModel":"claude-sonnet-test",
            "supportedEffortLevels":["low","high"]}]}
    }});
    // Claude then reports the model and effort it applies, which the
    // selectors show in place of "default".
    let settings = serde_json::json!({"type":"control_response","response":{
        "request_id":"deck-settings","subtype":"success",
        "response":{"applied":{"model":"claude-sonnet-test","effort":"high"}}
    }});
    for agent in ["claude", "codex"] {
        let launches = bin.join(format!("{agent}.launches"));
        let launches = launches.display();
        #[cfg(windows)]
        let settings_step = if agent == "claude" {
            format!("set /p settings=\r\necho {settings}\r\n")
        } else {
            String::new()
        };
        #[cfg(windows)]
        std::fs::write(
            bin.join(format!("{agent}.cmd")),
            format!("@echo off\r\n> {agent}.args echo %DECK_STATE_DIR% %*\r\n>> \"{launches}\" echo %*\r\nset /p init=\r\necho {hello}\r\n{settings_step}%SystemRoot%\\System32\\find.exe /v \"\" >nul\r\n"),
        ).expect("writing agent fixture");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let settings_step = if agent == "claude" {
                format!("read -r settings\necho '{settings}'\n")
            } else {
                String::new()
            };
            let program = bin.join(agent);
            std::fs::write(
                &program,
                format!("#!/bin/sh\nprintf '%s\\n' \"$DECK_STATE_DIR $*\" > {agent}.args\nprintf '%s\\n' \"$*\" >> '{launches}'\nread -r init\necho '{hello}'\n{settings_step}while read -r message; do :; done\n"),
            ).expect("writing agent fixture");
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
                .expect("making agent fixture executable");
        }
    }
    let mut command = server_command(directory, root, None);
    command.env_remove("SHELL").env("PATH", bin);
    launch(command, directory)
}

fn model_snapshot(
    host: &Host,
    root: &Path,
    id: SurfaceId,
) -> (
    deck_protocol::live::Launch,
    Option<deck_protocol::live::Selection>,
) {
    let mut link = workbench::local(host, root);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match link.conversation(id, None) {
            Ok((pages, selection)) => {
                let page = &pages[0];
                let agent = page
                    .state
                    .as_ref()
                    .and_then(|state| state.agent.as_ref())
                    .expect("native agent snapshot");
                assert!(agent.failure.is_none(), "{agent:?}");
                return (page.launch.clone(), selection);
            }
            Err(error) => {
                assert!(
                    error.to_string().contains("Starting agent") && Instant::now() < deadline,
                    "{error:#}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[test]
fn a_native_startup_failure_reaches_the_directory_without_a_conversation_id() {
    use deck_protocol::control::{Command, Reply};
    let state = temporary_folder();
    let root = state.path();
    let file = root.join("host/state.json");
    std::fs::create_dir(root.join("host")).unwrap();
    let saved = serde_json::json!({
        "next_surface": 2,
        "surfaces": [{"id": 1, "kind": "Codex", "directory": root,
            "title": "", "forked_from": "invalid"}]
    });
    std::fs::write(&file, saved.to_string()).unwrap();
    let host = agent_host(root, root);
    let mut link = workbench::local(&host, root);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let Reply::Machine(machine) = link.call(Command::Machine).unwrap() else {
            panic!("expected machine")
        };
        let state = &machine.sessions[0].state;
        if state == "failed" {
            let error = link.call(Command::Screen(SurfaceId(1))).unwrap_err();
            if !error.to_string().contains("Starting agent") {
                assert!(
                    error.to_string().contains("invalid fork source"),
                    "{error:#}"
                );
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "startup failure reported as {state}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert!(saved["surfaces"][0]["agent_session"].is_null());
    park_sessions(&host);
}

#[test]
fn a_failed_test_stops_its_detached_agent() {
    let state = temporary_folder();
    let root = state.path();
    let failed = std::panic::catch_unwind(|| {
        let host = agent_host(root, root);
        let id = open_test_agent(&host, root);
        model_snapshot(&host, root, id);
        panic!("simulate a failed assertion");
    });
    assert_eq!(
        failed.unwrap_err().downcast_ref::<&str>(),
        Some(&"simulate a failed assertion")
    );
    let owner = std::fs::File::options()
        .write(true)
        .open(root.join("host/sessions/1/lock"))
        .unwrap();
    if owner.try_lock().is_err() {
        let host = start_host(root);
        park_sessions(&host);
        panic!("the detached test agent survived");
    }
}

#[test]
fn native_claude_remembers_unsent_choices_and_rejects_custom_agent_commands() {
    use deck_protocol::{control::Command as C, live::Selection};
    let state = tempfile::Builder::new()
        .prefix("agent tabs ")
        .tempdir()
        .unwrap();
    let canonical = dunce::canonicalize(state.path()).unwrap();
    let directory = canonical.as_path();
    let host = agent_host(directory, Path::new(directory.file_name().unwrap()));
    let mut client = connect(&host, directory);
    client.hello();
    for agent in ["claude", "codex"] {
        client.send(&ClientMessage::Open {
            kind: SurfaceKind::Terminal {
                program: Some(agent.into()),
                arguments: vec!["--custom".into()],
            },
            directory: Some(directory.display().to_string()),
        });
        assert!(
            matches!(client.receive(),HostMessage::OpenFailed{message} if message.contains("terminal arguments"))
        );
    }
    let id = open_test_agent(&host, directory);
    let (launch, initial) = model_snapshot(&host, directory, id);
    assert_eq!(initial, None);
    let mut link = workbench::local(&host, directory);
    // The selectors start on what Claude applies, named by the list's alias
    // for it, and never offer "default".
    let (pages, _) = link.conversation(id, None).unwrap();
    let agent = pages[0].state.as_ref().unwrap().agent.as_ref().unwrap();
    assert_eq!(
        agent.selected,
        Selection {
            model: "sonnet".into(),
            effort: Some("high".into()),
        }
    );
    assert!(agent.models.iter().all(|model| model.name != "default"));
    let select = |effort: &str| C::SelectAgentModel {
        surface: id,
        launch: launch.clone(),
        selection: Selection {
            model: "sonnet".into(),
            effort: Some(effort.into()),
        },
    };
    let expected = Some(Selection {
        model: "sonnet".into(),
        effort: Some("high".into()),
    });
    link.call(select("low")).unwrap();
    link.call(select("high")).unwrap();
    assert!(link.call(select("invalid")).is_err());
    assert_eq!(model_snapshot(&host, directory, id).1, expected);
    let check = |resume: bool| {
        let arguments = std::fs::read_to_string(directory.join("claude.args")).unwrap();
        assert!(
            arguments.starts_with(directory.to_str().unwrap()),
            "{arguments}"
        );
        assert_eq!(
            arguments
                .matches("--permission-mode bypassPermissions")
                .count(),
            1
        );
        for instruction in [
            "--input-format stream-json",
            "--output-format stream-json",
            "When other agents need a name for the user, use the Captain.",
            "Omit the title in direct replies.",
            "The Captain explicitly authorizes chat",
            "Always answer questions addressed to you via deck send",
            "Proactively ask another agent",
            "same problem in the same project",
            "Never interrupt unrelated sessions",
        ] {
            assert!(arguments.contains(instruction), "{arguments}");
        }
        let flag = if resume { "--resume" } else { "--session-id" };
        assert!(
            arguments.contains(&format!("{flag} {}", launch.conversation)),
            "{arguments}"
        );
        assert_eq!(arguments.contains("--resume"), resume);
    };
    check(false);
    drop(client);
    drop(link);
    park_sessions(&host);
    drop(host);
    let path = directory.join("host/state.json");
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    std::fs::remove_file(directory.join(format!("host/sessions/{}/unsubmitted", id.0))).unwrap();
    let transcripts = directory.join("claude/projects/test");
    std::fs::create_dir_all(&transcripts).unwrap();
    std::fs::write(
        transcripts.join(format!("{}.jsonl", launch.conversation)),
        "",
    )
    .unwrap();
    saved["surfaces"][0]["kind"] =
        serde_json::json!({"Terminal":{"program":"./claude","arguments":[]}});
    let mut custom = saved["surfaces"][0].clone();
    custom["id"] = saved["next_surface"].clone();
    custom["agent_session"] = serde_json::Value::Null;
    custom["kind"] =
        serde_json::json!({"Terminal":{"program":"codex","arguments":["--sandbox","read-only"]}});
    saved["surfaces"].as_array_mut().unwrap().push(custom);
    saved["next_surface"] = serde_json::json!(saved["next_surface"].as_u64().unwrap() + 1);
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    let restored = agent_host(directory, directory);
    let (resumed, choice) = model_snapshot(&restored, directory, id);
    assert_eq!(choice, expected);
    assert_eq!(resumed.conversation, launch.conversation);
    assert_ne!(resumed.generation, launch.generation);
    assert!(
        workbench::local(&restored, directory)
            .call(select("low"))
            .is_err()
    );
    check(true);
    assert!(!directory.join("codex.args").exists());
    let mut link = workbench::local(&restored, directory);
    for _ in 0..2 {
        link.call(C::Close(id)).unwrap();
        let resume = deck_protocol::archive::Request::Launch {
            key: format!("claude:{}", launch.conversation),
            fork: false,
            directory: None,
        };
        assert_eq!(
            link.call(C::Archive(resume)).unwrap(),
            deck_protocol::control::Reply::Opened(id)
        );
        assert_eq!(model_snapshot(&restored, directory, id).1, expected);
    }
    let unrelated = open_test_agent(&restored, directory);
    assert_eq!(model_snapshot(&restored, directory, unrelated).1, None);
    drop(link);
    park_sessions(&restored);
    drop(restored);

    // An explicit command line must not acquire broader permissions on restart.
    std::fs::remove_file(directory.join("claude.args")).unwrap();
    saved["surfaces"][0]["kind"]["Terminal"]["arguments"] =
        serde_json::json!(["--permission-mode", "plan"]);
    std::fs::write(path, serde_json::to_vec(&saved).unwrap()).unwrap();
    let custom = agent_host(directory, directory);
    park_sessions(&custom);
    assert!(!directory.join("claude.args").exists());
    assert!(!directory.join("codex.args").exists());
    // Nor may a host beside the owner's ask for plan usage by itself.
    let launches = std::fs::read_to_string(directory.join("bin/claude.launches")).unwrap();
    assert!(launches.contains("--resume"), "{launches}");
    assert!(!launches.contains("--no-session-persistence"), "{launches}");
}

/// Exercises the installed app-server. No login, model or shared daemon.
#[cfg(feature = "test-support")]
#[test]
fn two_native_codex_sessions_supply_distinct_thread_ids() {
    let state = temporary_folder();
    let folder = state.path().join("codex");
    std::fs::create_dir(&folder).unwrap();
    let directory = state.path().to_string_lossy().into_owned();
    let project = serde_json::to_string(&directory).unwrap();
    std::fs::write(
        folder.join("config.toml"),
        format!(
            r#"
model_provider = "localtest"
model = "localtest"
[model_providers.localtest]
name = "local"
base_url = "http://127.0.0.1:1/v1"
wire_api = "responses"
[projects.{project}]
trust_level = "trusted"
"#
        ),
    )
    .unwrap();
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    stream.hello();
    for _ in 0..2 {
        stream.send(&ClientMessage::Open {
            kind: SurfaceKind::Codex,
            directory: Some(directory.clone()),
        });
        assert!(matches!(stream.receive(), HostMessage::Opened { .. }));
    }
    let mut link = workbench::local(&host, state.path());
    let mut ids = std::collections::HashSet::new();
    for session in [1, 2, 1] {
        if ids.len() == 2 {
            link.call(deck_protocol::control::Command::RestartSession {
                id: SurfaceId(1),
                message: None,
            })
            .unwrap();
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match link.live(
                SurfaceId(session),
                deck_protocol::live::Action::Read { after: None },
            ) {
                Ok(page) => {
                    uuid::Uuid::parse_str(&page.launch.conversation).unwrap();
                    assert!(ids.insert(page.launch.conversation));
                    break;
                }
                Err(error) => {
                    assert!(
                        Instant::now() < deadline && error.to_string().contains("Starting agent"),
                        "{error:#}"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
    for id in 1..=2 {
        link.call(deck_protocol::control::Command::Close(SurfaceId(id)))
            .unwrap();
    }
}

/// portable-pty starts `./program` from the surface's folder, not the
/// host's, so the host's own check that a program exists must look there.
#[cfg(unix)]
#[test]
fn a_program_given_relative_to_the_surface_s_folder_starts() {
    use std::os::unix::fs::PermissionsExt as _;

    let state = temporary_folder();
    let project = temporary_folder();
    let script = project.path().join("run.sh");
    std::fs::write(&script, "#!/bin/sh\nsleep 60\n").expect("the script can be written");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("the script can be made executable");
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    stream.hello();
    stream.send(&ClientMessage::Open {
        kind: SurfaceKind::Terminal {
            program: Some("./run.sh".to_owned()),
            arguments: Vec::new(),
        },
        directory: Some(project.path().to_string_lossy().into_owned()),
    });
    loop {
        match stream.receive() {
            HostMessage::Opened { .. } => break,
            HostMessage::OpenFailed { message } => panic!("the host could not open it: {message}"),
            _ => {}
        }
    }
}

#[test]
fn a_surface_outlives_its_client_and_greets_the_next_one() {
    let state = temporary_folder();
    let host = start_host(state.path());
    let surface = {
        let mut first = connect(&host, state.path());
        first.hello();
        open_terminal(&mut first, state.path())
    };
    let mut second = connect(&host, state.path());
    let surfaces = second.hello();
    assert!(surfaces.iter().any(|info| info.id == surface));
    second.send(&ClientMessage::Attach { surface });
    wait_for_text(&mut second, surface, "deck-probe-marker");
    park_sessions(&host);
}

// Killing the host deliberately leaves terminals running. A Windows shell
// can hold the temporary folder open and keep the test runner waiting.
fn park_sessions(host: &Host) {
    shutdown_sessions(host, false).expect("park sessions");
}

fn shutdown_sessions(host: &Host, force: bool) -> anyhow::Result<()> {
    use deck_protocol::control::{Command, Link, Reply, Shutdown};
    let identity = Identity::load_or_create_at(&host.state.join("identity.key"))?;
    let key = secure::key_to_hex(identity.public_key());
    let mut control = Link::connect(host.address.parse()?, &key, &identity)?;
    let Reply::Shutdown(request) = control.call(Command::Shutdown(Shutdown::Begin))? else {
        anyhow::bail!("expected a shutdown ticket")
    };
    control.call(Command::Shutdown(Shutdown::Stop {
        ticket: request.ticket,
        force,
    }))?;
    Ok(())
}

#[test]
#[cfg(feature = "test-support")]
fn planned_shutdown_does_not_generate_a_crash_report() {
    for planned in [true, false] {
        let state = temporary_folder();
        let root = state.path();
        let finished = root.join("monitor-finished");
        let mut command = server_command(root, root, None);
        command
            .env_remove("DECK_TEST_REPORTS")
            .env("DECK_TEST_MONITOR_FINISHED", &finished);
        let mut host = launch(command, root);
        if planned {
            park_sessions(&host);
        } else {
            host.child.kill().unwrap();
        }
        let deadline = Instant::now() + TIMEOUT;
        while host.child.try_wait().unwrap().is_none() || !finished.exists() {
            assert!(Instant::now() < deadline, "host or monitor still running");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(host.child.try_wait().unwrap().unwrap().success(), planned);
        let mut reports = std::fs::read_dir(root.join("crashes")).unwrap();
        if !planned {
            let report = reports.next().unwrap().unwrap();
            assert!(
                std::fs::read_to_string(report.path())
                    .unwrap()
                    .starts_with("Unexpected exit")
            );
        }
        assert!(reports.next().is_none());
    }
}

/// Reproduce the version 1 host handshake against a detached session.
fn offer_terminal_protocol(root: &Path, id: SurfaceId) -> anyhow::Result<u32> {
    let folder = root.join("host/sessions").join(id.0.to_string());
    let port = std::fs::read_to_string(folder.join("port"))?;
    let identity = Identity::load_or_create_at(&root.join("identity.key"))?;
    let mut socket = TcpStream::connect_timeout(&format!("127.0.0.1:{port}").parse()?, TIMEOUT)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    let (session, handshake) = secure::initiate(&mut socket, &identity)?;
    assert_eq!(handshake.remote_key, identity.public_key());
    let (mut reader, mut writer) = session.split(socket.try_clone()?, socket);
    writer.write_frame(&(1_u32, id))?;
    let (version, running) = reader.read_frame::<(u32, bool)>()?.expect("version reply");
    assert!(running);
    if version == 1 {
        assert!(matches!(
            reader.read_frame::<Result<String, String>>()?,
            Some(Ok(_))
        ));
    }
    Ok(version)
}

fn open_test_agent(host: &Host, root: &Path) -> SurfaceId {
    let mut client = connect(host, root);
    client.hello();
    client.send(&ClientMessage::Open {
        kind: SurfaceKind::Terminal {
            program: Some("./claude".into()),
            arguments: vec![],
        },
        directory: Some(root.display().to_string()),
    });
    let HostMessage::Opened { surface } = client.receive() else {
        panic!("failed to open fixture")
    };
    assert_eq!(surface.kind, SurfaceKind::Claude);
    surface.id
}

#[test]
fn everyone_reaches_the_agent_inbox_once_and_never_notifies_later_tabs() {
    use deck_protocol::control::{Command as C, Reply};
    let state = temporary_folder();
    let root = state.path();
    let host = agent_host(root, root);
    let id = open_test_agent(&host, root);
    let mut link = workbench::local(&host, root);
    let text = "@everyone, please check the guide. @everyone".to_owned();
    let Reply::Messages(sent) = link
        .call(C::Send {
            session: None,
            to: "#global".into(),
            text: text.clone(),
        })
        .unwrap()
    else {
        panic!("missing sent message");
    };
    assert_eq!(sent[0].text, text);
    assert_eq!(sent[0].broadcast.len(), 1);
    let later = open_test_agent(&host, root);
    let mut unread = |surface| {
        let Reply::Messages(items) = link
            .call(C::Inbox {
                session: Some(surface),
                unread: true,
                all: false,
                after: None,
            })
            .unwrap()
        else {
            panic!("missing inbox");
        };
        items
    };
    assert_eq!(unread(id), sent);
    assert_eq!(unread(later), Vec::new());
    shutdown_sessions(&host, true).unwrap();
}

#[test]
fn restart_preserves_conversation_and_once_only_inbox_across_a_host_crash() {
    use deck_protocol::control::{Command as C, Reply};
    let state = temporary_folder();
    let root = state.path();
    let host = agent_host(root, root);
    let id = open_test_agent(&host, root);
    model_snapshot(&host, root, id);
    let conversation = || {
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("host/state.json")).unwrap()).unwrap();
        saved["surfaces"][0]["agent_session"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let native = conversation();
    std::fs::remove_file(root.join(format!("host/sessions/{}/unsubmitted", id.0))).unwrap();
    let transcripts = root.join("claude/projects/test");
    std::fs::create_dir_all(&transcripts).unwrap();
    std::fs::write(transcripts.join(format!("{native}.jsonl")), "").unwrap();
    let mut link = workbench::local(&host, root);
    link.call(C::RestartSession {
        id,
        message: Some("continue this test".into()),
    })
    .unwrap();
    assert_eq!(conversation(), native);
    let (launch, _) = model_snapshot(&host, root, id);
    let inbox = || C::Inbox {
        session: Some(id),
        unread: true,
        all: false,
        after: None,
    };
    let Reply::Messages(items) = link.call(inbox()).unwrap() else {
        panic!("inbox")
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].text, "continue this test");
    let ticket = root.join(format!("host/restart-{}.json", id.0));
    assert!(ticket.exists());
    assert!(
        link.call(C::Acknowledge {
            session: Some(id),
            ids: vec![items[0].id(), "unknown".into()],
        })
        .is_err()
    );
    assert!(ticket.exists());
    link.call(C::Acknowledge {
        session: Some(id),
        ids: vec![items[0].id()],
    })
    .unwrap();
    assert!(!ticket.exists());
    use deck_protocol::live::{Action, AgentAction};
    link.live(
        id,
        Action::Control {
            launch,
            revision: 0,
            command: AgentAction::Send {
                text: "hold".into(),
                selection: None,
            },
        },
    )
    .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while link.directory().unwrap().local.sessions[0].state != "working" {
        let page = link.live(id, Action::Read { after: None }).unwrap();
        let status = page.state.unwrap().agent.unwrap();
        assert!(
            status.failure.is_none() && Instant::now() < deadline,
            "{status:?} {:?}",
            page.entries
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(link);
    drop(host);
    let owner = || {
        std::fs::read(
            root.join("host/sessions")
                .join(id.0.to_string())
                .join("generation"),
        )
        .unwrap()
    };
    let original = owner();
    assert_ne!(offer_terminal_protocol(root, id).unwrap(), 1);
    std::fs::remove_file(transcripts.join(format!("{native}.jsonl"))).unwrap();
    let host = start_host(root);
    let mut link = workbench::local(&host, root);
    assert_eq!(link.call(inbox()).unwrap(), Reply::Messages(vec![]));
    assert_eq!(link.directory().unwrap().local.sessions[0].state, "working");
    assert!(link.call(C::RestartSession { id, message: None }).is_err());
    assert_eq!(owner(), original);
    assert_eq!(link.directory().unwrap().local.sessions[0].state, "working");
    link.call(C::Close(id)).unwrap();
    park_sessions(&host);
}

#[test]
fn live_terminal_survives_host_death_and_restarts_in_its_own_tab() {
    use deck_protocol::control::{Command, Reply};
    let state = temporary_folder();
    let root = state.path();
    let work = temporary_folder();
    let (id, other) = {
        let host = start_host(root);
        let mut client = connect(&host, root);
        client.hello();
        let id = open_terminal(&mut client, work.path());
        client.send(&ClientMessage::Attach { surface: id });
        wait_for_text(&mut client, id, "deck-probe-marker");
        // A later session process must never inherit the first PTY's
        // connection and keep it open after the host is killed.
        let mut second = connect(&host, root);
        second.hello();
        let other = open_terminal(&mut second, work.path());
        second.send(&ClientMessage::Attach { surface: other });
        wait_for_text(&mut second, other, "deck-probe-marker");
        (id, other)
    };
    let generation = |surface: SurfaceId| {
        let file = root.join("host/sessions").join(surface.0.to_string());
        std::fs::read_to_string(file.join("generation")).unwrap()
    };
    let original = generation(id);
    let untouched = generation(other);
    assert_eq!(offer_terminal_protocol(root, id).unwrap(), 1);
    let host = start_host(root);
    let mut client = connect(&host, root);
    let sessions = client.hello();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|s| s.running));
    assert_eq!(sessions[0].id, id);
    client.send(&ClientMessage::Attach { surface: id });
    wait_for_text(&mut client, id, "deck-probe-marker");
    assert_eq!(generation(id), original);
    assert_eq!(generation(other), untouched);
    let mut control = workbench::local(&host, root);
    assert!(
        control
            .call(Command::RestartSession {
                id,
                message: Some("invalid".into())
            })
            .is_err()
    );
    assert_eq!(generation(id), original);
    assert_eq!(
        control
            .call(Command::RestartSession { id, message: None })
            .unwrap(),
        Reply::Done
    );
    assert_ne!(generation(id), original);
    assert_eq!(generation(other), untouched);
    // The old viewer can have input in flight when someone else
    // restarts this tab. It has not received the Opened event yet.
    let input = |client: &mut Peer| {
        type_keys(client, id, "x");
        client.send(&ClientMessage::Paste {
            surface: id,
            text: "command".into(),
        });
        client.send(&ClientMessage::ListSurfaces);
        let deadline = Instant::now() + TIMEOUT;
        let mut errors = Vec::new();
        loop {
            assert!(Instant::now() < deadline);
            match client.receive() {
                HostMessage::Error { message } => errors.push(message),
                HostMessage::Surfaces { .. } => return errors,
                _ => {}
            }
        }
    };
    let previous = input(&mut client);
    client.send(&ClientMessage::Attach { surface: id });
    let current = input(&mut client);
    let mut next = connect(&host, root);
    assert_eq!(next.hello()[0].id, id);
    next.send(&ClientMessage::Attach { surface: id });
    wait_for_text(&mut next, id, "deck-probe-marker");
    next.send(&ClientMessage::Attach { surface: other });
    wait_for_text(&mut next, other, "deck-probe-marker");
    park_sessions(&host);
    assert_eq!(previous.len(), 2, "{previous:?}");
    assert!(previous[0].contains("key"));
    assert!(previous[1].contains("paste"));
    assert!(current.is_empty(), "{current:?}");
}

#[test]
fn a_restored_terminal_s_replay_is_reachable_by_scrolling_up() {
    let state = temporary_folder();
    let work = temporary_folder();
    let surface = {
        let host = start_host(state.path());
        let mut stream = connect(&host, state.path());
        stream.hello();
        let id = open_terminal(&mut stream, work.path());
        park_sessions(&host);
        id
    };
    // More lines than any screen: on Windows the replay goes straight into
    // the scrollback (ConPTY repaints the screen), elsewhere its top scrolls
    // up into it. Either way scrolling must reach its first line.
    let output = state
        .path()
        .join("host")
        .join("output")
        .join(format!("{}.txt", surface.0));
    std::fs::create_dir_all(output.parent().expect("the path has a folder"))
        .expect("the output folder can be made");
    let lines: Vec<String> = (1..=200).map(|line| format!("line-{line:03}")).collect();
    std::fs::write(&output, lines.join("\n") + "\n").expect("output can be written");

    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    stream.hello();
    stream.send(&ClientMessage::Attach { surface });
    // The live screen first, then far past the top of the scrollback.
    wait_for_text(&mut stream, surface, "deck-probe-marker");
    stream.send(&ClientMessage::Scroll {
        surface,
        lines: 10_000,
    });
    wait_for_text(&mut stream, surface, "line-001");
    // Back to the live screen.
    stream.send(&ClientMessage::ScrollToBottom { surface });
    wait_for_text(&mut stream, surface, "deck-probe-marker");
    park_sessions(&host);
}

#[test]
fn a_restarted_host_brings_back_its_surfaces_in_their_folders_with_their_output() {
    let state = temporary_folder();
    let work = temporary_folder();
    let first_surface = {
        let host = start_host(state.path());
        let mut stream = connect(&host, state.path());
        stream.hello();
        let id = open_terminal(&mut stream, work.path());
        // Simulate a reboot where the PTY itself no longer exists.
        park_sessions(&host);
        id
    };
    // The output a running host saves every few seconds, written here so the
    // test need not wait for it.
    let output = state
        .path()
        .join("host")
        .join("output")
        .join(format!("{}.txt", first_surface.0));
    std::fs::create_dir_all(output.parent().expect("the path has a folder"))
        .expect("the output folder can be made");
    std::fs::write(&output, "output from before the restart").expect("output can be written");

    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    let surfaces = stream.hello();
    let restored = surfaces
        .iter()
        .find(|info| info.id == first_surface)
        .expect("the surface came back with its id");
    assert_eq!(Path::new(&restored.directory), work.path());
    stream.send(&ClientMessage::Attach {
        surface: first_surface,
    });
    if cfg!(windows) {
        // ConPTY repaints the whole screen, so the host keeps replayed output
        // in the scrollback there, out of the grid; what the host saves next
        // shows it was replayed and kept.
        wait_for_saved_replay(&output, "output from before the restart");
    } else {
        wait_for_text(&mut stream, first_surface, "output from before the restart");
    }

    // Ids are never reused, so a saved layout cannot attach to a newcomer.
    let second_surface = open_terminal(&mut stream, work.path());
    assert!(second_surface > first_surface);
    park_sessions(&host);
}

/// Waits until the host has saved the surface's output again with `text`
/// replayed and a restart marker after it.
fn wait_for_saved_replay(output: &Path, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let saved = std::fs::read_to_string(output).unwrap_or_default();
        if saved
            .split_once(text)
            .is_some_and(|(_, after)| after.contains("[restored after a restart]"))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the host never saved the replayed output: {saved:?}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_closed_surface_does_not_come_back() {
    let state = temporary_folder();
    {
        let host = start_host(state.path());
        let mut stream = connect(&host, state.path());
        stream.hello();
        let surface = open_terminal(&mut stream, state.path());
        let mut observer = connect(&host, state.path());
        assert_eq!(observer.hello()[0].id, surface);
        stream.send(&ClientMessage::Close { surface });
        loop {
            if let HostMessage::Closed { surface: closed } = stream.receive()
                && closed == surface
            {
                break;
            }
        }
        assert_eq!(observer.receive(), HostMessage::Closed { surface });
        assert_eq!(connect(&host, state.path()).hello(), Vec::new());
    }
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    assert_eq!(stream.hello(), Vec::new());
}

#[test]
fn a_client_with_another_protocol_version_is_refused() {
    let state = temporary_folder();
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    match stream.say_hello(PROTOCOL_VERSION + 1) {
        HostMessage::Refused { reason } => assert!(reason.contains("protocol")),
        other => panic!("expected Refused, got {other:?}"),
    }
    let HostMessage::Refused { reason } = connect(&host, state.path()).say_hello(27) else {
        panic!("a client without saved agent models was accepted");
    };
    assert!(reason.contains("client speaks 27"));
    let HostMessage::Refused { reason } = connect(&host, state.path()).say_hello(26) else {
        panic!("a client without guarded editor dictation was accepted");
    };
    assert!(reason.contains("client speaks 26"));
    let HostMessage::Refused { reason } = connect(&host, state.path()).say_hello(8) else {
        panic!("a client without explicit tab closure was accepted");
    };
    assert!(
        reason.contains("client speaks 8")
            && reason.contains(&format!("host speaks protocol {PROTOCOL_VERSION}")),
        "{reason}"
    );
}

/// Runs `deck-host <arguments>` on the host's machine, as the owner would.
fn host_command(state: &Path, arguments: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_deck-host"))
        .args(arguments)
        .env("DECK_STATE_DIR", state)
        .output()
        .expect("the host binary runs")
}

#[test]
fn an_unknown_machine_must_be_approved_on_the_host_s_machine() {
    let state = temporary_folder();
    let other_machine = temporary_folder();
    let other_identity = other_machine.path().join("identity.key");
    let host = start_host(state.path());

    let code = match connect_as(&host, &other_identity).say_hello(PROTOCOL_VERSION) {
        HostMessage::PairingRequired { code } => code,
        other => panic!("expected PairingRequired, got {other:?}"),
    };
    // Asking again while showing it keeps the code, so the person
    // compares one.
    match connect_as(&host, &other_identity).say_hello_showing(PROTOCOL_VERSION, Some(&code)) {
        HostMessage::PairingRequired { code: again } => assert_eq!(again, code),
        other => panic!("expected PairingRequired, got {other:?}"),
    }

    let listing = host_command(state.path(), &["pairing", &host.address]);
    assert!(String::from_utf8_lossy(&listing.stdout).contains(&code));
    let approval = host_command(state.path(), &["approve", &code, &host.address]);
    assert!(
        approval.status.success(),
        "{}",
        String::from_utf8_lossy(&approval.stderr)
    );

    let mut paired = connect_as(&host, &other_identity);
    assert_eq!(paired.hello(), Vec::new());
    // A paired machine cannot let others in.
    paired.send(&ClientMessage::ApprovePairing {
        code: "123456".to_owned(),
    });
    match paired.receive() {
        HostMessage::Error { message } => assert!(message.contains("own machine")),
        other => panic!("expected Error, got {other:?}"),
    }
    // Nor unpair anyone, itself included, or see who is paired.
    for request in [
        ClientMessage::Unpair {
            machine: "test machine".to_owned(),
        },
        ClientMessage::ListPairings,
    ] {
        paired.send(&request);
        match paired.receive() {
            HostMessage::Error { message } => assert!(message.contains("own machine")),
            other => panic!("expected Error for {request:?}, got {other:?}"),
        }
    }
}

#[test]
fn unpairing_a_machine_ends_its_connection_and_it_must_pair_again() {
    let state = temporary_folder();
    let other_machine = temporary_folder();
    let other_identity = other_machine.path().join("identity.key");
    let host = start_host(state.path());
    let code = match connect_as(&host, &other_identity).say_hello(PROTOCOL_VERSION) {
        HostMessage::PairingRequired { code } => code,
        other => panic!("expected PairingRequired, got {other:?}"),
    };
    let approval = host_command(state.path(), &["approve", &code, &host.address]);
    assert!(approval.status.success());
    let listing =
        String::from_utf8_lossy(&host_command(state.path(), &["pairing", &host.address]).stdout)
            .into_owned();
    assert!(listing.contains("paired (deck-host unpair"), "{listing}");
    assert!(listing.contains("test machine"), "{listing}");

    let mut connected = connect_as(&host, &other_identity);
    assert_eq!(connected.hello(), Vec::new());
    let unpaired = host_command(state.path(), &["unpair", "test machine", &host.address]);
    assert!(
        unpaired.status.success(),
        "{}",
        String::from_utf8_lossy(&unpaired.stderr)
    );
    // Ended by the host at once, not left open until it next connects:
    // the read ends well before the read timeout would.
    let started = Instant::now();
    let read = connected.reader.read_frame::<HostMessage>();
    assert!(
        matches!(read, Ok(None) | Err(_)) && started.elapsed() < TIMEOUT / 2,
        "{read:?} after {:?}",
        started.elapsed()
    );
    match connect_as(&host, &other_identity).say_hello(PROTOCOL_VERSION) {
        HostMessage::PairingRequired { .. } => {}
        other => panic!("expected PairingRequired, got {other:?}"),
    }
}

#[test]
fn a_second_host_on_one_state_folder_refuses_to_start() {
    let state = temporary_folder();
    let directory = temporary_folder();
    let first = start_host(state.path());
    // A saved surface, which a second host would start a copy of.
    let mut client = connect(&first, state.path());
    assert_eq!(client.hello(), Vec::new());
    open_terminal(&mut client, directory.path());
    let mut second = Command::new(env!("CARGO_BIN_EXE_deck-host"))
        .arg("127.0.0.1:0")
        .env("DECK_STATE_DIR", state.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the host binary starts");
    // Bounded, so a second host that runs instead of refusing fails the
    // test rather than hanging it.
    let started = Instant::now();
    let status = loop {
        if let Some(status) = second.try_wait().expect("the second host can be waited on") {
            break status;
        }
        if started.elapsed() > TIMEOUT {
            let _killed = second.kill().is_ok();
            panic!("a second host on one state folder kept running");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let output = second.wait_with_output().expect("the output can be read");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!status.success());
    assert!(
        stderr.contains("another deck-host is already running"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("(process {})", first.child.id())),
        "{stderr}"
    );
    // It refused before listening, so it restored nothing.
    assert!(output.stdout.is_empty(), "{:?}", output.stdout);
    park_sessions(&first);
}

#[test]
fn a_killed_host_leaves_its_state_folder_to_the_next() {
    let state = temporary_folder();
    // Killed, not asked to stop, as a crash ends it: the lock goes with the
    // process.
    drop(start_host(state.path()));
    let next = start_host(state.path());
    assert_eq!(connect(&next, state.path()).hello(), Vec::new());
}

#[test]
fn a_wrong_code_pairs_nobody() {
    let state = temporary_folder();
    let other_machine = temporary_folder();
    let host = start_host(state.path());
    let other_identity = other_machine.path().join("identity.key");
    let code = match connect_as(&host, &other_identity).say_hello(PROTOCOL_VERSION) {
        HostMessage::PairingRequired { code } => code,
        other => panic!("expected PairingRequired, got {other:?}"),
    };
    let wrong = if code == "000000" { "000001" } else { "000000" };
    let approval = host_command(state.path(), &["approve", wrong, &host.address]);
    assert!(!approval.status.success());
    assert!(matches!(
        connect_as(&host, &other_identity).say_hello(PROTOCOL_VERSION),
        HostMessage::PairingRequired { .. }
    ));
}

#[test]
fn an_unpaired_machine_gets_nothing_but_its_code() {
    let state = temporary_folder();
    let other_machine = temporary_folder();
    let host = start_host(state.path());
    {
        let mut local = connect(&host, state.path());
        local.hello();
        open_terminal(&mut local, state.path());
    }
    let mut stranger = connect_as(&host, &other_machine.path().join("identity.key"));
    // Requests sent straight after hello, before any answer.
    stranger.send(&ClientMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        machine: "stranger".to_owned(),
        shown_code: None,
    });
    stranger.send(&ClientMessage::ListPairingRequests);
    stranger.send(&ClientMessage::Open {
        kind: SurfaceKind::Neovim,
        directory: None,
    });
    assert!(matches!(
        stranger.receive(),
        HostMessage::PairingRequired { .. }
    ));
    // Then the connection ends: no surface list, no grids, no answers.
    assert!(matches!(
        stranger.reader.read_frame::<HostMessage>(),
        Ok(None) | Err(_)
    ));
    let mut local = connect(&host, state.path());
    assert_eq!(local.hello().len(), 1, "the stranger's Open was not run");
    park_sessions(&host);
}

#[test]
fn only_a_paired_machine_learns_which_build_a_host_takes_or_sends_one() {
    use deck_protocol::release::{Delivery, Exchange, INTEL_MAC, Release, WINDOWS};
    let state = temporary_folder();
    let keys = temporary_folder();
    let load = |name: &str| Identity::load_or_create_at(&keys.path().join(name)).unwrap();
    let (main, stranger) = (load("main"), load("stranger"));
    std::fs::create_dir(state.path().join("host")).unwrap();
    std::fs::write(
        state.path().join("host/peers.json"),
        serde_json::json!([{"key": secure::key_to_hex(main.public_key()), "machine": "main"}])
            .to_string(),
    )
    .unwrap();
    std::fs::write(
        state.path().join("install.json"),
        serde_json::json!({"bin": "bin", "package": WINDOWS}).to_string(),
    )
    .unwrap();
    let host = start_host(state.path());
    let own = Identity::load_or_create_at(&state.path().join("identity.key")).unwrap();
    let key = secure::key_to_hex(own.public_key());
    let open =
        |identity| Exchange::open(host.address.parse().unwrap(), &key, identity, TIMEOUT).unwrap();
    assert!(open(&stranger).describe().is_err());
    let (package, _) = open(&main).describe().unwrap();
    assert_eq!(package.as_deref(), Some(WINDOWS));

    let delivery = Delivery {
        operation: "00000000-0000-4000-8000-000000000000".into(),
        release: Release {
            target: INTEL_MAC.into(),
            revision: "a".repeat(40),
        },
        files: Vec::new(),
    };
    let send = |identity| {
        let error = open(identity)
            .deliver(state.path(), delivery.clone(), |chunk| Ok(chunk.to_vec()))
            .unwrap_err();
        format!("{error:#}")
    };
    assert!(send(&main).contains("needs a"));
    assert!(!send(&stranger).contains("needs a"));
    assert!(!state.path().join("updates").exists());
}

#[test]
fn a_stranger_s_oversized_hello_sets_aside_nothing() {
    let state = temporary_folder();
    let other_machine = temporary_folder();
    let host = start_host(state.path());
    let mut stranger = connect_as(&host, &other_machine.path().join("identity.key"));
    // A Hello padded far past what a machine name needs. The host may close
    // the connection before taking all of it, failing the write.
    let _sent = stranger
        .writer
        .write_frame(&ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            machine: "x".repeat(64 * 1024),
            shown_code: None,
        })
        .is_ok();
    assert!(matches!(
        stranger.reader.read_frame::<HostMessage>(),
        Ok(None) | Err(_)
    ));
}

#[test]
fn a_client_from_before_encryption_is_told_why_it_was_refused() {
    use std::io::{Read as _, Write as _};

    let state = temporary_folder();
    let host = start_host(state.path());
    let mut stream = TcpStream::connect(&host.address).expect("the host accepts");
    stream
        .set_read_timeout(Some(TIMEOUT))
        .expect("a read timeout can be set");
    // A protocol 5 Hello as that version framed it: a little-endian u32
    // length, then postcard (variant 0, version 5).
    stream
        .write_all(&[2, 0, 0, 0, 0, 5])
        .expect("the host takes the hello");
    let mut length = [0_u8; 4];
    stream
        .read_exact(&mut length)
        .expect("the host answers in plain frames");
    let mut frame = vec![0_u8; u32::from_le_bytes(length) as usize];
    stream
        .read_exact(&mut frame)
        .expect("the whole answer arrives");
    // Refused is variant 1, then the reason as a length and its text.
    assert_eq!(frame[0], 1);
    let reason = String::from_utf8_lossy(&frame[2..]);
    assert!(
        reason.contains(&format!("protocol {PROTOCOL_VERSION}")) && reason.contains("speaks 5"),
        "{reason}"
    );
}

/// `deck-host list` and `deck-host screen` show, as text, the surfaces and
/// what a client attached to one would see, for checking machines agree.
#[test]
fn list_and_screen_print_the_surfaces_and_a_screen_as_text() {
    let state = temporary_folder();
    let host = start_host(state.path());
    let mut stream = connect(&host, state.path());
    stream.hello();
    let surface = open_terminal(&mut stream, state.path());
    stream.send(&ClientMessage::Attach { surface });
    wait_for_text(&mut stream, surface, "deck-probe-marker");

    let listing = host_command(state.path(), &["list", &host.address]);
    assert!(listing.status.success(), "{listing:?}");
    let listing = String::from_utf8_lossy(&listing.stdout);
    let fields: Vec<&str> = listing.trim_end().split('\t').collect();
    let (program, _) = marker_program();
    assert_eq!(fields[0], surface.0.to_string(), "{listing}");
    assert_eq!(fields[1], format!("terminal:{program}"), "{listing}");
    assert_eq!(fields[2], "running", "{listing}");
    assert_eq!(fields[4], state.path().to_string_lossy(), "{listing}");

    let screen = host_command(
        state.path(),
        &["screen", &surface.0.to_string(), &host.address],
    );
    assert!(screen.status.success(), "{screen:?}");
    assert!(
        String::from_utf8_lossy(&screen.stdout)
            .lines()
            .any(|line| line == "deck-probe-marker"),
        "{screen:?}"
    );

    let missing = host_command(state.path(), &["screen", "999", &host.address]);
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("there is no surface 999"),
        "{missing:?}"
    );
    park_sessions(&host);
}

/// Only the host's own machine may inspect its surfaces this way, even a
/// paired one: it sees them through its own client.
#[test]
fn list_and_screen_are_refused_to_a_paired_machine() {
    let state = temporary_folder();
    let other_machine = temporary_folder();
    let other_identity = other_machine.path().join("identity.key");
    let host = start_host(state.path());
    let code = match connect_as(&host, &other_identity).say_hello(PROTOCOL_VERSION) {
        HostMessage::PairingRequired { code } => code,
        other => panic!("expected PairingRequired, got {other:?}"),
    };
    let approval = host_command(state.path(), &["approve", &code, &host.address]);
    assert!(approval.status.success(), "{approval:?}");
    let mut paired = connect_as(&host, &other_identity);
    paired.hello();
    for request in [
        ClientMessage::ListSurfaces,
        ClientMessage::SurfaceScreen {
            surface: SurfaceId(1),
        },
    ] {
        paired.send(&request);
        match paired.receive() {
            HostMessage::Error { message } => {
                assert!(message.contains("host's own machine"), "{message}");
            }
            other => panic!("expected Error for {request:?}, got {other:?}"),
        }
    }
}

#[test]
fn pairing_commands_from_another_state_folder_say_why_they_fail() {
    let state = temporary_folder();
    let elsewhere = temporary_folder();
    let host = start_host(state.path());
    let listing = host_command(elsewhere.path(), &["pairing", &host.address]);
    assert!(!listing.status.success());
    assert!(
        String::from_utf8_lossy(&listing.stderr).contains("not this state folder's host"),
        "{}",
        String::from_utf8_lossy(&listing.stderr)
    );
}

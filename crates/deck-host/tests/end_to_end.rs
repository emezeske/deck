//! Drives the real host binary over TCP, as a client would. Every host here
//! keeps its state in a temporary folder (`DECK_STATE_DIR`), never the real
//! one.

use std::io::{BufRead as _, BufReader};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use deck_protocol::{
    ClientMessage, HostMessage, PROTOCOL_VERSION, SurfaceId, SurfaceKind, read_frame, write_frame,
};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(15);

/// The host process, killed when the test ends, also on failure.
struct Host {
    child: Child,
    address: String,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _killed = self.child.kill().is_err();
        let _reaped = self.child.wait().is_err();
    }
}

fn start_host(state: &Path) -> Host {
    let mut child = Command::new(env!("CARGO_BIN_EXE_deck-host"))
        .arg("127.0.0.1:0")
        .env("DECK_STATE_DIR", state)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the host binary starts");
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

fn connect(host: &Host) -> TcpStream {
    let stream = TcpStream::connect(&host.address).expect("the host accepts");
    stream
        .set_read_timeout(Some(TIMEOUT))
        .expect("a read timeout can be set");
    stream
}

fn receive(stream: &mut TcpStream) -> HostMessage {
    read_frame(stream)
        .expect("a frame arrives before the timeout")
        .expect("the host keeps the connection open")
}

fn hello(stream: &mut TcpStream) -> Vec<deck_protocol::SurfaceInfo> {
    write_frame(
        stream,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .expect("the host accepts a message");
    match receive(stream) {
        HostMessage::Welcome { surfaces, .. } => surfaces,
        other => panic!("expected Welcome, got {other:?}"),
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

fn open_terminal(stream: &mut TcpStream, directory: &Path) -> SurfaceId {
    let (program, arguments) = marker_program();
    write_frame(
        stream,
        &ClientMessage::Open {
            kind: SurfaceKind::Terminal {
                program: Some(program),
                arguments,
            },
            directory: directory.to_string_lossy().into_owned(),
        },
    )
    .expect("the host accepts a message");
    loop {
        match receive(stream) {
            HostMessage::Opened { surface } => return surface.id,
            HostMessage::Error { message } => panic!("the host could not open it: {message}"),
            _ => {}
        }
    }
}

fn wait_for_text(stream: &mut TcpStream, surface: SurfaceId, needle: &str) {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if let HostMessage::Grid {
            surface: id, grid, ..
        } = receive(stream)
            && id == surface
        {
            let text: String = grid.cells.iter().map(|cell| cell.text).collect();
            if text.contains(needle) {
                return;
            }
        }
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
    let mut stream = connect(&host);
    assert_eq!(hello(&mut stream), Vec::new());
    let surface = open_terminal(&mut stream, state.path());
    write_frame(&mut stream, &ClientMessage::Attach { surface })
        .expect("the host accepts a message");
    wait_for_text(&mut stream, surface, "deck-probe-marker");
}

#[test]
fn a_surface_outlives_its_client_and_greets_the_next_one() {
    let state = temporary_folder();
    let host = start_host(state.path());
    let surface = {
        let mut first = connect(&host);
        hello(&mut first);
        open_terminal(&mut first, state.path())
    };
    let mut second = connect(&host);
    let surfaces = hello(&mut second);
    assert!(surfaces.iter().any(|info| info.id == surface));
    write_frame(&mut second, &ClientMessage::Attach { surface })
        .expect("the host accepts a message");
    wait_for_text(&mut second, surface, "deck-probe-marker");
}

#[test]
fn a_restarted_host_brings_back_its_surfaces_in_their_folders_with_their_output() {
    let state = temporary_folder();
    let work = temporary_folder();
    let first_surface = {
        let host = start_host(state.path());
        let mut stream = connect(&host);
        hello(&mut stream);
        open_terminal(&mut stream, work.path())
        // The host is killed here, as a crash or a reboot would end it.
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
    let mut stream = connect(&host);
    let surfaces = hello(&mut stream);
    let restored = surfaces
        .iter()
        .find(|info| info.id == first_surface)
        .expect("the surface came back with its id");
    assert_eq!(Path::new(&restored.directory), work.path());
    write_frame(
        &mut stream,
        &ClientMessage::Attach {
            surface: first_surface,
        },
    )
    .expect("the host accepts a message");
    wait_for_text(&mut stream, first_surface, "output from before the restart");

    // Ids are never reused, so a saved layout cannot attach to a newcomer.
    let second_surface = open_terminal(&mut stream, work.path());
    assert!(second_surface > first_surface);
}

#[test]
fn a_closed_surface_does_not_come_back() {
    let state = temporary_folder();
    {
        let host = start_host(state.path());
        let mut stream = connect(&host);
        hello(&mut stream);
        let surface = open_terminal(&mut stream, state.path());
        write_frame(&mut stream, &ClientMessage::Close { surface })
            .expect("the host accepts a message");
        loop {
            if let HostMessage::Closed { surface: closed } = receive(&mut stream)
                && closed == surface
            {
                break;
            }
        }
    }
    let host = start_host(state.path());
    let mut stream = connect(&host);
    assert_eq!(hello(&mut stream), Vec::new());
}

#[test]
fn a_client_with_another_protocol_version_is_refused() {
    let state = temporary_folder();
    let host = start_host(state.path());
    let mut stream = connect(&host);
    write_frame(
        &mut stream,
        &ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION + 1,
        },
    )
    .expect("the host accepts a message");
    match receive(&mut stream) {
        HostMessage::Refused { reason } => assert!(reason.contains("protocol")),
        other => panic!("expected Refused, got {other:?}"),
    }
}

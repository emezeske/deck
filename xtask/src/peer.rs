//! Manual acceptance check on a live fleet. Both clients identify the test
//! shell by its exact launch arguments, never a tab number or a title.

use std::net::TcpStream;
use std::time::{Duration, Instant};

use deck_protocol::{ClientMessage, HostMessage, PROTOCOL_VERSION, SurfaceKind, paths, secure};

use crate::{CommandResult, Outcome, UsageError};

pub(crate) fn run(arguments: &[String]) -> CommandResult {
    check(arguments).map_err(|error| UsageError(format!("checking peer: {error:#}")))?;
    Ok(Outcome::Passed)
}

fn check(arguments: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let [address, fingerprint, action @ ..] = arguments else {
        return Err("expected an address and host fingerprint".into());
    };
    let timeout = Duration::from_secs(30);
    let mut stream = TcpStream::connect_timeout(&address.parse()?, timeout)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let identity = secure::Identity::load_or_create()?;
    let (session, handshake) = secure::initiate(&mut stream, &identity)?;
    if secure::fingerprint(&handshake.remote_key) != *fingerprint {
        return Err("unexpected host key".into());
    }
    let (mut reader, mut writer) = session.split(stream.try_clone()?, stream);
    writer.write_frame(&ClientMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        machine: paths::machine_name(),
        shown_code: None,
    })?;
    let surfaces = match reader.read_frame::<HostMessage>()? {
        Some(HostMessage::Welcome { surfaces, .. }) => surfaces,
        Some(HostMessage::PairingRequired { code })
            if code == secure::pairing_code(&handshake.hash) =>
        {
            return Err(format!(
                "pairing required for {} with code {code}",
                secure::fingerprint(identity.public_key())
            )
            .into());
        }
        Some(HostMessage::Refused { reason }) => return Err(reason.into()),
        _ => return Err("no welcome from host".into()),
    };
    println!("Connected to {address} with {} tabs", surfaces.len());
    if action.is_empty() {
        return Ok(());
    }
    let [role, system, token] = action else {
        return Err("expected send|receive unix|windows <token>".into());
    };
    if !matches!(role.as_str(), "send" | "receive")
        || !(8..=32).contains(&token.len())
        || !token.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err("use send or receive and a fresh token of 8 to 32 letters or digits".into());
    }
    let ready = format!("ready-{token}");
    let reply = format!("reply-{token}");
    let (program, arguments) = match system.as_str() {
        "windows" => (
            "cmd.exe",
            vec![
                "/d".into(),
                "/q".into(),
                "/k".into(),
                format!("echo {ready}"),
            ],
        ),
        "unix" => ("sh", vec!["-c".into(), format!("echo {ready}; exec sh")]),
        _ => return Err("expected unix or windows".into()),
    };
    let kind = SurfaceKind::Terminal {
        program: Some(program.to_owned()),
        arguments,
    };
    if surfaces.iter().any(|item| item.kind == kind) {
        return Err("token already in use, start the receiver first".into());
    }
    let sending = role == "send";
    if sending {
        writer.write_frame(&ClientMessage::Open {
            kind: kind.clone(),
            directory: None,
        })?;
    }
    let deadline = Instant::now() + timeout;
    let mut tab = None;
    let mut acted = false;
    while Instant::now() < deadline {
        match reader
            .read_frame::<HostMessage>()?
            .ok_or("connection lost")?
        {
            HostMessage::Opened { surface } if surface.kind == kind && tab.is_none() => {
                tab = Some(surface.id);
                writer.write_frame(&ClientMessage::Attach {
                    surface: surface.id,
                })?;
            }
            HostMessage::GridUpdate { surface, .. } if Some(surface) == tab && !acted => {
                writer.write_frame(&ClientMessage::Resync { surface })?;
            }
            HostMessage::Grid { surface, frame, .. } if Some(surface) == tab && !acted => {
                let grid = frame.to_grid().ok_or("invalid grid")?;
                let expected = if sending { &ready } else { &reply };
                if grid.cells.chunks(usize::from(grid.columns)).any(|row| {
                    row.iter().map(|cell| cell.text).collect::<String>().trim() == expected
                }) {
                    let request = if sending {
                        ClientMessage::Paste {
                            surface,
                            text: format!("echo {reply}\r"),
                        }
                    } else {
                        ClientMessage::Close { surface }
                    };
                    writer.write_frame(&request)?;
                    acted = true;
                }
            }
            HostMessage::Closed { surface } if Some(surface) == tab && acted => {
                println!("{role} verified tab {} closed", surface.0);
                return Ok(());
            }
            HostMessage::Error { message } | HostMessage::OpenFailed { message } => {
                return Err(message.into());
            }
            _ => {}
        }
    }
    Err("timed out waiting for the other client".into())
}

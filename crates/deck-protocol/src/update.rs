//! This exchange uses the stable first Hello tag on a paired connection.
//! Its schema and version do not depend on the workspace protocol.
use crate::{
    ClientMessage,
    secure::{self, DeadlineStream, Identity},
};
use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const CHANNEL: &str = "deck-update/1";

/// Installed targets are fixed by the local launcher, never by a peer.
pub fn files(bin: &Path, root: &Path) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
    let mut paths = vec![(PathBuf::from("docs"), root.join("docs"))];
    if cfg!(target_os = "macos") {
        let bundle = bin.ancestors().nth(2).context("missing Deck.app")?;
        ensure!(
            bundle.ends_with("Deck.app"),
            "unexpected macOS installation"
        );
        paths.push((PathBuf::from("Deck.app"), bundle.to_owned()));
    } else {
        for name in ["deck", "deck-client", "deck-host"] {
            let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
            paths.push((PathBuf::from(&name), bin.join(name)));
        }
        if cfg!(windows) {
            for name in ["deck_host.pdb", "deck_client.pdb"] {
                paths.push((PathBuf::from(name), bin.join(name)));
            }
        }
    }
    Ok(paths)
}

/// Each previous file doubles as the journal for its own rename.
pub fn swap(directory: &Path, files: &[(PathBuf, PathBuf)], rollback: bool) -> anyhow::Result<()> {
    let backup = directory.join("previous");
    let staged = directory.join("staged");
    fs::create_dir_all(&backup)?;
    for (name, target) in files {
        let old = backup.join(name);
        let new = staged.join(name);
        if rollback {
            if !old.try_exists()? {
                continue;
            }
            if target.try_exists()? {
                fs::rename(target, &new)?;
            }
            fs::rename(&old, target)?;
        } else {
            ensure!(new.try_exists()?, "missing staged {}", name.display());
            fs::rename(target, &old)?;
            fs::rename(&new, target)?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub operation: String,
    pub action: Action,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Action {
    Check,
    Stage,
    Poll,
    Activate,
    Commit,
    Abort,
    Health,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Status {
    Available,
    Building,
    Staged(String),
    Switching,
    Healthy(String),
    Committed,
    Failed(String),
}

pub fn call(
    address: SocketAddr,
    key: &str,
    identity: &Identity,
    request: &Request,
) -> anyhow::Result<Status> {
    let timeout = Duration::from_secs(4);
    let deadline = Instant::now() + timeout;
    let socket = TcpStream::connect_timeout(&address, timeout)?;
    socket.set_nodelay(true)?;
    let socket = secure::SharedStream::from(socket);
    let reader = DeadlineStream::new(socket.clone(), deadline);
    let mut stream = DeadlineStream::new(socket, deadline);
    let (session, handshake) = secure::initiate(&mut stream, identity)?;
    ensure!(
        secure::key_to_hex(&handshake.remote_key) == key,
        "unexpected key for {address}"
    );
    let (mut reader, mut writer) = session.split(reader, stream);
    writer.write_frame(&ClientMessage::Hello {
        protocol_version: 0,
        machine: CHANNEL.into(),
        shown_code: Some(crate::control::PAIRED_ONLY.into()),
    })?;
    writer.write_frame(request)?;
    reader
        .read_frame_within::<Result<Status, String>>(16384)?
        .context("no update reply")?
        .map_err(anyhow::Error::msg)
}

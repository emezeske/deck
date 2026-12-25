//! Finished builds for machines too slow to compile Deck. A machine that
//! builds its own Deck packages the revision it runs and sends it to paired
//! machines of a kind it can build for. Like `update`, this exchange has its
//! own version: a machine that missed several releases can still take one.
use crate::{
    ClientMessage,
    secure::{self, DeadlineStream, Identity, SecureReader, SecureWriter, SharedStream},
};
use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::Read as _,
    net::{SocketAddr, TcpStream},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

pub const CHANNEL: &str = "deck-release/1";
/// Beside the programs in a package. Names what it was built from.
pub const MANIFEST: &str = "release.json";
/// In an installer's folder, beside its packages.
pub const NETWORK: &str = "network.json";
pub const WINDOWS: &str = "x86_64-pc-windows-msvc";
pub const INTEL_MAC: &str = "x86_64-apple-darwin";
pub const APPLE_MAC: &str = "aarch64-apple-darwin";

pub const CHUNK: usize = 1 << 20;
/// A chunk that does not compress grows by a few bytes.
pub const CHUNK_FRAME: u32 = (1 << 20) + (64 << 10);
pub const REQUEST_FRAME: u32 = 256 << 10;
const MAX_FILES: usize = 512;
const MAX_BYTES: u64 = 1 << 30;
/// A slow laptop on weak Wi-Fi needs minutes for a hundred megabytes.
pub const DELIVERY: Duration = Duration::from_mins(20);

/// The kinds of machine this one can build a package for.
#[must_use]
pub fn buildable() -> &'static [&'static str] {
    if cfg!(all(windows, target_arch = "x86_64")) {
        &[WINDOWS]
    } else if cfg!(target_os = "macos") {
        &[INTEL_MAC, APPLE_MAC]
    } else {
        &[]
    }
}

/// The kind of package this program itself is, if there is one.
#[must_use]
pub fn own_target() -> Option<&'static str> {
    if cfg!(all(windows, target_arch = "x86_64")) {
        Some(WINDOWS)
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some(INTEL_MAC)
    } else if cfg!(target_os = "macos") {
        Some(APPLE_MAC)
    } else {
        None
    }
}

/// The machines a new one pairs with, as an installer carries them. Public
/// keys only: whoever holds the drive learns no secret.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Network {
    pub machines: Vec<Machine>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Machine {
    pub name: String,
    pub key: String,
    pub address: SocketAddr,
}

/// What a package's `MANIFEST` records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub target: String,
    /// The full commit hash.
    pub revision: String,
}

impl Release {
    pub fn load(package: &Path) -> anyhow::Result<Self> {
        let path = package.join(MANIFEST);
        let release: Self = serde_json::from_slice(
            &std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
        )?;
        ensure!(
            valid_revision(&release.revision),
            "invalid package revision"
        );
        Ok(release)
    }
}

#[must_use]
pub fn valid_revision(revision: &str) -> bool {
    revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    Describe,
    /// Followed by each file's bytes as compressed frames of up to `CHUNK`
    /// bytes, in order, and then a reply.
    Deliver(Delivery),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Description {
        /// The kind of package this machine takes, if it takes any.
        package: Option<String>,
        /// The first 12 digits of the commit its host was built from.
        revision: Option<String>,
    },
    Received,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delivery {
    /// The update that will install these files.
    pub operation: String,
    pub release: Release,
    pub files: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative, with forward slashes.
    pub path: String,
    pub bytes: u64,
    pub hash: [u8; 32],
}

impl Delivery {
    /// `installed` holds the top-level names an update replaces. Nothing
    /// outside them is accepted, whatever the sender claims.
    pub fn validate(&self, installed: &[(PathBuf, PathBuf)]) -> anyhow::Result<()> {
        ensure!(valid_revision(&self.release.revision), "invalid revision");
        ensure!(self.files.len() <= MAX_FILES, "too many files in a release");
        let mut total = 0_u64;
        let mut seen = std::collections::BTreeSet::new();
        for file in &self.files {
            let path = Path::new(&file.path);
            ensure!(
                !file.path.contains(['\\', ':'])
                    && path
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                    && path
                        .iter()
                        .next()
                        .is_some_and(|first| installed.iter().any(|(name, _)| name == first)),
                "unexpected release file {}",
                file.path
            );
            ensure!(
                seen.insert(file.path.to_lowercase()),
                "duplicate release file {}",
                file.path
            );
            total = total.saturating_add(file.bytes);
        }
        ensure!(total <= MAX_BYTES, "release is too large");
        Ok(())
    }
}

pub struct Exchange {
    reader: SecureReader<DeadlineStream>,
    writer: SecureWriter<DeadlineStream>,
}

impl Exchange {
    pub fn open(
        address: SocketAddr,
        key: &str,
        identity: &Identity,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let deadline = Instant::now() + timeout;
        let socket = TcpStream::connect_timeout(&address, timeout.min(Duration::from_secs(4)))?;
        socket.set_nodelay(true)?;
        // A laptop can fall asleep during a delivery that has minutes left.
        crate::keepalive::enable(&socket)?;
        let socket = SharedStream::from(socket);
        let reader = DeadlineStream::new(socket.clone(), deadline);
        let mut stream = DeadlineStream::new(socket, deadline);
        let (session, handshake) = secure::initiate(&mut stream, identity)?;
        ensure!(
            secure::key_to_hex(&handshake.remote_key) == key,
            "unexpected key for {address}"
        );
        let (reader, mut writer) = session.split(reader, stream);
        writer.write_frame(&ClientMessage::Hello {
            protocol_version: 0,
            machine: CHANNEL.into(),
            shown_code: Some(crate::control::PAIRED_ONLY.into()),
        })?;
        Ok(Self { reader, writer })
    }

    fn reply(&mut self) -> anyhow::Result<Reply> {
        self.reader
            .read_frame_within::<Result<Reply, String>>(16384)?
            .context("no release reply")?
            .map_err(anyhow::Error::msg)
    }

    pub fn describe(&mut self) -> anyhow::Result<(Option<String>, Option<String>)> {
        self.writer.write_frame(&Request::Describe)?;
        match self.reply()? {
            Reply::Description { package, revision } => Ok((package, revision)),
            Reply::Received => bail!("unexpected release reply"),
        }
    }

    /// `compress` turns up to `CHUNK` bytes into one frame.
    pub fn deliver(
        mut self,
        package: &Path,
        delivery: Delivery,
        compress: impl Fn(&[u8]) -> anyhow::Result<Vec<u8>>,
    ) -> anyhow::Result<()> {
        let files = delivery.files.clone();
        self.writer.write_frame(&Request::Deliver(delivery))?;
        // The machine refuses a delivery before any of it is sent.
        ensure!(self.reply()? == Reply::Received, "delivery refused");
        for file in files {
            let path = package.join(&file.path);
            let mut source = std::fs::File::open(&path)
                .with_context(|| format!("opening {}", path.display()))?;
            let mut left = file.bytes;
            while left > 0 {
                let size = usize::try_from(left).unwrap_or(CHUNK).min(CHUNK);
                let mut chunk = vec![0; size];
                source.read_exact(&mut chunk)?;
                self.writer.write_frame(&compress(&chunk)?)?;
                left -= size as u64;
            }
        }
        ensure!(self.reply()? == Reply::Received, "delivery not confirmed");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delivery_can_only_name_files_an_update_replaces() {
        let installed = vec![
            (PathBuf::from("docs"), PathBuf::from("/deck/docs")),
            (PathBuf::from("Deck.app"), PathBuf::from("/apps/Deck.app")),
        ];
        let delivery = |paths: &[&str], bytes| Delivery {
            operation: "operation".into(),
            release: Release {
                target: INTEL_MAC.into(),
                revision: "a".repeat(40),
            },
            files: paths
                .iter()
                .map(|path| Entry {
                    path: (*path).into(),
                    bytes,
                    hash: [0; 32],
                })
                .collect(),
        };
        delivery(&["docs/README.md", "Deck.app/Contents/Info.plist"], 9)
            .validate(&installed)
            .unwrap();
        for path in [
            "",
            "../docs/a",
            "docs/../../a",
            "/docs/a",
            "C:/docs/a",
            r"docs\..\..\a",
            "docs/a:stream",
            "host/peers.json",
            "install.json",
        ] {
            assert!(
                delivery(&[path], 9).validate(&installed).is_err(),
                "{path:?} must be refused"
            );
        }
        assert!(
            delivery(&["docs/a", "docs/A"], 9)
                .validate(&installed)
                .is_err()
        );
        assert!(
            delivery(&["docs/a", "docs/b"], u64::MAX)
                .validate(&installed)
                .is_err()
        );
        let mut short = delivery(&["docs/a"], 9);
        short.release.revision = "abc".into();
        assert!(short.validate(&installed).is_err());
    }
}

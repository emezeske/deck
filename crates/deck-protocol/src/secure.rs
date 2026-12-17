//! Encrypted, authenticated connections between clients and hosts, over the
//! Noise protocol (`Noise_XX_25519_ChaChaPoly_BLAKE2s`).
//!
//! Every machine has an identity: a static key pair in its state folder. The
//! handshake proves each side holds the private half of the public key it
//! shows, so a host decides whom to serve by key: its own (a client on the
//! same machine reads the same key file) or a key it paired with. Pairing
//! shows both people a short code derived from the handshake, which a
//! machine in the middle could not reproduce.
//!
//! On the wire every Noise message is a big-endian `u16` length, then the
//! message. A frame is a message holding the frame's length (`u32`), then as
//! many messages as its bytes need, since a Noise message holds at most
//! 65,535 bytes.

use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use snow::{Builder, HandshakeState, StatelessTransportState};

use crate::{MAX_FRAME_BYTES, paths};

const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";

/// The largest Noise message, and the plaintext that fits in one with its
/// 16-byte authentication tag.
const MAX_MESSAGE: usize = 65_535;
const MAX_PLAINTEXT: usize = MAX_MESSAGE - 16;

/// A machine's identity: its static key pair.
pub struct Identity {
    private: Vec<u8>,
    public: Vec<u8>,
}

impl Identity {
    /// This state folder's identity, made on first use. The host and the
    /// client of one instance share it, which is how a host recognizes its
    /// own machine's client.
    pub fn load_or_create() -> anyhow::Result<Self> {
        Self::load_or_create_at(&paths::state_dir()?.join("identity.key"))
    }

    pub fn load_or_create_at(path: &Path) -> anyhow::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                // The private key, then the public one, each in hex.
                let mut lines = text.lines().map(decode_hex);
                let (Some(Ok(private)), Some(Ok(public))) = (lines.next(), lines.next()) else {
                    bail!("{} is not an identity", path.display());
                };
                Ok(Self { private, public })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let keypair = builder()?
                    .generate_keypair()
                    .context("generating a key pair")?;
                let text = format!(
                    "{}\n{}\n",
                    encode_hex(&keypair.private),
                    encode_hex(&keypair.public)
                );
                paths::write_atomically(path, text.as_bytes())?;
                restrict_to_owner(path)?;
                Ok(Self {
                    private: keypair.private,
                    public: keypair.public,
                })
            }
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    #[must_use]
    pub fn public_key(&self) -> &[u8] {
        &self.public
    }
}

/// The private key file is readable by its owner only.
#[cfg(unix)]
fn restrict_to_owner(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restricting {}", path.display()))
}

/// On Windows the file inherits the user profile folder's permissions,
/// which already admit only the user and administrators.
#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Unix version's signature"
)]
fn restrict_to_owner(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

fn builder() -> anyhow::Result<Builder<'static>> {
    Ok(Builder::new(
        NOISE_PARAMS
            .parse()
            .context("parsing the Noise parameters")?,
    ))
}

/// A short, readable form of a public key, for lists of paired machines.
#[must_use]
pub fn fingerprint(public_key: &[u8]) -> String {
    let hex = encode_hex(public_key);
    hex.get(..16).unwrap_or(&hex).to_owned()
}

/// The code both people compare when pairing: six digits from the
/// handshake hash, which both sides compute alike.
#[must_use]
pub fn pairing_code(handshake_hash: &[u8]) -> String {
    let mut bytes = [0_u8; 4];
    for (target, source) in bytes.iter_mut().zip(handshake_hash) {
        *target = *source;
    }
    format!("{:06}", u32::from_be_bytes(bytes) % 1_000_000)
}

/// What a finished handshake established.
pub struct Handshake {
    pub remote_key: Vec<u8>,
    pub hash: Vec<u8>,
}

/// One connection's encryption, shared by its reading and writing halves:
/// each direction keeps its own message count.
#[derive(Clone)]
pub struct Session {
    transport: Arc<StatelessTransportState>,
}

/// Runs the handshake as the side that connected (a client).
pub fn initiate(
    stream: &mut (impl Read + Write),
    identity: &Identity,
) -> anyhow::Result<(Session, Handshake)> {
    let mut state = builder()?
        .local_private_key(&identity.private)
        .context("loading the identity")?
        .build_initiator()
        .context("starting the handshake")?;
    send_handshake(stream, &mut state)?;
    receive_handshake(stream, &mut state)?;
    send_handshake(stream, &mut state)?;
    finish(state)
}

/// Runs the handshake as the side that accepted (a host).
pub fn respond(
    stream: &mut (impl Read + Write),
    identity: &Identity,
) -> anyhow::Result<(Session, Handshake)> {
    let mut state = builder()?
        .local_private_key(&identity.private)
        .context("loading the identity")?
        .build_responder()
        .context("starting the handshake")?;
    receive_handshake(stream, &mut state)?;
    send_handshake(stream, &mut state)?;
    receive_handshake(stream, &mut state)?;
    finish(state)
}

fn send_handshake(stream: &mut impl Write, state: &mut HandshakeState) -> anyhow::Result<()> {
    let mut message = vec![0_u8; MAX_MESSAGE];
    let length = state
        .write_message(&[], &mut message)
        .context("writing a handshake message")?;
    write_message(stream, &message[..length])?;
    stream.flush().context("sending a handshake message")
}

fn receive_handshake(stream: &mut impl Read, state: &mut HandshakeState) -> anyhow::Result<()> {
    let message = read_message(stream)?.context("the connection closed during the handshake")?;
    let mut payload = vec![0_u8; MAX_MESSAGE];
    state
        .read_message(&message, &mut payload)
        .context("the other side's handshake did not verify")?;
    Ok(())
}

fn finish(state: HandshakeState) -> anyhow::Result<(Session, Handshake)> {
    let remote_key = state
        .get_remote_static()
        .context("the handshake gave no key")?
        .to_vec();
    let hash = state.get_handshake_hash().to_vec();
    let transport = state
        .into_stateless_transport_mode()
        .context("finishing the handshake")?;
    Ok((
        Session {
            transport: Arc::new(transport),
        },
        Handshake { remote_key, hash },
    ))
}

impl Session {
    #[must_use]
    pub fn reader<R: Read>(&self, inner: R) -> SecureReader<R> {
        SecureReader {
            inner,
            session: self.clone(),
            nonce: 0,
        }
    }

    #[must_use]
    pub fn writer<W: Write>(&self, inner: W) -> SecureWriter<W> {
        SecureWriter {
            inner,
            session: self.clone(),
            nonce: 0,
        }
    }
}

/// The reading half of a connection.
pub struct SecureReader<R> {
    inner: R,
    session: Session,
    nonce: u64,
}

/// The writing half of a connection.
pub struct SecureWriter<W> {
    inner: W,
    session: Session,
    nonce: u64,
}

impl<R: Read> SecureReader<R> {
    /// Reads one frame. `Ok(None)` when the other side closed the
    /// connection cleanly between frames.
    pub fn read_frame<T: for<'de> Deserialize<'de>>(&mut self) -> anyhow::Result<Option<T>> {
        let Some(header) = self.read_plaintext()? else {
            return Ok(None);
        };
        let length: [u8; 4] = header
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("a frame header is 4 bytes"))?;
        let length = u32::from_le_bytes(length);
        if length > MAX_FRAME_BYTES {
            bail!("a frame claims {length} bytes, over the {MAX_FRAME_BYTES}-byte limit");
        }
        let mut bytes = Vec::with_capacity(length as usize);
        while bytes.len() < length as usize {
            let chunk = self
                .read_plaintext()?
                .context("the connection closed inside a frame")?;
            bytes.extend_from_slice(&chunk);
        }
        if bytes.len() != length as usize {
            bail!("a frame's chunks overran its length");
        }
        postcard::from_bytes(&bytes)
            .map(Some)
            .context("decoding a message")
    }

    fn read_plaintext(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(message) = read_message(&mut self.inner)? else {
            return Ok(None);
        };
        let mut plaintext = vec![0_u8; message.len()];
        let length = self
            .session
            .transport
            .read_message(self.nonce, &message, &mut plaintext)
            .context("a message did not verify: the connection is not trustworthy")?;
        self.nonce += 1;
        plaintext.truncate(length);
        Ok(Some(plaintext))
    }

    pub fn get_ref(&self) -> &R {
        &self.inner
    }
}

impl<W: Write> SecureWriter<W> {
    /// Writes one framed message and flushes it.
    pub fn write_frame<T: Serialize>(&mut self, message: &T) -> anyhow::Result<()> {
        let bytes = postcard::to_stdvec(message).context("encoding a message")?;
        let length = u32::try_from(bytes.len())
            .ok()
            .filter(|length| *length <= MAX_FRAME_BYTES)
            .with_context(|| format!("a {}-byte message is over the frame limit", bytes.len()))?;
        self.write_plaintext(&length.to_le_bytes())?;
        for chunk in bytes.chunks(MAX_PLAINTEXT) {
            self.write_plaintext(chunk)?;
        }
        self.inner.flush().context("sending a frame")
    }

    fn write_plaintext(&mut self, plaintext: &[u8]) -> anyhow::Result<()> {
        let mut message = vec![0_u8; plaintext.len() + 16];
        let length = self
            .session
            .transport
            .write_message(self.nonce, plaintext, &mut message)
            .context("encrypting a message")?;
        self.nonce += 1;
        write_message(&mut self.inner, &message[..length])
    }

    pub fn get_ref(&self) -> &W {
        &self.inner
    }
}

fn write_message(stream: &mut impl Write, message: &[u8]) -> anyhow::Result<()> {
    let length = u16::try_from(message.len()).context("a Noise message is at most 65,535 bytes")?;
    stream.write_all(&length.to_be_bytes())?;
    stream.write_all(message)?;
    Ok(())
}

fn read_message(stream: &mut impl Read) -> anyhow::Result<Option<Vec<u8>>> {
    let mut length = [0_u8; 2];
    match stream.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error).context("reading a message's length"),
    }
    let mut message = vec![0_u8; usize::from(u16::from_be_bytes(length))];
    stream
        .read_exact(&mut message)
        .context("reading a message")?;
    Ok(Some(message))
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _written = write!(text, "{byte:02x}").is_ok();
        text
    })
}

fn decode_hex(text: &str) -> anyhow::Result<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        bail!("odd number of hex digits");
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).context("not a hex digit"))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};

    use super::*;
    use crate::{ClientMessage, Grid, HostMessage, Rgb, SurfaceId};

    fn identity(folder: &Path, name: &str) -> Identity {
        Identity::load_or_create_at(&folder.join(name)).unwrap()
    }

    /// Connects a client and a host over loopback, each with its identity.
    fn connected(
        client: &Identity,
        host: Identity,
    ) -> (
        (Session, Handshake, TcpStream),
        (Session, Handshake, TcpStream),
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let host_side = std::thread::Builder::new()
            .name("test-host".to_owned())
            .spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let (session, handshake) = respond(&mut stream, &host).unwrap();
                (session, handshake, stream)
            })
            .unwrap();
        let mut stream = TcpStream::connect(address).unwrap();
        let (session, handshake) = initiate(&mut stream, client).unwrap();
        ((session, handshake, stream), host_side.join().unwrap())
    }

    #[test]
    fn an_identity_is_stable_across_loads() {
        let folder = tempfile::tempdir().unwrap();
        let first = identity(folder.path(), "identity.key");
        let second = identity(folder.path(), "identity.key");
        assert_eq!(first.public_key(), second.public_key());
        assert_eq!(first.public_key().len(), 32);
    }

    #[test]
    fn each_side_learns_the_other_s_key_and_the_same_code() {
        let folder = tempfile::tempdir().unwrap();
        let client = identity(folder.path(), "client.key");
        let host = identity(folder.path(), "host.key");
        let (client_key, host_key) = (client.public_key().to_vec(), host.public_key().to_vec());
        let ((_, at_client, _), (_, at_host, _)) = connected(&client, host);
        assert_eq!(at_client.remote_key, host_key);
        assert_eq!(at_host.remote_key, client_key);
        assert_eq!(pairing_code(&at_client.hash), pairing_code(&at_host.hash));
    }

    #[test]
    fn frames_larger_than_a_noise_message_survive_the_trip() {
        let folder = tempfile::tempdir().unwrap();
        let client = identity(folder.path(), "client.key");
        let host = identity(folder.path(), "host.key");
        let ((client_session, _, client_stream), (host_session, _, host_stream)) =
            connected(&client, host);
        let mut reader = host_session.reader(host_stream);
        // A grid of about 200 KB, several Noise messages.
        let grid = Grid::blank(100, 200, Rgb::new(1, 2, 3), Rgb::new(4, 5, 6));
        let message = HostMessage::Grid {
            surface: SurfaceId(1),
            grid,
            title: "big".to_owned(),
        };
        // Written on its own thread: more than the socket buffers, it blocks
        // until the reader below drains it.
        let sent = message.clone();
        let writer = std::thread::Builder::new()
            .name("test-writer".to_owned())
            .spawn(move || {
                let mut writer = client_session.writer(client_stream);
                writer.write_frame(&sent).unwrap();
                writer
                    .write_frame(&ClientMessage::Close {
                        surface: SurfaceId(2),
                    })
                    .unwrap();
            })
            .unwrap();
        assert_eq!(reader.read_frame::<HostMessage>().unwrap(), Some(message));
        assert_eq!(
            reader.read_frame::<ClientMessage>().unwrap(),
            Some(ClientMessage::Close {
                surface: SurfaceId(2)
            })
        );
        writer.join().unwrap();
    }

    #[test]
    fn a_tampered_message_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        let ((client_session, _, mut client_stream), (host_session, _, host_stream)) = connected(
            &identity(folder.path(), "client.key"),
            identity(folder.path(), "host.key"),
        );
        let mut encrypted = Vec::new();
        client_session
            .writer(&mut encrypted)
            .write_frame(&ClientMessage::Close {
                surface: SurfaceId(2),
            })
            .unwrap();
        let last = encrypted.len() - 1;
        encrypted[last] ^= 1;
        client_stream.write_all(&encrypted).unwrap();
        let result = host_session
            .reader(host_stream)
            .read_frame::<ClientMessage>();
        assert!(result.is_err());
    }
}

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
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use snow::{Builder, HandshakeState, StatelessTransportState};

use crate::{MAX_FRAME_BYTES, PROTOCOL_VERSION, paths};

/// Share the original non-inheritable socket between the reader and writer.
/// On Windows duplicating a socket can create an inheritable handle that
/// keeps a dead host's connection open for the lifetime of a later child.
#[derive(Clone)]
pub struct SharedStream(Arc<TcpStream>);

impl From<TcpStream> for SharedStream {
    fn from(stream: TcpStream) -> Self {
        Self(Arc::new(stream))
    }
}

impl std::ops::Deref for SharedStream {
    type Target = TcpStream;
    fn deref(&self) -> &TcpStream {
        &self.0
    }
}

impl Read for SharedStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.as_ref().read(buffer)
    }
}

impl Write for SharedStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.as_ref().write(buffer)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.as_ref().flush()
    }
}

const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";

/// The largest Noise message, and the plaintext that fits in one with its
/// 16-byte authentication tag.
const MAX_MESSAGE: usize = 65_535;
const MAX_PLAINTEXT: usize = MAX_MESSAGE - 16;

/// A frame can span many reads and writes. Recompute the timeout for
/// each one so a slow peer cannot keep extending the same operation.
pub struct DeadlineStream {
    stream: SharedStream,
    deadline: Option<Instant>,
}

impl DeadlineStream {
    #[must_use]
    pub fn new(stream: impl Into<SharedStream>, deadline: Instant) -> Self {
        Self {
            stream: stream.into(),
            deadline: Some(deadline),
        }
    }

    pub(crate) fn disconnect(&self) {
        // The other end may already have closed its half.
        let _closed = self.stream.shutdown(std::net::Shutdown::Both);
    }

    pub fn reset(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }

    /// Lifts the deadline: the connection is trusted, and a client may stay
    /// quiet as long as it likes.
    pub fn lift_deadline(&mut self) -> std::io::Result<()> {
        self.deadline = None;
        self.stream.set_read_timeout(None)
    }

    fn remaining(deadline: Instant) -> std::io::Result<Duration> {
        // A zero timeout is refused by the OS, and means the time is up.
        deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "Deck connection timed out")
            })
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if let Some(deadline) = self.deadline {
            self.stream
                .set_read_timeout(Some(Self::remaining(deadline)?))?;
        }
        self.stream.read(buffer)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if let Some(deadline) = self.deadline {
            self.stream
                .set_write_timeout(Some(Self::remaining(deadline)?))?;
        }
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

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
        Self::load(path, true)
    }

    fn load(path: &Path, create: bool) -> anyhow::Result<Self> {
        match std::fs::File::open(path) {
            Ok(mut file) => {
                refuse_if_shared(&file, path)?;
                let mut text = String::new();
                file.read_to_string(&mut text)
                    .with_context(|| format!("reading {}", path.display()))?;
                // The private key, then the public one, each in hex.
                let mut lines = text.lines().map(decode_hex);
                let (Some(Ok(private)), Some(Ok(public))) = (lines.next(), lines.next()) else {
                    bail!("{} is not an identity", path.display());
                };
                if private.len() != 32 || public.len() != 32 {
                    bail!("{} must hold two 32-byte keys", path.display());
                }
                Ok(Self { private, public })
            }
            Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => {
                let keypair = builder()?
                    .generate_keypair()
                    .context("generating a key pair")?;
                let text = format!(
                    "{}\n{}\n",
                    encode_hex(&keypair.private),
                    encode_hex(&keypair.public)
                );
                if !publish_new_file(path, text.as_bytes())? {
                    // A host and a client starting together both made one;
                    // the first to publish wins, so both use the same key.
                    // Retry only the read. A dangling symlink also refuses
                    // publication, and would otherwise recurse forever.
                    return Self::load(path, false);
                }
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

/// Refuses an identity file that other users can read or write. Deck makes
/// it owner-only (`publish_new_file`), so other permissions mean something
/// else changed them, and the key may have been copied: tightening them
/// quietly would hide that. Checked on the open file, so the file checked
/// is the file read. On Windows the profile folder's permissions guard it.
#[cfg(unix)]
fn refuse_if_shared(file: &std::fs::File, path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = file
        .metadata()
        .with_context(|| format!("reading the permissions of {}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        bail!(
            "{} is open to other users (mode {:o}), so its key may have been copied: \
             delete it to make a new identity and pair again, or `chmod 600` it if \
             you know nobody else could read it",
            path.display(),
            mode & 0o777
        );
    }
    Ok(())
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same signature as the Unix check, which can fail"
)]
fn refuse_if_shared(_file: &std::fs::File, _path: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Tempfiles start with mode 0600 on Unix and inherit the profile
/// folder's ACL on Windows. Never overwrite an identity that another
/// process published while we were creating ours.
fn publish_new_file(path: &Path, contents: &[u8]) -> anyhow::Result<bool> {
    let file = crate::paths::prepare_file(path, contents)?;
    file.as_file()
        .sync_all()
        .with_context(|| format!("syncing {}", path.display()))?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error).with_context(|| format!("creating {}", path.display())),
    }
}

fn builder() -> anyhow::Result<Builder<'static>> {
    let builder = Builder::new(
        NOISE_PARAMS
            .parse()
            .context("parsing the Noise parameters")?,
    );
    if std::env::var_os("DECK_NETWORK_DEV").is_some() {
        // A typed address must not cross the development boundary either.
        return Ok(builder.prologue(b"deck-network-dev")?);
    }
    Ok(builder)
}

/// A public key in hex, the form it is saved in.
#[must_use]
pub fn key_to_hex(public_key: &[u8]) -> String {
    encode_hex(public_key)
}

/// A short, readable form of a public key, for lists of paired machines.
#[must_use]
pub fn fingerprint(public_key: &[u8]) -> String {
    let hex = encode_hex(public_key);
    hex.get(..16).unwrap_or(&hex).to_owned()
}

/// The code both people compare when pairing: six digits from the
/// handshake hash, which both sides compute alike. A machine in the middle
/// has a different handshake with each side, so the client refuses a code
/// that no handshake of its own produced, rather than show whatever the
/// host sent. The hash mixes in fresh random keys from both sides, so a
/// matching code cannot be searched for offline, only by asking the host
/// for codes, which it rations (`deck-host`'s `pairing.rs`).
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

/// One connection's encryption, before it is split into its reading and
/// writing halves. Each half counts its own messages, and a count must
/// never repeat under the same key: that is why a session splits exactly
/// once, by value, and has no way to make a second reader or writer.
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
    let mut length = [0_u8; 2];
    stream
        .read_exact(&mut length)
        .context("reading the first handshake message")?;
    if u16::from_be_bytes(length) != FIRST_MESSAGE_BYTES {
        return Err(NotEncrypted {
            first_bytes: length,
        }
        .into());
    }
    let mut message = vec![0_u8; usize::from(FIRST_MESSAGE_BYTES)];
    stream
        .read_exact(&mut message)
        .context("reading the first handshake message")?;
    let mut payload = vec![0_u8; MAX_MESSAGE];
    state
        .read_message(&message, &mut payload)
        .context("the other side's handshake did not verify")?;
    send_handshake(stream, &mut state)?;
    receive_handshake(stream, &mut state)?;
    finish(state)
}

/// The size of the handshake's first message: the initiator's ephemeral
/// public key, with no payload.
const FIRST_MESSAGE_BYTES: u16 = 32;

/// The first bytes on a connection were not the start of a handshake: most
/// likely a client from before protocol 6, when connections were plain and
/// a frame began with its length as a little-endian `u32`.
#[derive(Debug)]
pub struct NotEncrypted {
    first_bytes: [u8; 2],
}

impl std::fmt::Display for NotEncrypted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the connection did not start with a handshake (it began {:02x} {:02x})",
            self.first_bytes[0], self.first_bytes[1]
        )
    }
}

impl std::error::Error for NotEncrypted {}

/// A client from before protocol 6: its `Hello` and the host's `Refused`,
/// as protocol 5 encoded them. Only the variants' order and fields matter
/// to postcard, so `Welcome` holds `Refused`'s place.
#[derive(Deserialize)]
enum PlaintextClientMessage {
    Hello { protocol_version: u32 },
}

#[derive(Serialize)]
enum PlaintextHostMessage {
    _Welcome,
    Refused { reason: String },
}

impl NotEncrypted {
    /// Answers a client from before encryption the way it reads answers, a
    /// plain frame, so it shows why it was refused rather than a dropped
    /// connection. Returns the protocol version it said it speaks. Fails
    /// without answering when the bytes are not such a client's `Hello`.
    pub fn refuse_plaintext_client(&self, stream: &mut (impl Read + Write)) -> anyhow::Result<u32> {
        let mut rest = [0_u8; 2];
        stream
            .read_exact(&mut rest)
            .context("reading a plaintext frame's length")?;
        let length =
            u32::from_le_bytes([self.first_bytes[0], self.first_bytes[1], rest[0], rest[1]]);
        // A Hello is a few bytes; anything longer is not one.
        if length > 16 {
            bail!("{self}, and is not a client's hello either");
        }
        let mut body = vec![0_u8; length as usize];
        stream
            .read_exact(&mut body)
            .context("reading a plaintext frame")?;
        let (PlaintextClientMessage::Hello { protocol_version }, _) =
            postcard::take_from_bytes(&body)
                .with_context(|| format!("{self}, and is not a client's hello either"))?;
        let reason = format!(
            "this host speaks protocol {PROTOCOL_VERSION} and the client speaks {protocol_version}; update the older one"
        );
        let frame = postcard::to_stdvec(&PlaintextHostMessage::Refused { reason })
            .context("encoding a refusal")?;
        let frame_length = u32::try_from(frame.len()).context("a refusal is short")?;
        stream.write_all(&frame_length.to_le_bytes())?;
        stream.write_all(&frame)?;
        stream.flush().context("sending a refusal")?;
        Ok(protocol_version)
    }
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
    let mut message = Vec::new();
    if !read_message(stream, &mut message)? {
        bail!("the connection closed during the handshake");
    }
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
    /// The connection's two halves, each counting from the first message.
    #[must_use]
    pub fn split<R: Read, W: Write>(self, read: R, write: W) -> (SecureReader<R>, SecureWriter<W>) {
        let reader = SecureReader {
            inner: read,
            transport: Arc::clone(&self.transport),
            nonce: 0,
            ciphertext: Vec::new(),
        };
        let writer = SecureWriter {
            inner: write,
            transport: self.transport,
            nonce: 0,
            ciphertext: Vec::new(),
        };
        (reader, writer)
    }
}

/// The reading half of a connection.
pub struct SecureReader<R> {
    inner: R,
    transport: Arc<StatelessTransportState>,
    nonce: u64,
    /// Reused for every message, so a stream of grids allocates no buffer
    /// per message.
    ciphertext: Vec<u8>,
}

/// The writing half of a connection.
pub struct SecureWriter<W> {
    inner: W,
    transport: Arc<StatelessTransportState>,
    nonce: u64,
    /// Reused for every message, as the reader's is.
    ciphertext: Vec<u8>,
}

impl<R: Read> SecureReader<R> {
    /// Reads one frame. `Ok(None)` when the other side closed the
    /// connection cleanly between frames.
    pub fn read_frame<T: for<'de> Deserialize<'de>>(&mut self) -> anyhow::Result<Option<T>> {
        self.read_frame_within(MAX_FRAME_BYTES)
    }

    /// Reads one frame of at most `limit` bytes: before the other side is
    /// trusted, a frame's claimed length must not decide how much memory
    /// the host sets aside.
    pub fn read_frame_within<T: for<'de> Deserialize<'de>>(
        &mut self,
        limit: u32,
    ) -> anyhow::Result<Option<T>> {
        let mut header = Vec::with_capacity(4);
        if !self.read_plaintext_into(&mut header)? {
            return Ok(None);
        }
        let length: [u8; 4] = header
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("a frame header is 4 bytes"))?;
        let length = u32::from_le_bytes(length);
        if length > limit.min(MAX_FRAME_BYTES) {
            bail!("a frame claims {length} bytes, over the {limit}-byte limit");
        }
        // Room for the last message's tag too, which is decrypted over
        // before it is cut off: without it a big frame is copied once more.
        // A larger one grows as it arrives, so a claimed length alone takes
        // little memory.
        let mut bytes = Vec::with_capacity((length as usize).min(16 << 20) + 16);
        while bytes.len() < length as usize {
            if !self.read_plaintext_into(&mut bytes)? {
                bail!("the connection closed inside a frame");
            }
        }
        if bytes.len() != length as usize {
            bail!("a frame's chunks overran its length");
        }
        postcard::from_bytes(&bytes)
            .map(Some)
            .context("decoding a message")
    }

    /// Decrypts the next message onto the end of `plaintext`. False when the
    /// connection closed cleanly before it.
    fn read_plaintext_into(&mut self, plaintext: &mut Vec<u8>) -> anyhow::Result<bool> {
        if !read_message(&mut self.inner, &mut self.ciphertext)? {
            return Ok(false);
        }
        let start = plaintext.len();
        plaintext.resize(start + self.ciphertext.len(), 0);
        let length = self
            .transport
            .read_message(self.nonce, &self.ciphertext, &mut plaintext[start..])
            .context("a message did not verify: the connection is not trustworthy")?;
        self.nonce += 1;
        plaintext.truncate(start + length);
        Ok(true)
    }

    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    /// The stream under the encryption, for changing its settings (a
    /// timeout); reading from it directly would desynchronize the messages.
    pub fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }
}

impl<W: Write> SecureWriter<W> {
    pub(crate) fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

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
        self.ciphertext.resize(plaintext.len() + 16, 0);
        let length = self
            .transport
            .write_message(self.nonce, plaintext, &mut self.ciphertext)
            .context("encrypting a message")?;
        self.nonce += 1;
        write_message(&mut self.inner, &self.ciphertext[..length])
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

/// Reads the next message into `message`, replacing what it held. False
/// when the connection closed cleanly before it.
fn read_message(stream: &mut impl Read, message: &mut Vec<u8>) -> anyhow::Result<bool> {
    let mut length = [0_u8; 2];
    match stream.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(error) => return Err(error).context("reading a message's length"),
    }
    message.resize(usize::from(u16::from_be_bytes(length)), 0);
    stream.read_exact(message).context("reading a message")?;
    Ok(true)
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _written = write!(text, "{byte:02x}").is_ok();
        text
    })
}

/// Decodes hex read from a file, which may hold anything: it works on
/// bytes, since slicing the text could split a multi-byte character.
fn decode_hex(text: &str) -> anyhow::Result<Vec<u8>> {
    let digit = |byte: u8| {
        char::from(byte)
            .to_digit(16)
            .and_then(|value| u8::try_from(value).ok())
            .context("not a hex digit")
    };
    let (pairs, remainder) = text.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        bail!("odd number of hex digits");
    }
    pairs
        .iter()
        .map(|&[high, low]| Ok(digit(high)? << 4 | digit(low)?))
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

    #[cfg(unix)]
    #[test]
    fn a_new_identity_file_is_readable_by_its_owner_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir().unwrap();
        identity(folder.path(), "identity.key");
        let mode = std::fs::metadata(folder.path().join("identity.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        // Only the published identity remains.
        let names: Vec<_> = std::fs::read_dir(folder.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("identity.key")]);
    }

    #[test]
    fn a_host_and_a_client_making_the_identity_at_once_get_the_same_one() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("identity.key");
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let makers: Vec<_> = (0..8)
            .map(|index| {
                let (path, barrier) = (path.clone(), Arc::clone(&barrier));
                std::thread::Builder::new()
                    .name(format!("test-maker-{index}"))
                    .spawn(move || {
                        barrier.wait();
                        Identity::load_or_create_at(&path).map(|identity| identity.public)
                    })
                    .unwrap()
            })
            .collect();
        let saved = identity(folder.path(), "identity.key");
        for maker in makers {
            assert_eq!(maker.join().unwrap().unwrap(), saved.public);
        }
        // No temporary file is left beside it.
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_damaged_identity_file_is_an_error_not_a_panic() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("identity.key");
        // Even-length lines whose bytes split a character when sliced in
        // pairs, a lone digit, and plain garbage.
        // Use an owner-only file so Unix tests reach the parser too.
        identity(folder.path(), "identity.key");
        for text in [
            "a\u{e9}a\n\u{e9}aa\n",
            "abc\nabcd\n",
            "zz\nzz\n",
            "",
            "00\n00\n",
            "\n\n",
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(Identity::load_or_create_at(&path).is_err(), "{text:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_identity_file_others_can_read_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("identity.key");
        let made = identity(folder.path(), "identity.key");
        for mode in [0o644, 0o640, 0o606] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(Identity::load_or_create_at(&path).is_err(), "{mode:o}");
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let loaded = Identity::load_or_create_at(&path).unwrap();
        assert_eq!(loaded.public_key(), made.public_key());
    }

    #[test]
    fn decode_hex_reads_what_encode_hex_writes() {
        let bytes = [0x00, 0x7f, 0xab, 0xff];
        assert_eq!(decode_hex(&encode_hex(&bytes)).unwrap(), bytes);
        assert_eq!(decode_hex("ABff").unwrap(), [0xab, 0xff]);
    }

    #[test]
    fn a_frame_over_the_caller_s_limit_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        let ((client_session, _, client_stream), (host_session, _, host_stream)) = connected(
            &identity(folder.path(), "client.key"),
            identity(folder.path(), "host.key"),
        );
        let (_, mut writer) = client_session.split(std::io::empty(), client_stream);
        writer.write_frame(&"x".repeat(2000)).unwrap();
        let (mut reader, _) = host_session.split(host_stream, std::io::sink());
        let refused = reader.read_frame_within::<String>(1024).unwrap_err();
        assert!(refused.to_string().contains("over the 1024-byte limit"));
    }

    #[test]
    fn a_paired_machine_can_send_a_large_file_in_one_frame() {
        let folder = tempfile::tempdir().unwrap();
        let ((client_session, ..), (host_session, ..)) = connected(
            &identity(folder.path(), "client.key"),
            identity(folder.path(), "host.key"),
        );
        let mut wire = Vec::new();
        let (_, mut writer) = client_session.split(std::io::empty(), &mut wire);
        // A string is encoded whole, unlike a list of bytes.
        let text = "x".repeat(65 << 20);
        writer.write_frame(&text).unwrap();
        let (mut reader, _) = host_session.split(wire.as_slice(), std::io::sink());
        let received = reader.read_frame::<String>().unwrap().unwrap();
        assert!(received == text, "the frame changed");
    }

    #[test]
    fn a_plaintext_hello_from_before_encryption_is_answered_in_plaintext() {
        let folder = tempfile::tempdir().unwrap();
        let host = identity(folder.path(), "host.key");
        // A protocol 5 client's Hello, then room for the answer.
        let mut stream = std::io::Cursor::new(vec![2, 0, 0, 0, 0, 5]);
        let error = respond(&mut stream, &host).err().unwrap();
        let not_encrypted = error.downcast_ref::<NotEncrypted>().unwrap();
        assert_eq!(
            not_encrypted.refuse_plaintext_client(&mut stream).unwrap(),
            5
        );
        let answer = &stream.get_ref()[6..];
        let length = u32::from_le_bytes(answer[..4].try_into().unwrap()) as usize;
        let (refused, _): (PlaintextHostMessageForTest, _) =
            postcard::take_from_bytes(&answer[4..4 + length]).unwrap();
        let PlaintextHostMessageForTest::Refused { reason } = refused else {
            panic!("expected Refused");
        };
        assert!(reason.contains("speaks 5"), "{reason}");
    }

    /// Protocol 5's `HostMessage`, as far as `Refused`.
    #[derive(Deserialize)]
    enum PlaintextHostMessageForTest {
        _Welcome {
            _protocol_version: u32,
            _surfaces: Vec<crate::SurfaceInfo>,
        },
        Refused {
            reason: String,
        },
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
        let (mut reader, _) = host_session.split(host_stream, std::io::sink());
        // A frame of about 200 KB, several Noise messages: alternating
        // characters, which runs cannot shorten.
        let mut grid = Grid::blank(100, 200, Rgb::new(1, 2, 3), Rgb::new(4, 5, 6));
        for (index, cell) in grid.cells.iter_mut().enumerate() {
            cell.text = if index % 2 == 0 { 'a' } else { 'b' };
        }
        let message = HostMessage::Grid {
            surface: SurfaceId(1),
            seq: 1,
            frame: crate::frames::Frame::of(&grid),
            title: "big".to_owned(),
        };
        // Written on its own thread: more than the socket buffers, it blocks
        // until the reader below drains it.
        let sent = message.clone();
        let writer = std::thread::Builder::new()
            .name("test-writer".to_owned())
            .spawn(move || {
                let (_, mut writer) = client_session.split(std::io::empty(), client_stream);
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
        {
            let (_, mut writer) = client_session.split(std::io::empty(), &mut encrypted);
            writer
                .write_frame(&ClientMessage::Close {
                    surface: SurfaceId(2),
                })
                .unwrap();
        }
        let last = encrypted.len() - 1;
        encrypted[last] ^= 1;
        client_stream.write_all(&encrypted).unwrap();
        let (mut reader, _) = host_session.split(host_stream, std::io::sink());
        let result = reader.read_frame::<ClientMessage>();
        assert!(result.is_err());
    }
}

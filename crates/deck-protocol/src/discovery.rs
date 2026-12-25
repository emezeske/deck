//! Finding hosts on the local network: a client broadcasts a query to UDP
//! `DISCOVERY_PORT`, and every host listening beyond its own machine
//! answers by unicast with an `Announcement`.
//!
//! Discovery is a hint, never trust. Anyone on the network can answer, and
//! a client connects to what it found through the same Noise handshake,
//! pairing and pinned keys as to an address typed in. The announcement
//! carries the host's full public key, so a client can recognize a host it
//! already pinned at a new address, and show the key before connecting.
//!
//! The messages are a fixed byte layout, not postcard, so that a stranger's
//! bytes are checked by length and magic before anything is read, and the
//! format never changes shape with a Rust type. A query is padded to
//! `QUERY_BYTES`, more than any reply can be, so a host never answers a
//! forged sender with more bytes than it was sent.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// The UDP port queries go to, on every host.
pub const DISCOVERY_PORT: u16 = 7711;

#[must_use]
pub fn port() -> u16 {
    if std::env::var_os("DECK_NETWORK_DEV").is_some() {
        7712
    } else {
        DISCOVERY_PORT
    }
}

/// Marks a Deck discovery message.
const MAGIC: &[u8; 8] = b"DECKDISC";

/// Bumped whenever a discovery message changes shape; a message of another
/// version is ignored.
const VERSION: u8 = 1;

const KIND_QUERY: u8 = 0;
const KIND_ANNOUNCEMENT: u8 = 1;

/// Every query's size. Larger than the largest announcement, which the
/// check after `MAX_ANNOUNCEMENT_BYTES` enforces at compile time.
pub const QUERY_BYTES: usize = 512;

/// The longest machine name an announcement carries, in bytes.
const MAX_NAME_BYTES: usize = 255;

/// A Noise static key's length.
const KEY_BYTES: usize = 32;

/// Magic, version, kind, port, protocol version, key, name length, name.
const MAX_ANNOUNCEMENT_BYTES: usize = 8 + 1 + 1 + 2 + 4 + KEY_BYTES + 1 + MAX_NAME_BYTES;

// A host must never send a forged sender more bytes than it was sent.
const _: () = assert!(MAX_ANNOUNCEMENT_BYTES < QUERY_BYTES);

/// What a host says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announcement {
    /// The host machine's name, as it would show when pairing.
    pub machine: String,
    /// The host's static public key.
    pub public_key: Vec<u8>,
    /// The TCP port it serves clients on.
    pub port: u16,
    /// Its `PROTOCOL_VERSION`, so a client can say a host needs updating
    /// rather than be refused when it connects.
    pub protocol_version: u32,
}

/// A query, padded to `QUERY_BYTES`.
#[must_use]
pub fn query() -> Vec<u8> {
    let mut bytes = Vec::with_capacity(QUERY_BYTES);
    bytes.extend_from_slice(MAGIC);
    bytes.push(VERSION);
    bytes.push(KIND_QUERY);
    bytes.resize(QUERY_BYTES, 0);
    bytes
}

/// Whether bytes a host received are a query it should answer: exactly
/// `QUERY_BYTES` long, with the magic, version and kind.
#[must_use]
pub fn is_query(bytes: &[u8]) -> bool {
    bytes.len() == QUERY_BYTES && header_is(bytes, KIND_QUERY)
}

fn header_is(bytes: &[u8], kind: u8) -> bool {
    bytes.get(..MAGIC.len()) == Some(MAGIC.as_slice())
        && bytes.get(MAGIC.len()) == Some(&VERSION)
        && bytes.get(MAGIC.len() + 1) == Some(&kind)
}

/// An announcement's bytes. A key of the wrong length is refused; a name
/// too long is cut at a character boundary.
pub fn encode_announcement(announcement: &Announcement) -> anyhow::Result<Vec<u8>> {
    if announcement.public_key.len() != KEY_BYTES {
        anyhow::bail!(
            "a public key is {KEY_BYTES} bytes, not {}",
            announcement.public_key.len()
        );
    }
    let full = announcement.machine.as_str();
    let mut end = full.len().min(MAX_NAME_BYTES);
    while !full.is_char_boundary(end) {
        end -= 1;
    }
    let name = &full[..end];
    let mut bytes = Vec::with_capacity(MAX_ANNOUNCEMENT_BYTES);
    bytes.extend_from_slice(MAGIC);
    bytes.push(VERSION);
    bytes.push(KIND_ANNOUNCEMENT);
    bytes.extend_from_slice(&announcement.port.to_be_bytes());
    bytes.extend_from_slice(&announcement.protocol_version.to_be_bytes());
    bytes.extend_from_slice(&announcement.public_key);
    bytes.push(u8::try_from(name.len()).expect("the name was cut to MAX_NAME_BYTES, under 256"));
    bytes.extend_from_slice(name.as_bytes());
    Ok(bytes)
}

/// Reads an announcement from bytes a client received, or `None` for
/// anything that is not exactly one: a stranger's bytes never panic or
/// read past their end.
#[must_use]
pub fn decode_announcement(bytes: &[u8]) -> Option<Announcement> {
    if !header_is(bytes, KIND_ANNOUNCEMENT) {
        return None;
    }
    let mut rest = bytes.get(MAGIC.len() + 2..)?;
    let mut take = |count: usize| -> Option<&[u8]> {
        let (taken, remaining) = rest.split_at_checked(count)?;
        rest = remaining;
        Some(taken)
    };
    let port = u16::from_be_bytes(take(2)?.try_into().ok()?);
    let protocol_version = u32::from_be_bytes(take(4)?.try_into().ok()?);
    let public_key = take(KEY_BYTES)?.to_vec();
    let name_length = usize::from(*take(1)?.first()?);
    let machine = std::str::from_utf8(take(name_length)?).ok()?.to_owned();
    if !rest.is_empty() {
        return None;
    }
    Some(Announcement {
        machine,
        public_key,
        port,
        protocol_version,
    })
}

/// Asks the local network where the machine with this key is.
pub fn find(key: &str) -> anyhow::Result<SocketAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    socket.send_to(&query(), (Ipv4Addr::BROADCAST, port()))?;
    let until = Instant::now() + Duration::from_millis(650);
    let mut bytes = [0; QUERY_BYTES];
    while Instant::now() < until {
        socket.set_read_timeout(Some(Duration::from_millis(200)))?;
        match socket.recv_from(&mut bytes) {
            Ok((n, from)) => {
                if let Some(found) = decode_announcement(&bytes[..n])
                    && crate::secure::key_to_hex(&found.public_key) == key
                {
                    return Ok(SocketAddr::new(from.ip(), found.port));
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("paired host not discovered")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announcement(machine: &str) -> Announcement {
        Announcement {
            machine: machine.to_owned(),
            public_key: (0..32).collect(),
            port: 7711,
            protocol_version: 7,
        }
    }

    /// A small deterministic generator (xorshift64), so the fuzz cases are
    /// the same on every run and machine.
    struct Bytes(u64);

    impl Bytes {
        fn next(&mut self) -> u8 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0.to_le_bytes()[0]
        }

        fn fill(&mut self, length: usize) -> Vec<u8> {
            (0..length).map(|_| self.next()).collect()
        }
    }

    #[test]
    fn an_announcement_round_trips() {
        let sent = announcement("wintermute");
        let decoded = decode_announcement(&encode_announcement(&sent).unwrap()).unwrap();
        assert_eq!(decoded, sent);
    }

    #[test]
    fn a_query_is_recognized_and_nothing_else_is() {
        assert!(is_query(&query()));
        let mut short = query();
        short.pop();
        assert!(!is_query(&short));
        let mut other_version = query();
        other_version[8] = VERSION + 1;
        assert!(!is_query(&other_version));
        let reply = encode_announcement(&announcement("x")).unwrap();
        assert!(!is_query(&reply));
        assert!(decode_announcement(&query()).is_none());
    }

    #[test]
    fn no_announcement_is_larger_than_the_query_that_asked_for_it() {
        let longest = encode_announcement(&announcement(&"\u{e9}".repeat(1000))).unwrap();
        assert!(longest.len() <= MAX_ANNOUNCEMENT_BYTES);
        // The name was cut whole characters at a time and still decodes.
        let decoded = decode_announcement(&longest).unwrap();
        assert!(
            decoded
                .machine
                .chars()
                .all(|character| character == '\u{e9}')
        );
        assert!(decoded.machine.len() <= MAX_NAME_BYTES);
    }

    #[test]
    fn a_key_of_the_wrong_length_is_refused() {
        let mut bad = announcement("x");
        bad.public_key.pop();
        assert!(encode_announcement(&bad).is_err());
    }

    #[test]
    fn random_and_truncated_bytes_never_panic() {
        let mut random = Bytes(0x9e37_79b9_7f4a_7c15);
        let valid = encode_announcement(&announcement("wintermute")).unwrap();
        for length in 0..=valid.len() {
            let truncated = &valid[..length];
            assert_eq!(
                decode_announcement(truncated).is_some(),
                length == valid.len()
            );
            assert!(!is_query(truncated));
        }
        let mut longer = valid.clone();
        longer.push(0);
        assert!(decode_announcement(&longer).is_none());
        for _ in 0..20_000 {
            let length = usize::from(random.next()) * 3;
            let mut bytes = random.fill(length);
            // Half the cases start like a real message, so the reads past
            // the header get exercised too.
            if random.next().is_multiple_of(2) && bytes.len() >= 10 {
                bytes[..8].copy_from_slice(MAGIC);
                bytes[8] = VERSION;
                bytes[9] = KIND_ANNOUNCEMENT;
            }
            if let Some(decoded) = decode_announcement(&bytes) {
                assert_eq!(decoded.public_key.len(), KEY_BYTES);
            }
            assert!(!is_query(&bytes) || bytes.len() == QUERY_BYTES);
        }
    }
}

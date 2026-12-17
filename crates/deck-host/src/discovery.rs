//! The host's half of discovery (`deck_protocol::discovery`): it answers
//! each well-formed query with its announcement, by unicast to the sender.
//!
//! Anyone on the network can send queries, as fast as they like, and can
//! forge the sender to aim replies at someone else. So a reply goes only to
//! an exact query (whose size bounds the reply's), replies are rationed
//! across all senders, and nothing is logged per packet. A host listening
//! on loopback only is reachable from no other machine and announces
//! nothing.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use deck_protocol::discovery::{Announcement, QUERY_BYTES, encode_announcement, is_query};

/// The most replies sent in `REPLY_WINDOW`, to all senders together: far
/// more than a few clients looking every 2 s need, and little use to
/// anyone flooding.
const MAX_REPLIES: usize = 20;
const REPLY_WINDOW: Duration = Duration::from_secs(1);

/// How long to wait after a failed receive before the next, so a socket
/// that keeps failing does not spin.
const ERROR_PAUSE: Duration = Duration::from_millis(100);

/// Whether a host listening on `address` announces itself.
pub(crate) fn announces(address: SocketAddr) -> bool {
    !address.ip().is_loopback()
}

/// Binds the discovery port and answers queries on a thread of its own for
/// the rest of the host's life, as the listener serves clients.
pub(crate) fn start(announcement: &Announcement) -> anyhow::Result<()> {
    let port = deck_protocol::discovery::port();
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))
        .with_context(|| format!("listening for discovery on UDP port {port}"))?;
    let reply = encode_announcement(announcement).context("encoding the announcement")?;
    std::thread::Builder::new()
        .name("discovery".to_owned())
        .spawn(move || answer_queries(&socket, &reply))
        .context("starting the discovery thread")?;
    Ok(())
}

fn answer_queries(socket: &UdpSocket, reply: &[u8]) {
    let mut limit = ReplyLimit::default();
    let mut failing = false;
    loop {
        match answer_one(socket, reply, &mut limit, Instant::now()) {
            Ok(()) => failing = false,
            Err(error) => {
                // Logged when it starts failing, not on every failure.
                if !failing {
                    tracing::warn!(%error, "discovery could not receive");
                    failing = true;
                }
                std::thread::sleep(ERROR_PAUSE);
            }
        }
    }
}

/// Receives one datagram and answers it if it is a query and the ration
/// allows. A failed send is the sender's problem (a forged or vanished
/// address) and is dropped silently; only a failed receive is an error.
fn answer_one(
    socket: &UdpSocket,
    reply: &[u8],
    limit: &mut ReplyLimit,
    now: Instant,
) -> std::io::Result<()> {
    // One byte longer than a query, so a longer datagram is seen as longer
    // rather than cut to a query's size.
    let mut buffer = [0_u8; QUERY_BYTES + 1];
    let (length, sender) = socket.recv_from(&mut buffer)?;
    if !is_query(&buffer[..length]) || !limit.allow(now) {
        return Ok(());
    }
    if let Err(error) = socket.send_to(reply, sender) {
        tracing::trace!(%error, "could not answer a discovery query");
    }
    Ok(())
}

/// At most `MAX_REPLIES` in any `REPLY_WINDOW`, counted in fixed windows.
#[derive(Default)]
struct ReplyLimit {
    window_start: Option<Instant>,
    sent: usize,
}

impl ReplyLimit {
    fn allow(&mut self, now: Instant) -> bool {
        let expired = self
            .window_start
            .is_none_or(|start| now.duration_since(start) >= REPLY_WINDOW);
        if expired {
            self.window_start = Some(now);
            self.sent = 0;
        }
        if self.sent >= MAX_REPLIES {
            return false;
        }
        self.sent += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use deck_protocol::discovery::{decode_announcement, query};

    use super::*;

    fn announcement() -> Announcement {
        Announcement {
            machine: "wintermute".to_owned(),
            public_key: vec![7; 32],
            port: 7711,
            protocol_version: 7,
        }
    }

    /// A host socket and a client socket on loopback, on ports of their own.
    fn sockets() -> (UdpSocket, UdpSocket) {
        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        (host, client)
    }

    #[test]
    fn a_query_gets_the_announcement_and_anything_else_gets_nothing() {
        let (host, client) = sockets();
        let host_address = host.local_addr().unwrap();
        let reply = encode_announcement(&announcement()).unwrap();
        let mut limit = ReplyLimit::default();

        client.send_to(&query(), host_address).unwrap();
        answer_one(&host, &reply, &mut limit, Instant::now()).unwrap();
        let mut received = [0_u8; 1024];
        let (length, from) = client.recv_from(&mut received).unwrap();
        assert_eq!(from, host_address);
        assert_eq!(
            decode_announcement(&received[..length]),
            Some(announcement())
        );

        let mut longer = query();
        longer.push(0);
        for bytes in [b"hello".to_vec(), longer, reply.clone()] {
            client.send_to(&bytes, host_address).unwrap();
            answer_one(&host, &reply, &mut limit, Instant::now()).unwrap();
            assert!(client.recv_from(&mut received).is_err(), "{bytes:?}");
        }
    }

    #[test]
    fn replies_are_rationed_across_all_senders() {
        let mut limit = ReplyLimit::default();
        let start = Instant::now();
        let allowed = (0..MAX_REPLIES * 3).filter(|_| limit.allow(start)).count();
        assert_eq!(allowed, MAX_REPLIES);
        assert!(limit.allow(start + REPLY_WINDOW));
    }

    #[test]
    fn only_a_host_reachable_from_other_machines_announces() {
        assert!(!announces("127.0.0.1:7711".parse().unwrap()));
        assert!(!announces("[::1]:7711".parse().unwrap()));
        assert!(announces("0.0.0.0:7711".parse().unwrap()));
        assert!(announces("192.168.86.246:7711".parse().unwrap()));
    }
}

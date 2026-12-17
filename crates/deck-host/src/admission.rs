//! What a connection may cost the host before it is known to be trusted.
//! Anyone on the network can connect to a host listening on every
//! interface, so until a connection has finished the handshake and said
//! hello as this machine or a paired one, it gets a deadline, and only a
//! few such connections from other machines run at once.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How long a connecting machine has to finish the handshake and say hello,
/// in all: a per-read timeout alone would let a machine sending a byte at a
/// time hold a thread for hours.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The most connections from other machines still in the handshake at once.
/// Connections from this machine are not counted, so a stranger filling
/// these never locks out the host's own client.
const MAX_UNTRUSTED: usize = 32;

/// A socket whose reads fail once a deadline passes, until it is lifted.
pub(crate) struct DeadlineStream {
    stream: TcpStream,
    deadline: Option<Instant>,
}

impl DeadlineStream {
    pub(crate) fn new(stream: TcpStream, deadline: Instant) -> Self {
        Self {
            stream,
            deadline: Some(deadline),
        }
    }

    /// Lifts the deadline: the connection is trusted, and a client may stay
    /// quiet as long as it likes.
    pub(crate) fn lift_deadline(&mut self) -> std::io::Result<()> {
        self.deadline = None;
        self.stream.set_read_timeout(None)
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if let Some(deadline) = self.deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            // A zero timeout is refused by the OS, and means the time is up.
            if remaining.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the handshake took too long",
                ));
            }
            self.stream.set_read_timeout(Some(remaining))?;
        }
        self.stream.read(buffer)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// Counts the connections from other machines that are not trusted yet.
#[derive(Clone, Default)]
pub(crate) struct UntrustedConnections(Arc<AtomicUsize>);

/// One untrusted connection's place, given back when it is dropped: when
/// the connection is trusted, or ends.
pub(crate) struct Place(Arc<AtomicUsize>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) enum Admission {
    /// From this machine, which is not counted.
    Local,
    Untrusted(Place),
    /// Every place is taken.
    Full,
}

impl UntrustedConnections {
    pub(crate) fn admit(&self, peer: SocketAddr) -> Admission {
        if peer.ip().to_canonical().is_loopback() {
            return Admission::Local;
        }
        match self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_UNTRUSTED).then_some(count + 1)
            }) {
            Ok(_) => Admission::Untrusted(Place(Arc::clone(&self.0))),
            Err(_) => Admission::Full,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn a_trickle_of_bytes_does_not_outlast_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut sender = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let mut stream = DeadlineStream::new(accepted, Instant::now() + Duration::from_millis(300));
        let started = Instant::now();
        let trickle = std::thread::Builder::new()
            .name("test-trickle".to_owned())
            .spawn(move || {
                // A byte every 100 ms, each well inside a per-read timeout.
                for _ in 0..20 {
                    if sender.write_all(&[0]).is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .unwrap();
        let mut message = [0_u8; 64];
        let error = stream.read_exact(&mut message).unwrap_err();
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(stream);
        trickle.join().unwrap();
    }

    #[test]
    fn other_machines_get_a_few_places_and_this_one_is_never_counted() {
        let connections = UntrustedConnections::default();
        let remote: SocketAddr = "192.168.1.20:5000".parse().unwrap();
        let places: Vec<Admission> = (0..MAX_UNTRUSTED)
            .map(|_| connections.admit(remote))
            .collect();
        assert!(
            places
                .iter()
                .all(|place| matches!(place, Admission::Untrusted(_)))
        );
        assert!(matches!(connections.admit(remote), Admission::Full));
        for local in ["127.0.0.1:5000", "[::ffff:127.0.0.1]:5000", "[::1]:5000"] {
            assert!(matches!(
                connections.admit(local.parse().unwrap()),
                Admission::Local
            ));
        }
        drop(places);
        assert!(matches!(connections.admit(remote), Admission::Untrusted(_)));
    }
}

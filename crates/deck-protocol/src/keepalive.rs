//! TCP keepalive on every client-host connection, set on both ends.
//!
//! An idle connection carries nothing, so without probes neither side ever
//! learns that the other vanished without closing (a host losing power, a
//! laptop moving to another network): the client would show a dead host as
//! connected until TCP gave up on some later write, minutes on. With these
//! settings the operating system probes an idle connection after
//! `KEEPALIVE_IDLE` and ends it after `KEEPALIVE_PROBES` unanswered probes
//! `KEEPALIVE_INTERVAL` apart, about 25 s in all, and the blocked read
//! returns an error: the client then reconnects, and the host drops the
//! client. Probes are tiny and only flow while the connection is quiet.

use std::net::TcpStream;
use std::time::Duration;

use socket2::{SockRef, TcpKeepalive};

/// How long a connection may sit idle before the first probe.
pub const KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
/// The time between unanswered probes.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
/// How many unanswered probes end the connection.
pub const KEEPALIVE_PROBES: u32 = 3;

/// Turns keepalive on for `stream` with Deck's settings.
pub fn enable(stream: &TcpStream) -> std::io::Result<()> {
    let settings = TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(KEEPALIVE_PROBES);
    SockRef::from(stream).set_tcp_keepalive(&settings)
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn the_settings_take_effect_on_the_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let socket = SockRef::from(&stream);
        assert!(!socket.keepalive().unwrap());
        enable(&stream).unwrap();
        assert!(socket.keepalive().unwrap());
        assert_eq!(socket.tcp_keepalive_retries().unwrap(), KEEPALIVE_PROBES);
        // Windows sets the idle time and the interval but offers no way to
        // read either back.
        #[cfg(not(windows))]
        {
            assert_eq!(socket.tcp_keepalive_interval().unwrap(), KEEPALIVE_INTERVAL);
            assert_eq!(socket.tcp_keepalive_time().unwrap(), KEEPALIVE_IDLE);
        }
    }
}

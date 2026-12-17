//! The hosts a client shows, one window each: which host windows are open
//! (so a restart reopens them), where each keeps its own layout and window
//! state, and finding hosts on the network (`deck_protocol::discovery`).
//!
//! A host is known by its key, wherever it answers: the same machine may
//! answer discovery from several networks (a virtual adapter's, say), and
//! its address may change. The window for this machine's own host keeps
//! its state where it always has, in the client folder itself.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use deck_protocol::discovery::{Announcement, QUERY_BYTES, decode_announcement, port, query};
use deck_protocol::paths;
use serde::{Deserialize, Serialize};

/// An open window on another machine's host, saved so a restart reopens it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct HostWindow {
    #[serde(default)]
    pub(crate) project: Option<deck_protocol::control::Checkout>,
    /// The host's key in hex.
    pub(crate) key: String,
    /// Its machine name, for the window's title.
    pub(crate) machine: String,
    /// The addresses to try, in order: the one that last answered first.
    pub(crate) addresses: Vec<String>,
}

fn windows_path() -> anyhow::Result<PathBuf> {
    Ok(paths::client_dir()?.join("project-windows.json"))
}

/// The host folder of the client's state for a host's window: its layout
/// and window bounds.
pub(crate) fn state_folder(key: &str) -> anyhow::Result<PathBuf> {
    if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        anyhow::bail!("invalid host key in the saved window");
    }
    Ok(paths::client_dir()?.join("hosts").join(key))
}

/// The host windows open when the client last ran.
pub(crate) fn open_windows() -> anyhow::Result<Option<Vec<HostWindow>>> {
    let path = windows_path()?;
    if !path.try_exists()? {
        return Ok(None);
    }
    read_windows(&path).map(Some)
}

fn read_windows(path: &Path) -> anyhow::Result<Vec<HostWindow>> {
    match std::fs::read_to_string(path) {
        Ok(json) => {
            serde_json::from_str(&json).with_context(|| format!("parsing {}", path.display()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Records a host window as open, replacing the entry for the same host.
pub(crate) fn remember_window(window: &HostWindow) -> anyhow::Result<()> {
    let path = windows_path()?;
    let mut windows = read_windows(&path)?;
    with_window(&mut windows, window);
    write_windows(&path, &windows)
}

/// Records the machine name of the host window with this key, once the host
/// has given it (a window opened by a typed address starts with that
/// address as its name).
pub(crate) fn rename_window(key: &str, machine: &str) -> anyhow::Result<()> {
    let path = windows_path()?;
    let mut windows = read_windows(&path)?;
    let Some(window) = windows.iter_mut().find(|window| window.key == key) else {
        return Ok(());
    };
    machine.clone_into(&mut window.machine);
    write_windows(&path, &windows)
}

/// Records that the window for the host with this key was closed.
pub(crate) fn forget_window(key: &str, project: Option<&str>) -> anyhow::Result<()> {
    let path = windows_path()?;
    let mut windows = read_windows(&path)?;
    if !without_window(&mut windows, key, project) {
        return Ok(());
    }
    write_windows(&path, &windows)
}

/// Removes the host's window; returns whether there was one.
fn without_window(windows: &mut Vec<HostWindow>, key: &str, project: Option<&str>) -> bool {
    let before = windows.len();
    windows.retain(|window| window.key != key || window.project_id() != project);
    windows.len() != before
}

impl HostWindow {
    fn project_id(&self) -> Option<&str> {
        self.project.as_ref().map(|p| p.project.id.as_str())
    }
}

fn with_window(windows: &mut Vec<HostWindow>, window: &HostWindow) {
    match windows
        .iter_mut()
        .find(|known| known.key == window.key && known.project_id() == window.project_id())
    {
        Some(known) => window.clone_into(known),
        None => windows.push(window.clone()),
    }
}

fn write_windows(path: &Path, windows: &[HostWindow]) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(windows).context("encoding the open host windows")?;
    paths::write_atomically(path, &json)
}

/// A host found on the network: its announcement, and every address it
/// answered from, in the order it answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FoundHost {
    pub(crate) announcement: Announcement,
    pub(crate) addresses: Vec<String>,
}

/// How long each socket is waited on in turn while answers come in.
const POLL: Duration = Duration::from_millis(20);

/// The most answers one look keeps. Anyone on the network can answer, as
/// often as they like and under as many keys: this bounds the work and the
/// list it makes, far above a real network's few hosts.
const MAX_ANSWERS: usize = 256;

/// A documentation address (TEST-NET-1) that a UDP socket can be connected
/// to, which sends nothing, to learn which local address the default route
/// would use.
const ROUTE_PROBE: (Ipv4Addr, u16) = (Ipv4Addr::new(192, 0, 2, 1), 9);

/// Broadcasts a discovery query and gathers the answers that arrive within
/// `wait`, one entry per host key.
///
/// Windows sends a broadcast to 255.255.255.255 out of one adapter only,
/// which may be a virtual one (Hyper-V's), so the query also goes from a
/// socket bound to the default route's address, to 255.255.255.255 and to
/// that address's /24 broadcast (a guess at its subnet: std cannot list
/// adapters or their masks). The unbound socket stays for the other
/// adapters. Answers from every socket are merged.
pub(crate) fn discover(wait: Duration) -> anyhow::Result<Vec<FoundHost>> {
    let unbound = broadcast_socket(Ipv4Addr::UNSPECIFIED)?;
    unbound
        .send_to(&query(), (Ipv4Addr::BROADCAST, port()))
        .context("broadcasting a discovery query")?;
    // In rank order: answers to the socket on the default route's address
    // come first, so a host's address on this machine's own network is
    // listed and tried before one on a virtual adapter that answered
    // sooner.
    let mut sockets = Vec::new();
    // Best effort on top of the broadcast above, which works on its own on
    // Linux and macOS: a machine with no route has no such address.
    if let Some(local) = default_route_address() {
        match broadcast_socket(local) {
            Ok(socket) => {
                for target in [Ipv4Addr::BROADCAST, subnet_broadcast(local)] {
                    if let Err(error) = socket.send_to(&query(), (target, port())) {
                        tracing::debug!(%error, %target, "could not send a discovery query");
                    }
                }
                sockets.push(socket);
            }
            Err(error) => tracing::debug!(
                error = format!("{error:#}"),
                "could not bind discovery to the default route's address"
            ),
        }
    }
    sockets.push(unbound);
    let deadline = Instant::now() + wait;
    let mut answers: Vec<(usize, SocketAddr, Announcement)> = Vec::new();
    // Larger than any announcement, so none is cut short.
    let mut buffer = [0_u8; QUERY_BYTES];
    'gather: loop {
        for (rank, socket) in sockets.iter().enumerate() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break 'gather;
            }
            socket
                .set_read_timeout(Some(left.min(POLL)))
                .context("setting the discovery timeout")?;
            match socket.recv_from(&mut buffer) {
                Ok((length, sender)) => {
                    if answers.len() < MAX_ANSWERS
                        && let Some(announcement) = decode_announcement(&buffer[..length])
                    {
                        answers.push((rank, sender, announcement));
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            // Windows reports an unreachable port from an
                            // earlier send on the next receive; the other
                            // answers are still coming.
                            | std::io::ErrorKind::ConnectionReset
                    ) => {}
                Err(error) => return Err(error).context("receiving discovery answers"),
            }
        }
    }
    Ok(ranked(answers))
}

/// The answers as found hosts: by socket rank first, then as they arrived
/// (a stable sort), so each host's preferred address comes first.
fn ranked(mut answers: Vec<(usize, SocketAddr, Announcement)>) -> Vec<FoundHost> {
    answers.sort_by_key(|(rank, _, _)| *rank);
    let mut found = Vec::new();
    for (_, sender, announcement) in answers {
        merge(&mut found, sender, announcement);
    }
    found
}

/// The machine name the host at `address` announces, asked by a discovery
/// query sent to it alone: for a window opened by a typed address, which
/// knows no name until the host gives one. Only an announcement with the
/// host's key (`key`, in hex) counts. `None` when none comes within `wait`.
pub(crate) fn machine_name_at(address: &str, key: &str, wait: Duration) -> Option<String> {
    use std::net::ToSocketAddrs as _;
    let target = address.to_socket_addrs().ok()?.next()?;
    let unspecified: std::net::IpAddr = if target.is_ipv4() {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        std::net::Ipv6Addr::UNSPECIFIED.into()
    };
    let socket = UdpSocket::bind((unspecified, 0)).ok()?;
    socket
        .send_to(&query(), SocketAddr::new(target.ip(), port()))
        .ok()?;
    let deadline = Instant::now() + wait;
    let mut buffer = [0_u8; QUERY_BYTES];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        socket.set_read_timeout(Some(left)).ok()?;
        let (length, _) = socket.recv_from(&mut buffer).ok()?;
        if let Some(announcement) = decode_announcement(&buffer[..length])
            && deck_protocol::secure::key_to_hex(&announcement.public_key) == key
        {
            return Some(announcement.machine);
        }
    }
}

fn broadcast_socket(address: Ipv4Addr) -> anyhow::Result<UdpSocket> {
    let socket = UdpSocket::bind((address, 0))
        .with_context(|| format!("opening a UDP socket on {address}"))?;
    socket
        .set_broadcast(true)
        .context("allowing broadcasts on the discovery socket")?;
    Ok(socket)
}

/// The local IPv4 address the default route leaves from, if there is one.
pub(crate) fn default_route_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(ROUTE_PROBE).ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(address) if !address.is_unspecified() && !address.is_loopback() => {
            Some(address)
        }
        _ => None,
    }
}

/// The broadcast address of `address`'s /24: a guess, since the real mask
/// is not known without listing adapters, and a home network's usual one.
fn subnet_broadcast(address: Ipv4Addr) -> Ipv4Addr {
    let [first, second, third, _] = address.octets();
    Ipv4Addr::new(first, second, third, 255)
}

/// Adds an answer to what was found: a host already found by key gains the
/// address (at the end, so the first to answer stays first).
fn merge(found: &mut Vec<FoundHost>, sender: SocketAddr, announcement: Announcement) {
    let address = SocketAddr::new(sender.ip(), announcement.port).to_string();
    match found
        .iter_mut()
        .find(|host| host.announcement.public_key == announcement.public_key)
    {
        Some(host) => {
            if !host.addresses.contains(&address) {
                host.addresses.push(address);
            }
            // The name and version of the last answer merged (the last in
            // rank order, then arrival), which a host that
            // restarted may have changed.
            host.announcement = announcement;
        }
        None => found.push(FoundHost {
            announcement,
            addresses: vec![address],
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announcement(key: u8, machine: &str) -> Announcement {
        Announcement {
            machine: machine.to_owned(),
            public_key: vec![key; 32],
            port: 7711,
            protocol_version: 7,
        }
    }

    #[test]
    fn answers_are_merged_by_key_keeping_every_address_in_order() {
        let mut found = Vec::new();
        merge(
            &mut found,
            "192.168.86.245:7711".parse().unwrap(),
            announcement(1, "GLADOS"),
        );
        merge(
            &mut found,
            "192.168.86.246:7711".parse().unwrap(),
            announcement(2, "wintermute"),
        );
        merge(
            &mut found,
            "172.27.240.1:7711".parse().unwrap(),
            announcement(1, "GLADOS"),
        );
        merge(
            &mut found,
            "192.168.86.245:7711".parse().unwrap(),
            announcement(1, "GLADOS"),
        );
        assert_eq!(found.len(), 2);
        assert_eq!(
            found[0].addresses,
            vec!["192.168.86.245:7711", "172.27.240.1:7711"]
        );
        assert_eq!(found[1].addresses, vec!["192.168.86.246:7711"]);
    }

    #[test]
    fn answers_on_the_default_route_come_first_whatever_arrived_first() {
        let found = ranked(vec![
            (
                1,
                "172.27.240.1:7711".parse().unwrap(),
                announcement(1, "GLADOS"),
            ),
            (
                1,
                "192.168.86.246:7711".parse().unwrap(),
                announcement(2, "wintermute"),
            ),
            (
                0,
                "192.168.86.245:7711".parse().unwrap(),
                announcement(1, "GLADOS"),
            ),
        ]);
        assert_eq!(found[0].announcement.machine, "GLADOS");
        assert_eq!(
            found[0].addresses,
            vec!["192.168.86.245:7711", "172.27.240.1:7711"]
        );
        assert_eq!(found[1].addresses, vec!["192.168.86.246:7711"]);
    }

    #[test]
    fn the_subnet_guess_is_the_address_s_slash_24() {
        assert_eq!(
            subnet_broadcast(Ipv4Addr::new(192, 168, 86, 245)),
            Ipv4Addr::new(192, 168, 86, 255)
        );
    }

    #[test]
    fn the_announced_port_is_used_with_the_sender_s_address() {
        let mut found = Vec::new();
        let mut moved = announcement(1, "dev");
        moved.port = 7712;
        merge(&mut found, "10.0.0.5:7711".parse().unwrap(), moved);
        assert_eq!(found[0].addresses, vec!["10.0.0.5:7712"]);
    }

    #[test]
    fn a_saved_window_cannot_redirect_layout_writes_outside_the_host_folder() {
        assert!(state_folder("../other").is_err());
    }

    #[test]
    fn a_window_is_remembered_once_per_host_and_forgotten() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("windows.json");
        let mut windows = read_windows(&path).unwrap();
        assert_eq!(windows, Vec::new());
        let first = HostWindow {
            project: None,
            key: "ab".repeat(32),
            machine: "GLADOS".to_owned(),
            addresses: vec!["192.168.86.245:7711".to_owned()],
        };
        with_window(&mut windows, &first);
        let moved = HostWindow {
            addresses: vec!["192.168.86.99:7711".to_owned()],
            ..first.clone()
        };
        with_window(&mut windows, &moved);
        write_windows(&path, &windows).unwrap();
        let mut saved = read_windows(&path).unwrap();
        assert_eq!(saved, vec![moved]);
        assert!(without_window(&mut saved, &first.key, None));
        assert!(!without_window(&mut saved, &first.key, None));
        assert_eq!(saved, Vec::new());
    }
}

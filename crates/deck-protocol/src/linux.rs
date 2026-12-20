//! Desktop availability for the launcher and the installed host.
use anyhow::Context as _;
use socket2::{Domain, SockAddr, Socket, Type};
use std::{ffi::OsStr, path::Path};

/// GPUI selects Wayland ahead of DISPLAY and panics on a failed connect.
/// A supervisor can outlive the desktop, including the socket's listener.
/// This is a preflight check only. Update health still requires a live GUI.
pub fn check_desktop() -> anyhow::Result<()> {
    check_display(
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
        std::env::var_os("XDG_RUNTIME_DIR").as_deref(),
        std::env::var_os("WAYLAND_SOCKET").as_deref(),
    )
}

fn check_display(
    display: Option<&OsStr>,
    runtime: Option<&OsStr>,
    inherited: Option<&OsStr>,
) -> anyhow::Result<()> {
    let Some(display) = display.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    // GPUI falls back to the path for a malformed or closed descriptor.
    if let Some(fd) = inherited
        .and_then(OsStr::to_str)
        .and_then(|s| s.parse::<i32>().ok())
        && connected(fd)
    {
        return Ok(());
    }
    let mut path = std::path::PathBuf::from(display);
    if path.is_relative() {
        let runtime = runtime
            .filter(|s| !s.is_empty())
            .context("missing Wayland runtime directory")?;
        path = Path::new(runtime).join(path);
    }
    connect(&path).with_context(|| {
        format!(
            "Sign in to the Linux desktop. Cannot reach Wayland at {}",
            path.display()
        )
    })
}

fn connected(fd: i32) -> bool {
    let mut address = libc::sockaddr {
        sa_family: 0,
        sa_data: [0; 14],
    };
    let mut len =
        libc::socklen_t::try_from(size_of::<libc::sockaddr>()).expect("sockaddr fits socklen_t");
    // SAFETY: getpeername writes at most len bytes to address, never
    // owns the descriptor and returns an error for closed descriptors.
    let result = unsafe { libc::getpeername(fd, &raw mut address, &raw mut len) };
    result == 0 && i32::from(address.sa_family) == libc::AF_UNIX
}

fn connect(path: &Path) -> std::io::Result<()> {
    // A wedged compositor can fill the listen queue. Do not block the
    // supervisor, which also owns host restarts and rollback.
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    socket.connect(&SockAddr::unix(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{
        fd::AsRawFd as _,
        unix::net::{UnixListener, UnixStream},
    };

    #[test]
    fn wayland_logout_can_leave_a_stale_socket() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("wayland-0");
        let check = |socket: Option<&OsStr>| {
            check_display(path.file_name(), Some(folder.path().as_os_str()), socket)
        };
        assert!(check(None).is_err());
        let listener = UnixListener::bind(&path).unwrap();
        check(None).unwrap();
        drop(listener);
        assert!(path.exists());
        for value in ["", "bad", "-1", "2147483647"] {
            assert_eq!(
                check(Some(OsStr::new(value)))
                    .unwrap_err()
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .kind(),
                std::io::ErrorKind::ConnectionRefused
            );
        }
        let (socket, _peer) = UnixStream::pair().unwrap();
        check(Some(OsStr::new(&socket.as_raw_fd().to_string()))).unwrap();
        assert!(check_display(path.file_name(), Some(OsStr::new("")), None).is_err());
        std::fs::remove_file(&path).unwrap();
        let _new_listener = UnixListener::bind(&path).unwrap();
        check_display(Some(path.as_os_str()), None, None).unwrap();
    }
}

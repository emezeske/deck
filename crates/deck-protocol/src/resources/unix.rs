use std::{fs::File, os::fd::AsRawFd as _};

/// In a dedicated wrapper only. Keep the kernel lock live in the child
/// if the wrapper is terminated during execution.
pub fn protect(ticket: &File) -> anyhow::Result<()> {
    // SAFETY: The ticket owns this open descriptor across exec.
    if unsafe { libc::fcntl(ticket.as_raw_fd(), libc::F_SETFD, 0) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

//! One host per state folder. Two hosts on one folder would each restore
//! every saved surface, so each agent session would run twice (two Claude
//! Codes resuming one `--session-id`), and both would write the same
//! `state.json`. A host therefore holds an exclusive lock on
//! `host/host.lock` for its whole life, taken before anything is restored,
//! and a second host refuses to start.
//!
//! The lock is the operating system's (`File::try_lock`: `flock` on Unix,
//! `LockFileEx` on Windows), held by the open file: it goes when the
//! process does, however it ends, so a crashed host never blocks the next.
//! It must stay a lock on a std `File`: std opens files close-on-exec on
//! Unix and not inheritable on Windows, so the terminals, agents and Neovims
//! the host starts never hold it, and one that outlives a killed host does
//! not keep the next from starting.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context as _;

/// How long a starting host waits for the lock: the old host of a restart
/// (`cargo xtask install --restart`, `cargo xtask dev`) may still be
/// exiting.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// The held lock; dropping it releases it.
pub(crate) struct HostLock {
    _file: File,
}

/// Takes the lock for `folder` (the host state folder), waiting up to
/// `LOCK_WAIT` for a host that is exiting.
pub(crate) fn acquire(folder: &Path) -> anyhow::Result<HostLock> {
    acquire_within(folder, LOCK_WAIT)
}

fn acquire_within(folder: &Path, wait: Duration) -> anyhow::Result<HostLock> {
    std::fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    let path = folder.join("host.lock");
    let file = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(HostLock { _file: file }),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => {
                // The holder writes host.pid right after taking the lock,
                // so this names it; a file that is not a process id is left
                // out rather than shown.
                let running = std::fs::read_to_string(folder.join("host.pid"))
                    .ok()
                    .and_then(|pid| pid.trim().parse::<u32>().ok())
                    .map_or_else(String::new, |pid| format!(" (process {pid})"));
                anyhow::bail!(
                    "another deck-host is already running with its state in {}{running}; only one may, or every saved surface and agent session would run twice",
                    folder.display()
                );
            }
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("locking {}", path.display()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A lock expected to be free is taken with `acquire`, which waits:
    // another test's child process holds a copy of every open file of this
    // process between its fork and exec, lock files included, for a moment.

    #[test]
    fn a_second_lock_on_one_folder_is_refused_until_the_first_is_dropped() {
        let folder = tempfile::tempdir().unwrap();
        let first = acquire(folder.path()).unwrap();
        std::fs::write(folder.path().join("host.pid"), "1234\n").unwrap();
        let refused = format!(
            "{:#}",
            acquire_within(folder.path(), Duration::ZERO).err().unwrap()
        );
        assert!(
            refused.contains("another deck-host is already running"),
            "{refused}"
        );
        assert!(refused.contains("(process 1234)"), "{refused}");
        std::fs::write(folder.path().join("host.pid"), "not a process id").unwrap();
        let refused = format!(
            "{:#}",
            acquire_within(folder.path(), Duration::ZERO).err().unwrap()
        );
        assert!(!refused.contains("process"), "{refused}");
        drop(first);
        acquire(folder.path()).unwrap();
    }

    #[test]
    fn a_lock_released_while_waiting_is_taken() {
        let folder = tempfile::tempdir().unwrap();
        let first = acquire(folder.path()).unwrap();
        let releaser = std::thread::Builder::new()
            .name("releaser".to_owned())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                drop(first);
            })
            .unwrap();
        acquire(folder.path()).unwrap();
        releaser.join().unwrap();
    }

    /// A child the host started keeps running after the host ends (an agent
    /// that ignores the hangup, say); it must not keep the lock.
    #[test]
    fn a_child_process_does_not_hold_the_lock() {
        struct Killed(std::process::Child);
        impl Drop for Killed {
            fn drop(&mut self) {
                let _killed = self.0.kill().is_err();
                let _reaped = self.0.wait().is_err();
            }
        }
        let folder = tempfile::tempdir().unwrap();
        let lock = acquire(folder.path()).unwrap();
        // Waits on its stdin until killed.
        #[cfg(unix)]
        let mut command = std::process::Command::new("cat");
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("findstr");
            command.arg("x");
            command
        };
        let _child = Killed(command.stdin(std::process::Stdio::piped()).spawn().unwrap());
        drop(lock);
        acquire(folder.path()).unwrap();
    }
}

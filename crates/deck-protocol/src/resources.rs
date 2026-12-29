//! The CLI and detached job owners coordinate without a running host.
//! Only a kernel lock proves a ticket is live. Keep its metadata separate
//! because Windows forbids reading a file another process has locked.
use anyhow::{Context as _, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File, TryLockError},
    path::Path,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::protect;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::protect;

/// Remove parent-specific values when starting an independent process.
pub fn inherited_keys() -> impl Iterator<Item = std::ffi::OsString> {
    std::env::vars_os()
        .filter(|(key, value)| {
            let upper = key.to_ascii_uppercase();
            upper.as_encoded_bytes().starts_with(b"DECK_PORT_")
            || ["DECK_CHECKOUT", "DECK_SECONDARY", "DECK_LOCKED"]
                .iter()
                .any(|s| upper == *s)
            // The user can set this one too, elsewhere.
            || (upper == "UV_CACHE_DIR"
                && Path::new(value).ends_with(".agent-data/uv-cache"))
        })
        .map(|(key, _)| key)
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Resources {
    pub exclusive: Vec<String>,
    pub shared: Vec<String>,
}

impl Resources {
    pub fn validate(&self) -> anyhow::Result<()> {
        let mut unique = BTreeSet::new();
        ensure!(
            self.exclusive.len() + self.shared.len() <= 32
                && self
                    .exclusive
                    .iter()
                    .chain(&self.shared)
                    .all(|n| crate::control::valid_name(n) && unique.insert(n)),
            "expected up to 32 distinct resource names"
        );
        Ok(())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.exclusive.is_empty() && self.shared.is_empty()
    }

    fn conflicts(&self, other: &Self) -> bool {
        self.exclusive
            .iter()
            .any(|n| other.exclusive.contains(n) || other.shared.contains(n))
            || self.shared.iter().any(|n| other.exclusive.contains(n))
    }
}

#[derive(Serialize, Deserialize)]
pub struct Ticket {
    id: Uuid,
    pub pid: u32,
    pub label: String,
    pub resources: Resources,
    pub waiting: bool,
}

fn lock(path: &Path) -> anyhow::Result<Option<File>> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Serialize short local metadata updates, never the commands themselves.
pub fn gate(folder: &Path, timeout: Duration) -> anyhow::Result<File> {
    fs::create_dir_all(folder)?;
    let start = Instant::now();
    loop {
        if let Some(file) = lock(&folder.join("gate"))? {
            return Ok(file);
        }
        ensure!(
            start.elapsed() < timeout,
            "timed out accessing resource queue"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn queue(folder: &Path) -> anyhow::Result<Vec<Ticket>> {
    let mut tickets: Vec<Ticket> = match fs::read(folder.join("queue.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let mut live = BTreeSet::new();
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "ticket") {
            if lock(&path)?.is_some() {
                fs::remove_file(path)?;
            } else {
                live.insert(Uuid::parse_str(
                    &path.file_stem().context("ticket id")?.to_string_lossy(),
                )?);
            }
        }
    }
    // A crash after unlink and before saving must not leave a phantom waiter.
    let before = tickets.len();
    tickets.retain(|t| live.contains(&t.id));
    ensure!(
        tickets.iter().map(|t| t.id).collect::<BTreeSet<_>>() == live,
        "live machine locks have lost their queue metadata"
    );
    if tickets.len() != before {
        save(folder, &tickets)?;
    }
    Ok(tickets)
}

fn save(folder: &Path, tickets: &[Ticket]) -> anyhow::Result<()> {
    crate::paths::write_atomically(&folder.join("queue.json"), &serde_json::to_vec(tickets)?)
}

pub fn list(folder: &Path) -> anyhow::Result<Vec<Ticket>> {
    let _gate = gate(folder, Duration::from_secs(2))?;
    queue(folder)
}

/// A waiter reserves its place for the entire set. Later disjoint requests
/// can proceed but a stream of readers cannot starve an earlier writer.
pub fn acquire(
    folder: &Path,
    resources: &Resources,
    label: &str,
    timeout: Duration,
    check: impl Fn() -> anyhow::Result<()>,
) -> anyhow::Result<File> {
    resources.validate()?;
    ensure!(!resources.is_empty(), "specify a resource to lock");
    let start = Instant::now();
    let id = Uuid::new_v4();
    let mut own = None;
    loop {
        check()?;
        let guard = gate(
            folder,
            timeout
                .saturating_sub(start.elapsed())
                .min(Duration::from_secs(2)),
        )?;
        let mut tickets = queue(folder)?;
        let first = own.is_none();
        if !first && start.elapsed() >= timeout {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "machine resource wait timed out",
            )
            .into());
        }
        if first {
            ensure!(tickets.len() < 512, "machine resource queue full");
            own = Some(lock(&folder.join(format!("{id}.ticket")))?.context("ticket already held")?);
            tickets.push(Ticket {
                id,
                pid: std::process::id(),
                label: label.into(),
                resources: resources.clone(),
                waiting: true,
            });
        }
        let index = tickets
            .iter()
            .position(|t| t.id == id)
            .context("resource ticket lost")?;
        if let Some(holder) = tickets[..index]
            .iter()
            .find(|t| resources.conflicts(&t.resources))
        {
            ensure!(
                start.elapsed() < timeout,
                "resource wait timed out behind {} (PID {})",
                holder.label,
                holder.pid
            );
            if first {
                save(folder, &tickets)?;
            }
        } else {
            tickets[index].waiting = false;
            save(folder, &tickets)?;
            return own.context("resource ticket lost");
        }
        drop(guard);
        std::thread::sleep(Duration::from_millis(80).min(timeout.saturating_sub(start.elapsed())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_share_and_canceled_writer_releases_the_whole_set() {
        let root = tempfile::tempdir().unwrap();
        let attempt = |exclusive: &[&str], shared: &[&str]| {
            acquire(
                root.path(),
                &Resources {
                    exclusive: exclusive.iter().map(|s| (*s).to_owned()).collect(),
                    shared: shared.iter().map(|s| (*s).to_owned()).collect(),
                },
                "test",
                Duration::ZERO,
                || Ok(()),
            )
        };
        let one = attempt(&[], &["cpu"]).unwrap();
        let queued = std::cell::Cell::new(false);
        let outcome = acquire(
            root.path(),
            &Resources {
                exclusive: vec!["audio".into(), "cpu".into()],
                shared: vec![],
            },
            "writer",
            Duration::from_secs(3),
            || {
                if queued.replace(true) {
                    assert!(list(root.path())?.last().unwrap().waiting);
                    assert!(attempt(&[], &["cpu"]).is_err());
                    assert!(attempt(&["audio"], &[]).is_err());
                    assert!(attempt(&["screen"], &[]).is_ok());
                    anyhow::bail!("cancelled");
                }
                Ok(())
            },
        );
        assert_eq!(outcome.unwrap_err().to_string(), "cancelled");
        let two = attempt(&["screen"], &["cpu"]).unwrap();
        assert!(attempt(&["audio", "cpu"], &[]).is_err());
        assert!(attempt(&["audio"], &[]).is_ok());
        assert!(attempt(&[], &["screen"]).is_err());
        assert_eq!(list(root.path()).unwrap().len(), 2);
        drop((one, two));
        assert!(attempt(&["cpu", "screen"], &[]).is_ok());
        assert!(list(root.path()).unwrap().is_empty());
        let _live = attempt(&["screen"], &[]).unwrap();
        fs::remove_file(root.path().join("queue.json")).unwrap();
        assert!(attempt(&["screen"], &[]).is_err());
    }
}

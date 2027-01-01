//! The desktop launcher doubles as a small supervisor. It never owns a
//! terminal. A stopped marker belongs to this login only.
use crate::connection;
use anyhow::{Context as _, ensure};
use deck_protocol::{
    paths, unit,
    update::{self, Status},
};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
mod macos;

pub(super) fn managed() -> bool {
    std::env::args().nth(1).as_deref() == Some("--managed")
}

pub(super) fn address() -> String {
    std::env::var("DECK_ADDRESS").unwrap_or_else(|_| deck_protocol::DEFAULT_ADDRESS.to_owned())
}

pub(super) fn executable() -> anyhow::Result<PathBuf> {
    Ok(std::env::current_exe()?
        .with_file_name(format!("deck-client{}", std::env::consts::EXE_SUFFIX)))
}

fn remove(path: &std::path::Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

// A ready file outlives a crash. Only a live managed client holds the
// lock, including when a relaunched supervisor finds an existing GUI.
pub(super) fn claim_gui() -> anyhow::Result<File> {
    let folder = paths::client_dir()?;
    fs::create_dir_all(&folder)?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join("managed.lock"))?;
    lock.try_lock()
        .context("a managed client is already running")?;
    remove(&folder.join("ready"))?;
    Ok(lock)
}

// Launch can fail on either side of taking the supervisor lock. Its
// error path must not rotate the active log or install tracing twice.
pub(super) fn init_log() {
    static LOG: std::sync::Once = std::sync::Once::new();
    LOG.call_once(|| deck_crash::init_log("service"));
}

pub(super) fn launch() -> anyhow::Result<bool> {
    let argument = std::env::args().nth(1);
    let root = paths::state_dir()?;
    let executable = executable()?;
    #[cfg(target_os = "macos")]
    let executable = macos::launch_target(&root, executable, argument.as_deref())?;
    if argument.as_deref() != Some("--service") {
        if argument.is_some() || !root.join("install.json").is_file() {
            return Ok(false);
        }
        let installed: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("install.json"))?)?;
        let bin = installed["bin"]
            .as_str()
            .context("missing installed binary directory")?;
        if executable.parent() != Some(std::path::Path::new(bin)) {
            return Ok(false);
        }
    }
    let folder = root.join("host");
    fs::create_dir_all(&folder)?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join("service.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            paths::write_atomically(&folder.join("show"), b"")?;
            return Ok(true);
        }
        Err(error) => return Err(error.into()),
    }
    init_log();
    paths::write_pid_file(&folder, "service.pid")?;
    let stopped = folder.join("stopped");
    let reload = folder.join("reload");
    remove(&stopped)?;
    remove(&reload)?;
    let mut host = ChildSlot::default();
    let mut gui = ChildSlot::default();
    let mut draining = None;
    let mut recovery_attempts = 0;
    loop {
        if recovery_attempts < 5 {
            match recover(&root, &executable) {
                Ok(()) => recovery_attempts = 0,
                Err(error) => {
                    recovery_attempts += 1;
                    if recovery_attempts == 5 {
                        tracing::error!(%error, "recovering interrupted update");
                    }
                }
            }
        }
        let stop = stopped.try_exists()?;
        let restart = reload.try_exists()?;
        if stop || restart {
            let since = draining.get_or_insert_with(Instant::now);
            let overdue = since.elapsed() >= Duration::from_secs(12);
            if host.finished(overdue)? && gui.finished(overdue)? {
                if stop {
                    return Ok(true);
                }
                remove(&reload)?;
                draining = None;
                host = ChildSlot::default();
                gui = ChildSlot::default();
            }
        } else {
            host.keep_alive(|| Ok(connection::start_beside(&address(), &executable)?.process))?;
            gui.keep_alive(|| {
                #[cfg(target_os = "linux")]
                deck_protocol::linux::check_desktop()?;
                unit::command(
                    &executable,
                    None,
                    None,
                    &format!("deck-client-{}", uuid::Uuid::new_v4()),
                    unit::Kind::Deck,
                )
                .arg("--managed")
                .spawn()
                .context("starting windows")
            })?;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

// A killed installer cannot run its rollback. The supervisor already
// knows the installed path even if the binary is between two renames.
fn recover(root: &Path, executable: &Path) -> anyhow::Result<()> {
    let updates = root.join("updates");
    let marker = updates.join("recover");
    if !marker.try_exists()? {
        return Ok(());
    }
    let lock = File::options()
        .write(true)
        .open(updates.join("worker.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    if !marker.try_exists()? {
        return Ok(());
    }
    let operation = fs::read_to_string(&marker)?;
    ensure!(
        uuid::Uuid::parse_str(&operation)?.to_string() == operation,
        "invalid recovery id"
    );
    let directory = updates.join(&operation);
    for folder in [
        &updates,
        &directory,
        &directory.join("staged"),
        &directory.join("previous"),
    ] {
        if folder.try_exists()? {
            ensure!(
                folder.symlink_metadata()?.is_dir(),
                "unexpected recovery path"
            );
        }
    }
    let active = updates.join("active.json");
    let transaction: serde_json::Value = serde_json::from_slice(&fs::read(&active)?)?;
    ensure!(transaction["operation"] == operation, "wrong active update");
    let installed: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("install.json"))?)?;
    let bin = executable.parent().context("missing binary directory")?;
    ensure!(
        installed["bin"].as_str().map(Path::new) == Some(bin),
        "wrong installation"
    );
    let status = directory.join("status.json");
    let state: Status = serde_json::from_slice(&fs::read(&status)?)?;
    if state != Status::Committed {
        ensure!(
            matches!(
                state,
                Status::Switching | Status::Healthy(_) | Status::Failed(_)
            ),
            "unexpected update phase"
        );
        let files = update::files(bin, root)?;
        for (name, _) in &files {
            ensure!(
                !directory.join("previous").join(name).is_symlink(),
                "invalid backup"
            );
        }
        update::swap(&directory, &files, true)?;
        paths::write_atomically(&root.join("host/reload"), b"")?;
        paths::write_atomically(
            &status,
            &serde_json::to_vec(&Status::Failed(
                "installer stopped during activation".into(),
            ))?,
        )?;
    }
    fs::remove_file(marker)?;
    fs::remove_file(active)?;
    Ok(())
}

#[derive(Default)]
struct ChildSlot {
    child: Option<Child>,
    started: Option<Instant>,
    failures: u32,
}
impl ChildSlot {
    fn finished(&mut self, overdue: bool) -> anyhow::Result<bool> {
        if let Some(child) = self.child.as_mut() {
            if child.try_wait()?.is_none() {
                if overdue {
                    child.kill()?;
                }
                return Ok(false);
            }
            self.child = None;
        }
        Ok(true)
    }

    fn keep_alive(&mut self, start: impl FnOnce() -> anyhow::Result<Child>) -> anyhow::Result<()> {
        if !self.finished(false)? {
            return Ok(());
        }
        if let Some(started) = self.started {
            if started.elapsed() < Duration::from_secs(1 << self.failures.min(5)) {
                return Ok(());
            }
            if started.elapsed() > Duration::from_secs(40) {
                self.failures = 0;
            } else {
                self.failures += 1;
            }
        }
        self.started = Some(Instant::now());
        match start() {
            Ok(child) => self.child = Some(child),
            Err(error) => tracing::error!(%error,"restarting Deck"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_update_recovers_only_the_installed_files_after_worker_exit() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let bin = if cfg!(target_os = "macos") {
            root.join("Deck.app/Contents/MacOS")
        } else {
            root.join("bin")
        };
        let client = bin.join("deck-client");
        let updates = root.join("updates");
        let operation = uuid::Uuid::new_v4().to_string();
        let directory = updates.join(&operation);
        fs::create_dir_all(directory.join("staged")).unwrap();
        fs::create_dir_all(directory.join("previous/docs")).unwrap();
        fs::write(directory.join("previous/docs/version"), "old").unwrap();
        fs::create_dir(root.join("docs")).unwrap();
        let version = root.join("docs/version");
        fs::write(&version, "new").unwrap();
        let marker = updates.join("recover");
        let status = directory.join("status.json");
        let active = updates.join("active.json");
        let transaction = serde_json::json!({"operation": operation}).to_string();
        fs::write(&active, &transaction).unwrap();
        fs::write(
            root.join("install.json"),
            serde_json::json!({"bin": bin}).to_string(),
        )
        .unwrap();
        fs::write(&status, serde_json::to_vec(&Status::Switching).unwrap()).unwrap();
        let worker = File::create(updates.join("worker.lock")).unwrap();
        fs::write(&marker, "../other").unwrap();
        assert!(recover(root, &client).is_err());
        fs::write(&marker, &operation).unwrap();
        assert!(recover(root, &root.join("other/client")).is_err());
        worker.try_lock().unwrap();
        recover(root, &client).unwrap();
        assert_eq!(fs::read_to_string(&version).unwrap(), "new");
        drop(worker);
        recover(root, &client).unwrap();
        assert_eq!(fs::read_to_string(&version).unwrap(), "old");
        assert!(root.join("host/reload").exists());
        assert!(!marker.exists() && !active.exists());
        fs::remove_file(root.join("host/reload")).unwrap();
        fs::write(&active, transaction).unwrap();
        fs::write(&marker, operation).unwrap();
        fs::write(&status, serde_json::to_vec(&Status::Committed).unwrap()).unwrap();
        recover(root, &client).unwrap();
        assert!(!root.join("host/reload").exists());
    }
}

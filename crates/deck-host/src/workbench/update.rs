//! Independent local installer. The remote caller selects no path, URL,
//! command, branch or program. Only the configured origin's main is built.
//! A machine without a toolchain installs what `release` delivered instead.
use super::{
    Host,
    jobs::{capture, capture_until_stopped},
    lock, now, save,
};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    SurfaceId, control, paths, secure, unit,
    update::{self, Action, Request, Status, swap},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
pub(super) struct Install {
    pub(super) bin: PathBuf,
    /// Both are absent on a machine that installs finished builds.
    source: Option<PathBuf>,
    cargo: Option<PathBuf>,
    /// The kind of finished build this machine takes.
    pub(super) package: Option<String>,
}

impl Install {
    pub(super) fn source(&self) -> anyhow::Result<&Path> {
        self.source
            .as_deref()
            .context("this Deck has no source checkout")
    }
    pub(super) fn cargo(&self) -> anyhow::Result<&Path> {
        self.cargo.as_deref().context("this Deck has no toolchain")
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Transaction {
    pub(super) owner: String,
    pub(super) operation: String,
    pub(super) expires: u64,
}

pub(super) fn load<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    Ok(serde_json::from_slice(
        &fs::read(path).with_context(|| format!("reading {}", path.display()))?,
    )?)
}

pub(super) fn validate(operation: &str) -> anyhow::Result<()> {
    ensure!(
        uuid::Uuid::parse_str(operation)?.to_string() == operation,
        "invalid update id"
    );
    Ok(())
}

fn service_lock(root: &Path) -> anyhow::Result<()> {
    let file = File::options()
        .write(true)
        .open(root.join("host/service.lock"))
        .context("install Deck with login startup before updating")?;
    ensure!(
        matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)),
        "Deck supervisor is not running"
    );
    Ok(())
}

fn client_ready(root: &Path, revision: &str) -> anyhow::Result<()> {
    let directory = root.join("client");
    let ready = fs::read_to_string(directory.join("ready"))
        .context("waiting for the new GUI to open on the desktop")?;
    let client = fs::read_to_string(directory.join("client.pid"))?;
    let lock = File::options()
        .write(true)
        .open(directory.join("managed.lock"))?;
    ensure!(
        ready == format!("{client} {revision}")
            && matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)),
        "waiting for new windows"
    );
    Ok(())
}

fn verify_sessions(host: &Host, directory: &Path) -> anyhow::Result<()> {
    let before: Vec<(SurfaceId, String)> = load(&directory.join("sessions.json"))?;
    let surfaces = host.lock_surfaces();
    let current = host.live_sessions(&surfaces)?;
    let saved = host.lock_saved();
    for (id, generation) in before {
        // A tab closed by the user during the rollout is gone for good.
        ensure!(
            !saved.surfaces.iter().any(|record| record.id == id)
                || current.contains(&(id, generation)),
            "terminal {} lost its original session owner",
            id.0
        );
    }
    Ok(())
}

fn verify_jobs(directory: &Path, current: &[control::Job]) -> anyhow::Result<()> {
    let marker = fs::read(directory.join("activate"))?;
    // An older installer wrote an empty marker after draining every job.
    if marker.is_empty() {
        return Ok(());
    }
    let before: Vec<String> = serde_json::from_slice(&marker)?;
    for id in before {
        ensure!(
            current.iter().any(|job| {
                job.id == id
                    && (job.state == "running"
                        || (job.finished.is_some()
                            && matches!(
                                job.state.as_str(),
                                "succeeded"
                                    | "failed"
                                    | "cancelled"
                                    | "timeout"
                                    | super::jobs::OUT_OF_MEMORY
                            )))
            }),
            "lost job {id} during update"
        );
    }
    Ok(())
}

fn preflight(host: &Host, root: &Path) -> anyhow::Result<()> {
    service_lock(root)?;
    #[cfg(target_os = "linux")]
    deck_protocol::linux::check_desktop()?;
    host.work.jobs.list()?;
    let config: Install = load(&root.join("install.json"))?;
    ensure!(
        (config.package.is_some() || config.source()?.join(".git").exists())
            && config.bin
                == std::env::current_exe()?
                    .parent()
                    .context("host directory")?,
        "not the installed Deck"
    );
    Ok(())
}

// New jobs must remain blocked through the reload and possible rollback.
// Both hosts see the same activation marker, even after a crash.
pub(super) fn ensure_stable(host: &Host) -> anyhow::Result<()> {
    let updates = host
        .folder
        .parent()
        .context("missing state folder")?
        .join("updates");
    let Some(active) = super::read::<Option<Transaction>>(&updates.join("active.json"))? else {
        return Ok(());
    };
    validate(&active.operation)?;
    ensure!(
        active.expires <= now()
            || !updates
                .join(active.operation)
                .join("activate")
                .try_exists()?,
        "Deck update in progress"
    );
    Ok(())
}

pub(crate) fn handle(host: &Host, owner: &str, request: &Request) -> anyhow::Result<Status> {
    validate(&request.operation)?;
    let _guard = lock(&host.work.update);
    let root = paths::state_dir()?;
    let folder = root.join("updates");
    let directory = folder.join(&request.operation);
    let local = owner == host.work.key;
    if request.action == Action::Health {
        ensure!(local, "health checks are local");
        let revision = option_env!("DECK_REVISION").context("no release revision")?;
        client_ready(&root, revision)?;
        verify_sessions(host, &directory)?;
        verify_jobs(&directory, &host.work.jobs.list()?)?;
        return Ok(Status::Healthy(revision.into()));
    }
    let active = folder.join("active.json");
    if matches!(request.action, Action::Check | Action::Stage) {
        // no external paths are accepted
        host.work.allow_start()?;
        preflight(host, &root)?;
        ensure!(
            !folder.join("recover").try_exists()?,
            "previous installation requires recovery"
        );
        if active.try_exists()? {
            let transaction: Transaction = load(&active)?;
            ensure!(transaction.expires <= now(), "another update is active");
        }
        if request.action == Action::Check {
            return Ok(Status::Available);
        }
        fs::create_dir_all(&folder)?;
        fs::create_dir(&directory)?;
        let transaction = Transaction {
            owner: owner.into(),
            operation: request.operation.clone(),
            expires: now() + 1560,
        };
        save(&directory.join("transaction.json"), &transaction)?;
        save(&active, &transaction)?;
        let result = start(&directory, &request.operation);
        if result.is_err() {
            fs::remove_file(&active)?;
        }
        result?;
        return Ok(Status::Building);
    }
    let transaction: Transaction = load(&directory.join("transaction.json"))?;
    ensure!(transaction.expires > now(), "update ticket expired");
    ensure!(
        transaction.operation == request.operation && transaction.owner == owner,
        "unknown operation or coordinator"
    );
    let status: Status = load(&directory.join("status.json"))?;
    match request.action {
        Action::Poll => {}
        Action::Activate => {
            ensure!(matches!(status, Status::Staged(_)), "build is not ready");
            let surfaces = host.lock_surfaces();
            let _permit = host.work.start_permit()?;
            preflight(host, &root)?;
            let sessions = host.live_sessions(&surfaces)?;
            save(&directory.join("sessions.json"), &sessions)?;
            let jobs: Vec<_> = host
                .work
                .jobs
                .list()?
                .into_iter()
                .filter(|job| job.state == "running")
                .map(|job| job.id)
                .collect();
            save(&directory.join("activate"), &jobs)?;
        }
        Action::Commit => {
            ensure!(
                matches!(status, Status::Healthy(_) | Status::Committed),
                "not healthy"
            );
            paths::write_atomically(&directory.join("commit"), b"")?;
        }
        Action::Abort => {
            ensure!(!matches!(status, Status::Committed), "already committed");
            paths::write_atomically(&directory.join("abort"), b"")?;
            return Ok(Status::Available);
        }
        _ => bail!("invalid operation"),
    }
    Ok(status)
}

fn start(directory: &Path, operation: &str) -> anyhow::Result<()> {
    save(&directory.join("status.json"), &Status::Building)?;
    // It compiles Deck, and must not take the host along if memory runs out.
    let mut command = unit::command(
        std::env::current_exe()?,
        None,
        None,
        &format!("deck-update-{operation}-{}", uuid::Uuid::new_v4()),
        unit::Kind::Program,
    );
    command
        .args(["--update", operation])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(File::create(directory.join("worker.log"))?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
        let mut child = command.spawn()?;
        let directory = directory.to_owned();
        let operation = operation.to_owned();
        std::thread::Builder::new()
            .name("update-reaper".into())
            .spawn(move || {
                let result = child
                    .wait()
                    .map_err(anyhow::Error::from)
                    .and_then(|status| abandon(&directory, &operation, status));
                if let Err(error) = result {
                    tracing::warn!("waiting for the installer: {error:#}");
                }
            })?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000).spawn()?;
    }
    Ok(())
}

/// Ends the update of an installer that could not record its own failure,
/// such as one the system killed while it compiled. Otherwise the coordinator
/// waits for it, and no other update can start, until the ticket expires.
#[cfg(unix)]
fn abandon(
    directory: &Path,
    operation: &str,
    exit: std::process::ExitStatus,
) -> anyhow::Result<()> {
    let updates = directory.parent().context("missing update directory")?;
    let status = directory.join("status.json");
    // Once files move, the supervisor recovers them and the transaction.
    if updates.join("recover").try_exists()?
        || !matches!(load(&status)?, Status::Building | Status::Staged(_))
    {
        return Ok(());
    }
    save(
        &status,
        &Status::Failed(format!(
            "the installer ended early ({exit}), see {}",
            directory.join("worker.log").display()
        )),
    )?;
    let active = updates.join("active.json");
    if super::read::<Option<Transaction>>(&active)?
        .is_some_and(|transaction| transaction.operation == operation)
    {
        fs::remove_file(&active)?;
    }
    Ok(())
}

/// Cargo starts here by its full path, so rustup never sees it and each
/// `rustc` it runs picks a toolchain by folder. Some published crates carry
/// a `rust-toolchain.toml` that asks for extra components. Obeying it makes
/// parallel compilers modify the user's default toolchain at once.
pub(super) fn pin_toolchain(build: &mut Command, source: &Path) -> anyhow::Result<()> {
    #[derive(Deserialize)]
    struct Pin {
        toolchain: Toolchain,
    }
    #[derive(Deserialize)]
    struct Toolchain {
        channel: String,
    }
    let pin: Pin = toml::from_str(
        &fs::read_to_string(source.join("rust-toolchain.toml"))
            .context("reading the pinned toolchain")?,
    )?;
    build.env("RUSTUP_TOOLCHAIN", pin.toolchain.channel);
    Ok(())
}

// xtask embeds CARGO_MANIFEST_DIR. Reuse a stable checkout path only
// under the installer lock, and never share artifacts with development.
fn build_command(config: &Install, updates: &Path) -> anyhow::Result<Command> {
    let mut build = Command::new(config.cargo()?);
    build
        .current_dir(updates.join("checkout"))
        .env("CARGO_TARGET_DIR", updates.join("target"))
        .env("CARGO_BUILD_BUILD_DIR", updates.join("target"))
        .args([
            "run",
            "--release",
            "--locked",
            "--quiet",
            "--package",
            "xtask",
            "--",
            "stage",
        ]);
    Ok(build)
}

fn stage(config: &Install, directory: &Path) -> anyhow::Result<String> {
    if let Some(package) = &config.package {
        return super::release::stage(directory, package);
    }
    let git = |cwd: &Path, args: &[&str]| -> anyhow::Result<String> {
        Ok(String::from_utf8(capture(
            Command::new("git")
                .current_dir(cwd)
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(args),
            45,
        )?)?
        .trim()
        .to_owned())
    };
    let url = git(config.source()?, &["remote", "get-url", "origin"])?;
    let updates = directory.parent().context("missing update directory")?;
    let source = updates.join("checkout");
    if source.try_exists()? {
        // Preserve a pre-existing tree whose ownership is unknown.
        fs::rename(&source, directory.join("interrupted-source"))?;
    }
    git(
        updates,
        &[
            "clone",
            "--quiet",
            "--depth=1",
            "--single-branch",
            "--branch",
            "main",
            "--",
            &url,
            "checkout",
        ],
    )?;
    let revision = git(&source, &["rev-parse", "HEAD"])?;
    ensure!(
        revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid revision"
    );
    let mut build = build_command(config, updates)?;
    build.arg(directory.join("staged"));
    pin_toolchain(&mut build, &source)?;
    let cancelled = std::sync::atomic::AtomicBool::new(false);
    let built = std::thread::scope(|scope| -> anyhow::Result<()> {
        let (done, receive) = std::sync::mpsc::channel::<()>();
        let flag = &cancelled;
        scope.spawn(move || {
            while matches!(
                receive.recv_timeout(Duration::from_millis(500)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ) {
                if directory.join("abort").exists() {
                    flag.store(true, std::sync::atomic::Ordering::Release);
                    break;
                }
            }
        });
        let result = capture_until_stopped(&mut build, 1140, flag);
        drop(done);
        result.context("building release")?;
        Ok(())
    });
    // Retire this worker's clone on build failure or cancellation as well.
    let head = built.and_then(|()| git(&source, &["rev-parse", "HEAD"]));
    fs::rename(&source, directory.join("source"))?;
    ensure!(head? == revision, "checkout changed");
    Ok(revision)
}

fn wait(directory: &Path, marker: &str, seconds: u64) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        ensure!(!directory.join("abort").try_exists()?, "update cancelled");
        if directory.join(marker).try_exists()? {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "timed out waiting for {marker}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn reload(root: &Path) -> anyhow::Result<()> {
    paths::write_atomically(&root.join("host/reload"), b"")?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while root.join("host/reload").try_exists()? {
        ensure!(Instant::now() < deadline, "supervisor did not restart Deck");
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn verify(operation: &str, revision: &str) -> anyhow::Result<()> {
    let identity = secure::Identity::load_or_create()?;
    let address = control::local_address(std::env::var("DECK_ADDRESS").ok().as_deref())?;
    let key = secure::key_to_hex(identity.public_key());
    let request = Request {
        operation: operation.into(),
        action: Action::Health,
    };
    let start = Instant::now();
    loop {
        let result = update::call(address, &key, &identity, &request);
        if let Ok(Status::Healthy(hash)) = &result
            && hash.len() == 12
            && revision.starts_with(hash)
        {
            return Ok(());
        }
        ensure!(
            start.elapsed() < Duration::from_secs(42),
            "release did not become healthy: {result:?}"
        );
        std::thread::sleep(Duration::from_millis(400));
    }
}

fn perform(root: &Path, directory: &Path, operation: &str) -> anyhow::Result<()> {
    let config: Install = load(&root.join("install.json"))?;
    let status = directory.join("status.json");
    let revision = stage(&config, directory)?;
    let files = update::files(&config.bin, root)?;
    for (name, path) in &files {
        ensure!(
            path.try_exists()? && directory.join("staged").join(name).try_exists()?,
            "missing {}",
            name.display()
        );
    }
    save(&status, &Status::Staged(revision.clone()))?;
    let transaction: Transaction = load(&directory.join("transaction.json"))?;
    let remaining = transaction.expires.saturating_sub(now() + 240);
    wait(directory, "activate", remaining.min(1280))?;
    service_lock(root)?;
    save(&status, &Status::Switching)?;
    let marker = root.join("updates/recover");
    paths::write_atomically(&marker, operation.as_bytes())?;
    let switch = || -> anyhow::Result<()> {
        swap(directory, &files, false)?;
        reload(root)?;
        verify(operation, &revision)?;
        save(&status, &Status::Healthy(revision.clone()))?;
        wait(directory, "commit", 125)?;
        save(&status, &Status::Committed)
    };
    if let Err(error) = switch() {
        swap(directory, &files, true).with_context(|| format!("rolling back after {error:#}"))?;
        reload(root).with_context(|| format!("restarting after rollback: {error:#}"))?;
        fs::remove_file(marker)?;
        return Err(error);
    }
    fs::remove_file(marker)?;
    if let Err(error) = prune_backups(&root.join("updates"), &files) {
        tracing::warn!(%error, "cleaning up old releases");
    }
    Ok(())
}

// Called under worker.lock. A running Windows image may survive several
// releases, so retry old commits too. Leave transaction records for Poll.
fn prune_backups(updates: &Path, files: &[(PathBuf, PathBuf)]) -> anyhow::Result<()> {
    if !updates.symlink_metadata()?.is_dir() || updates.join("recover").try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(updates)? {
        let entry = entry?;
        let Ok(operation) = entry.file_name().into_string() else {
            continue;
        };
        if validate(&operation).is_err() || !entry.file_type()?.is_dir() {
            continue;
        }
        let directory = entry.path();
        let previous = directory.join("previous");
        let status = directory.join("status.json");
        let transaction = directory.join("transaction.json");
        if !previous.symlink_metadata().is_ok_and(|m| m.is_dir())
            || !status.symlink_metadata().is_ok_and(|m| m.is_file())
            || !transaction.symlink_metadata().is_ok_and(|m| m.is_file())
            || !matches!(load::<Status>(&status), Ok(Status::Committed))
            || !load::<Transaction>(&transaction).is_ok_and(|t| t.operation == operation)
        {
            continue;
        }
        for (name, _) in files {
            let path = previous.join(name);
            let Ok(metadata) = path.symlink_metadata() else {
                continue;
            };
            let result = if metadata.is_file() {
                fs::remove_file(&path)
            } else if metadata.is_dir()
                && (name == Path::new("docs") || name == Path::new("Deck.app"))
            {
                fs::remove_dir_all(&path)
            } else {
                continue;
            };
            if let Err(error) = result {
                tracing::warn!(%error, path = %path.display(), "keeping old release file");
            }
        }
        if let Err(error) = fs::remove_dir(&previous)
            && error.kind() != std::io::ErrorKind::DirectoryNotEmpty
        {
            tracing::warn!(%error, "keeping old release folder");
        }
    }
    Ok(())
}

pub(crate) fn run(operation: &str) -> anyhow::Result<()> {
    validate(operation)?;
    crate::platform::init();
    let root = paths::state_dir()?;
    let folder = root.join("updates");
    let worker = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join("worker.lock"))?;
    worker
        .try_lock()
        .context("an installer is already running")?;
    let active = folder.join("active.json");
    let transaction: Transaction = load(&active)?;
    ensure!(transaction.operation == operation, "expired update");
    let directory = folder.join(operation);
    let result = perform(&root, &directory, operation);
    if folder.join("recover").try_exists()? {
        // Keep staging and the active transaction for the supervisor.
        return result;
    }
    // Scratch checkouts and abandoned staging trees are expendable.
    // Preserve the backup if restoring it failed.
    for name in ["source", "staged"] {
        if let Err(error) = fs::remove_dir_all(directory.join(name))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error,"cleaning up staging files");
        }
    }
    if let Err(error) = &result {
        save(
            &directory.join("status.json"),
            &Status::Failed(format!("{error:#}")),
        )?;
    }
    if load::<Transaction>(&active)?.operation == operation {
        fs::remove_file(&active)?;
    }
    result
}

pub(crate) fn watch(host: &std::sync::Arc<Host>) -> anyhow::Result<()> {
    if service_lock(&paths::state_dir()?).is_err() {
        return Ok(());
    }
    let marker = host.folder.join("reload");
    let host = std::sync::Arc::clone(host);
    std::thread::Builder::new()
        .name("restart".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(250));
                if marker.exists() {
                    if !host
                        .work
                        .stopping
                        .load(std::sync::atomic::Ordering::Acquire)
                        && let Err(error) = host.shutdown(control::Shutdown::RestartHost)
                    {
                        tracing::error!(%error,"restarting after update");
                    }
                    return;
                }
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_verified_committed_backups_are_expendable_after_recovery() {
        let folder = tempfile::tempdir().unwrap();
        let updates = folder.path();
        let files = vec![("docs".into(), updates.join("installed"))];
        let backup = |status: Status, matching: bool| {
            let operation = uuid::Uuid::new_v4().to_string();
            let directory = updates.join(&operation);
            let previous = directory.join("previous");
            fs::create_dir_all(previous.join("docs")).unwrap();
            fs::write(previous.join("docs/version"), "old").unwrap();
            save(&directory.join("status.json"), &status).unwrap();
            save(
                &directory.join("transaction.json"),
                &Transaction {
                    owner: "local".into(),
                    operation: if matching { operation } else { "other".into() },
                    expires: 0,
                },
            )
            .unwrap();
            previous
        };
        let previous = backup(Status::Committed, true);
        let active = backup(Status::Switching, true);
        let unrelated = backup(Status::Committed, false);
        let unknown = previous.join("unknown");
        fs::create_dir(&unknown).unwrap();
        let marker = updates.join("recover");
        fs::write(&marker, "pending").unwrap();
        prune_backups(updates, &files).unwrap();
        assert!(previous.join("docs/version").exists());
        fs::remove_file(marker).unwrap();
        #[cfg(unix)]
        {
            let linked = backup(Status::Committed, true);
            fs::remove_dir_all(&linked).unwrap();
            std::os::unix::fs::symlink(&active, linked).unwrap();
        }
        prune_backups(updates, &files).unwrap();
        assert!(!previous.join("docs").exists());
        assert!(unknown.exists());
        assert!(active.join("docs/version").exists());
        assert!(unrelated.join("docs/version").exists());
    }

    #[test]
    fn switching_blocks_jobs_and_shutdown_until_the_worker_finishes() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) =
            crate::tests::test_host(&root.join("host"), crate::tests::ExitsWhenTold(sender));
        let operation = uuid::Uuid::new_v4().to_string();
        let updates = root.join("updates");
        let directory = updates.join(&operation);
        fs::create_dir_all(&directory).unwrap();
        let active = updates.join("active.json");
        save(
            &active,
            &Transaction {
                owner: host.work.key.clone(),
                operation,
                expires: now() + 60,
            },
        )
        .unwrap();
        drop(host.job_permit().unwrap());
        fs::write(directory.join("activate"), []).unwrap();
        assert!(host.job_permit().is_err());
        assert!(host.shutdown(control::Shutdown::Begin).is_err());
        fs::remove_file(active).unwrap();
        drop(host.job_permit().unwrap());
        host.shutdown(control::Shutdown::Begin).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_installer_that_dies_ends_its_update() {
        let folder = tempfile::tempdir().unwrap();
        let operation = uuid::Uuid::new_v4().to_string();
        let directory = folder.path().join(&operation);
        fs::create_dir(&directory).unwrap();
        let active = folder.path().join("active.json");
        let transaction = Transaction {
            owner: "local".into(),
            operation: operation.clone(),
            expires: now() + 60,
        };
        save(&active, &transaction).unwrap();
        // This test program refuses `--update` and exits.
        start(&directory, &operation).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while active.exists() {
            assert!(Instant::now() < deadline, "the update is still active");
            std::thread::sleep(Duration::from_millis(5));
        }
        let status = || load::<Status>(&directory.join("status.json")).unwrap();
        assert!(matches!(status(), Status::Failed(error) if error.contains("ended early")));

        // The supervisor rolls back an installer that died while switching.
        save(&active, &transaction).unwrap();
        save(&directory.join("status.json"), &Status::Switching).unwrap();
        let killed = std::os::unix::process::ExitStatusExt::from_raw(9);
        abandon(&directory, &operation, killed).unwrap();
        assert_eq!(status(), Status::Switching);
        assert!(active.exists());
    }

    #[test]
    fn switching_requires_each_job_or_its_result() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let marker = root.join("activate");
        assert!(verify_jobs(root, &[]).is_err());
        fs::write(&marker, []).unwrap();
        verify_jobs(root, &[]).unwrap();
        let mut job = control::Job {
            service: false,
            id: uuid::Uuid::new_v4().to_string(),
            state: "running".into(),
            launched: false,
            invocation: None,
            finished: None,
            origin: None,
            description: None,
            program: "git".into(),
            arguments: String::new(),
            project: "example".into(),
            started: 12,
            exit: None,
        };
        save(&marker, &[&job.id]).unwrap();
        assert!(verify_jobs(root, &[]).is_err());
        verify_jobs(root, std::slice::from_ref(&job)).unwrap();
        job.state = "failed".into();
        assert!(verify_jobs(root, std::slice::from_ref(&job)).is_err());
        job.finished = Some(13);
        verify_jobs(root, std::slice::from_ref(&job)).unwrap();
        job.state = "interrupted".into();
        assert!(verify_jobs(root, &[job]).is_err());
    }

    #[test]
    fn replacement_session_is_not_a_healthy_reattachment() {
        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) =
            crate::tests::test_host(folder.path(), crate::tests::ExitsWhenTold(sender));
        let id = host
            .open(
                &deck_protocol::SurfaceKind::Terminal {
                    program: None,
                    arguments: vec![],
                },
                folder.path().display().to_string(),
            )
            .unwrap();
        let directory = folder.path().join("sessions").join(id.0.to_string());
        fs::create_dir_all(&directory).unwrap();
        let owner = File::create(directory.join("lock")).unwrap();
        owner.try_lock().unwrap();
        fs::write(directory.join("generation"), "original").unwrap();
        save(
            &folder.path().join("sessions.json"),
            &host.live_sessions(&host.lock_surfaces()).unwrap(),
        )
        .unwrap();
        verify_sessions(&host, folder.path()).unwrap();
        fs::write(directory.join("generation"), "replacement").unwrap();
        assert!(verify_sessions(&host, folder.path()).is_err());
        drop(owner);
        assert!(verify_sessions(&host, folder.path()).is_err());
        host.close(id).unwrap();
        verify_sessions(&host, folder.path()).unwrap();
    }

    #[test]
    fn staged_builds_share_only_the_installer_cache() {
        let root = tempfile::tempdir().unwrap();
        let updates = root.path().join("updates");
        let config = Install {
            source: Some(root.path().join("dev")),
            cargo: Some("cargo".into()),
            package: None,
            bin: root.path().join("bin"),
        };
        let build = build_command(&config, &updates).unwrap();
        assert_eq!(build.get_current_dir().unwrap(), updates.join("checkout"));
        for variable in ["CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"] {
            let target = build
                .get_envs()
                .find(|(name, _)| *name == variable)
                .unwrap()
                .1
                .unwrap();
            assert_eq!(Path::new(target), updates.join("target"));
            assert!(!Path::new(target).starts_with(config.source().unwrap()));
        }
    }

    #[test]
    fn a_build_never_takes_its_toolchain_from_a_dependency() {
        let source = tempfile::tempdir().unwrap();
        let mut build = Command::new("cargo");
        assert!(pin_toolchain(&mut build, source.path()).is_err());
        fs::write(
            source.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.2.3\"\ncomponents = [\"clippy\"]\n",
        )
        .unwrap();
        pin_toolchain(&mut build, source.path()).unwrap();
        // This variable outranks every toolchain file.
        assert!(
            build
                .get_envs()
                .any(|(name, value)| name == "RUSTUP_TOOLCHAIN" && value == Some("1.2.3".as_ref()))
        );
    }

    #[test]
    fn stale_client_readiness_does_not_confirm_an_update() {
        let root = tempfile::tempdir().unwrap();
        let client = root.path().join("client");
        fs::create_dir(&client).unwrap();
        fs::write(client.join("ready"), "42 revision").unwrap();
        fs::write(client.join("client.pid"), "42").unwrap();
        let process = File::create(client.join("managed.lock")).unwrap();
        process.try_lock().unwrap();
        client_ready(root.path(), "revision").unwrap();
        assert!(client_ready(root.path(), "previous").is_err());
        // A concurrent fork can briefly hold another copy until exec.
        process.unlock().unwrap();
        drop(process);
        assert!(client_ready(root.path(), "revision").is_err());
    }

    #[test]
    fn partial_activation_restores_previous_files_and_docs() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let files: Vec<_> = ["docs", "first", "missing"]
            .into_iter()
            .map(|name| (PathBuf::from(name), root.join(name)))
            .collect();
        fs::create_dir_all(root.join("staged/docs")).unwrap();
        fs::create_dir(root.join("docs")).unwrap();
        for name in ["docs/readme", "first"] {
            fs::write(root.join(name), "old").unwrap();
            fs::write(root.join("staged").join(name), "new").unwrap();
        }
        assert!(swap(root, &files, false).is_err());
        assert_eq!(fs::read_to_string(root.join("first")).unwrap(), "new");
        swap(root, &files, true).unwrap();
        swap(root, &files, true).unwrap();
        for name in ["docs/readme", "first"] {
            assert_eq!(fs::read_to_string(root.join(name)).unwrap(), "old");
        }
        assert!(validate("../bin").is_err());
        assert!(validate(&uuid::Uuid::new_v4().to_string()).is_ok());
    }
}

//! Keep machines that cannot compile Deck on the revision this one runs.
//! A supervised host that builds its own Deck packages its revision when a
//! paired machine needs it, sends it and drives the usual update there. A
//! machine that was off is caught up when it comes back.
use super::{
    Host, jobs, lock, now, save,
    update::{Install, Transaction, load, pin_toolchain},
};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    paths,
    release::{self, CHUNK, CHUNK_FRAME, DELIVERY, Delivery, Entry, Exchange, Release, Reply},
    secure::{DeadlineStream, SecureReader, SecureWriter},
    update::{self, Action, Request, Status},
};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufReader, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, TryLockError, atomic::Ordering},
    time::{Duration, Instant},
};

const COMPRESSION: i32 = 3;
/// A release build of everything, from an empty cache, at low priority.
const BUILD_SECONDS: u64 = 2400;
const INTERVAL: Duration = Duration::from_secs(60);
const LONGEST_RETRY: Duration = Duration::from_secs(3600);

/// The kind of package installed under this state folder, or none for a
/// machine that builds its own.
pub(super) fn installed(root: &Path) -> Option<String> {
    configuration(root)?.package
}

/// Whether this is the everyday Deck installed under this state folder, not
/// a development or test host.
#[cfg(any(windows, target_os = "macos"))]
pub(super) fn supervised(root: &Path) -> bool {
    configuration(root).is_some_and(|install| {
        std::env::current_exe().is_ok_and(|host| host.parent() == Some(&install.bin))
    })
}

/// A damaged file costs updates, never the sessions the host serves.
fn configuration(root: &Path) -> Option<Install> {
    let path = root.join("install.json");
    if !path.exists() {
        return None;
    }
    load(&path)
        .inspect_err(|error| tracing::error!("Deck cannot be updated here: {error:#}"))
        .ok()
}

pub(crate) fn serve<W: Write>(
    host: &Host,
    reader: &mut SecureReader<BufReader<DeadlineStream>>,
    writer: &mut SecureWriter<W>,
) -> anyhow::Result<()> {
    let request = reader
        .read_frame_within::<release::Request>(release::REQUEST_FRAME)?
        .context("missing release request")?;
    let delivery = match request {
        release::Request::Describe => {
            return writer.write_frame(&Ok::<_, String>(Reply::Description {
                package: host.work.package.clone(),
                revision: option_env!("DECK_REVISION").map(str::to_owned),
            }));
        }
        release::Request::Deliver(delivery) => delivery,
    };
    let Err(error) = take(host, &delivery, reader, writer) else {
        return writer.write_frame(&Ok::<_, String>(Reply::Received));
    };
    tracing::warn!(
        revision = delivery.release.revision,
        "refused a finished build: {error:#}"
    );
    writer.write_frame(&Err::<Reply, _>(format!("{error:#}")))?;
    // Closing with unread chunks resets the connection, which can discard
    // the reason before the sender reads it. The deadline bounds this.
    let _ended = std::io::copy(reader.get_mut(), &mut std::io::sink());
    Ok(())
}

fn take<W: Write>(
    host: &Host,
    delivery: &Delivery,
    reader: &mut SecureReader<BufReader<DeadlineStream>>,
    writer: &mut SecureWriter<W>,
) -> anyhow::Result<()> {
    // Held until the last byte. Clearing the folder under another sender
    // would let that one finish a release with files missing.
    let _receiving = match host.work.receiving.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(error)) => error.into_inner(),
        Err(TryLockError::WouldBlock) => bail!("another machine is sending a release"),
    };
    let folder = accept(host, delivery)?;
    writer.write_frame(&Ok::<_, String>(Reply::Received))?;
    // Until now the connection had only the handshake's time.
    reader.get_mut().get_mut().reset(Instant::now() + DELIVERY);
    receive(&folder, delivery, reader)
}

fn incoming(updates: &Path) -> PathBuf {
    updates.join("incoming")
}

/// Claim an empty folder for one delivery. An earlier one that never became
/// an update is expendable.
fn accept(host: &Host, delivery: &Delivery) -> anyhow::Result<PathBuf> {
    let package = host
        .work
        .package
        .as_ref()
        .context("this machine builds its own Deck")?;
    ensure!(
        *package == delivery.release.target,
        "this machine needs a {package} build"
    );
    let _guard = lock(&host.work.update);
    let root = host.folder.parent().context("missing state folder")?;
    delivery.validate(&update::files(
        &load::<Install>(&root.join("install.json"))?.bin,
        root,
    )?)?;
    super::update::validate(&delivery.operation)?;
    let updates = root.join("updates");
    ensure!(idle(&updates)?, "another update is active");
    let folder = incoming(&updates);
    remove(&folder)?;
    let folder = folder.join(&delivery.operation);
    fs::create_dir_all(&folder)?;
    Ok(folder)
}

fn receive<R: Read>(
    folder: &Path,
    delivery: &Delivery,
    reader: &mut SecureReader<R>,
) -> anyhow::Result<()> {
    for entry in &delivery.files {
        let path = folder.join(&entry.path);
        fs::create_dir_all(path.parent().context("release file has no folder")?)?;
        let mut file = File::options().write(true).create_new(true).open(&path)?;
        let mut hash = blake3::Hasher::new();
        let mut left = entry.bytes;
        while left > 0 {
            let frame = reader
                .read_frame_within::<Vec<u8>>(CHUNK_FRAME)?
                .context("delivery stopped early")?;
            // Bounds the output whatever size the frame claims.
            let chunk = zstd::bulk::decompress(&frame, CHUNK)?;
            ensure!(
                !chunk.is_empty() && chunk.len() as u64 <= left,
                "unexpected length for {}",
                entry.path
            );
            hash.update(&chunk);
            file.write_all(&chunk)?;
            left -= chunk.len() as u64;
        }
        ensure!(
            *hash.finalize().as_bytes() == entry.hash,
            "{} arrived damaged",
            entry.path
        );
        file.sync_all()?;
        #[cfg(unix)]
        if entry.path.contains("/Contents/MacOS/") {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
    }
    // Written last: an update never takes a folder without it.
    save(&folder.join(release::MANIFEST), &delivery.release)
}

/// Move a delivered release to where a local build would have staged it.
pub(super) fn stage(directory: &Path, package: &str) -> anyhow::Result<String> {
    let updates = directory.parent().context("missing update directory")?;
    let operation = directory.file_name().context("missing update id")?;
    let delivered = incoming(updates).join(operation);
    let release = Release::load(&delivered).context("no complete delivery for this update")?;
    ensure!(release.target == package, "release is for another machine");
    fs::rename(&delivered, directory.join("staged"))?;
    Ok(release.revision)
}

fn remove(folder: &Path) -> anyhow::Result<()> {
    match fs::remove_dir_all(folder) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result.with_context(|| format!("removing {}", folder.display())),
    }
}

/// Whether nothing is being installed. During a rollout the new host already
/// runs, but it can still be rolled back.
fn idle(updates: &Path) -> anyhow::Result<bool> {
    if updates.join("recover").try_exists()? {
        return Ok(false);
    }
    let active = updates.join("active.json");
    Ok(!active.try_exists()? || load::<Transaction>(&active)?.expires <= now())
}

struct Recipient {
    key: String,
    name: String,
    target: String,
    address: Option<SocketAddr>,
}

#[derive(Default)]
struct Retry {
    after: Option<Instant>,
    failures: u32,
    /// A revision this machine was found to run that is newer than ours.
    newer: Option<String>,
}

impl Retry {
    fn due(&self) -> bool {
        self.after.is_none_or(|after| Instant::now() >= after)
    }
    fn failed(&mut self) {
        let delay = INTERVAL * 2_u32.pow(self.failures.min(6));
        self.failures += 1;
        self.after = Some(Instant::now() + delay.min(LONGEST_RETRY));
    }
}

pub(super) fn start(host: &Arc<Host>) -> anyhow::Result<()> {
    let Some(revision) = option_env!("DECK_REVISION") else {
        return Ok(());
    };
    let root = paths::state_dir()?;
    // A dev or test host shares its keys with nobody and must not update
    // a machine that belongs to the everyday network.
    if super::archive::isolated() {
        return Ok(());
    }
    let Some(config) = configuration(&root) else {
        return Ok(());
    };
    if config.package.is_some() || release::buildable().is_empty() {
        return Ok(());
    }
    let host = Arc::clone(host);
    std::thread::Builder::new()
        .name("release-courier".into())
        .spawn(move || {
            let mut retries: BTreeMap<String, Retry> = BTreeMap::new();
            loop {
                std::thread::sleep(INTERVAL);
                if host.work.stopping.load(Ordering::Acquire) {
                    return;
                }
                for recipient in recipients(&host) {
                    let retry = retries.entry(recipient.key.clone()).or_default();
                    if !retry.due() {
                        continue;
                    }
                    match bring_up_to_date(
                        &host,
                        &root,
                        &config,
                        revision,
                        &recipient,
                        &mut retry.newer,
                    ) {
                        Ok(true) => {
                            *retry = Retry::default();
                            tracing::info!(machine = recipient.name, revision, "updated a machine");
                        }
                        Ok(false) => {}
                        Err(error) => {
                            retry.failed();
                            tracing::warn!(
                                machine = recipient.name,
                                revision,
                                failures = retry.failures,
                                "could not update a machine: {error:#}"
                            );
                        }
                    }
                }
            }
        })?;
    Ok(())
}

fn recipients(host: &Host) -> Vec<Recipient> {
    lock(&host.work.peers)
        .values()
        .filter(|peer| host.pairing.is_paired_hex(&peer.machine.key))
        .filter_map(|peer| {
            let target = peer.machine.package.clone()?;
            release::buildable()
                .contains(&target.as_str())
                .then(|| Recipient {
                    key: peer.machine.key.clone(),
                    name: peer.machine.name.clone(),
                    target,
                    address: peer.address,
                })
        })
        .collect()
}

/// Where a machine answers and the revision it runs, or none if it is off.
fn describe(
    host: &Host,
    recipient: &Recipient,
) -> anyhow::Result<Option<(SocketAddr, Option<String>)>> {
    let open = |address| {
        Exchange::open(
            address,
            &recipient.key,
            &host.identity,
            Duration::from_secs(4),
        )
    };
    // A machine on another protocol version never links, so its new address
    // is only found here.
    let found = recipient
        .address
        .and_then(|address| Some((address, open(address).ok()?)))
        .or_else(|| {
            let address = deck_protocol::discovery::find(&recipient.key).ok()?;
            Some((address, open(address).ok()?))
        });
    let Some((address, mut exchange)) = found else {
        return Ok(None);
    };
    let (package, running) = exchange.describe()?;
    ensure!(
        package.as_ref() == Some(&recipient.target),
        "expected a machine that takes {}",
        recipient.target
    );
    Ok(Some((address, running)))
}

/// Returns whether the machine was updated. One that is off, already
/// current or ahead of this one is not a failure.
fn bring_up_to_date(
    host: &Host,
    root: &Path,
    config: &Install,
    revision: &str,
    recipient: &Recipient,
    newer: &mut Option<String>,
) -> anyhow::Result<bool> {
    let updates = root.join("updates");
    if !idle(&updates)? {
        return Ok(false);
    }
    let Some((_, running)) = describe(host, recipient)? else {
        return Ok(false);
    };
    if running.as_deref() == Some(revision) || (running.is_some() && running == *newer) {
        return Ok(false);
    }
    let Some(folder) = package_for(
        host,
        config,
        &updates,
        revision,
        &recipient.target,
        running.as_deref(),
    )?
    else {
        tracing::info!(
            machine = recipient.name,
            running,
            revision,
            "a machine runs a newer release than this one"
        );
        *newer = running;
        return Ok(false);
    };
    // Building takes long enough for this machine to start its own update,
    // or for another one to have sent the same release.
    if !idle(&updates)? {
        return Ok(false);
    }
    let Some((address, now_running)) = describe(host, recipient)? else {
        return Ok(false);
    };
    if now_running != running {
        return Ok(false);
    }
    let delivery = Delivery {
        operation: uuid::Uuid::new_v4().to_string(),
        release: Release::load(&folder)?,
        files: entries(&folder)?,
    };
    let operation = delivery.operation.clone();
    Exchange::open(address, &recipient.key, &host.identity, DELIVERY)?
        .deliver(&folder, delivery, |chunk| {
            Ok(zstd::bulk::compress(chunk, COMPRESSION)?)
        })
        .context("sending the release")?;
    install(host, address, &recipient.key, &operation)?;
    Ok(true)
}

/// Whether `running` is older than `revision` in `history`, main's commits
/// from newest to oldest. Main machines can run different releases for a
/// while. If each one sent its own, they would replace each other's forever.
fn behind(history: &str, revision: &str, running: Option<&str>) -> anyhow::Result<bool> {
    let position = |short: &str| history.lines().position(|commit| commit.starts_with(short));
    let own = position(revision).context("the running revision is not on origin's main")?;
    // A commit that never reached main cannot be newer than one that did.
    Ok(running
        .and_then(position)
        .is_none_or(|running| running > own))
}

fn entries(package: &Path) -> anyhow::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in walkdir::WalkDir::new(package).sort_by_file_name() {
        let item = item?;
        let path = item.path().strip_prefix(package)?;
        if item.file_type().is_dir()
            || path == Path::new(release::MANIFEST)
            // Only an installer needs it. An update leaves it in place.
            || path.starts_with("Deck Supervisor.app")
        {
            continue;
        }
        ensure!(item.file_type().is_file(), "unexpected link in a package");
        let mut hash = blake3::Hasher::new();
        let bytes = std::io::copy(&mut File::open(item.path())?, &mut hash)?;
        let names: Vec<_> = path
            .iter()
            .map(|part| part.to_str().context("package path is not UTF-8"))
            .collect::<anyhow::Result<_>>()?;
        entries.push(Entry {
            path: names.join("/"),
            bytes,
            hash: *hash.finalize().as_bytes(),
        });
    }
    Ok(entries)
}

/// Build the running revision for `target` once and keep it for the other
/// machines, including those that are off now. None if the machine that
/// needs it already runs a newer one.
fn package_for(
    host: &Host,
    config: &Install,
    updates: &Path,
    revision: &str,
    target: &str,
    running: Option<&str>,
) -> anyhow::Result<Option<PathBuf>> {
    let packages = updates.join("packages");
    fs::create_dir_all(&packages)?;
    let source = packages.join("checkout");
    remove(&source)?;
    let git = |cwd: &Path, args: &[&str]| -> anyhow::Result<String> {
        Ok(String::from_utf8(jobs::capture(
            Command::new("git")
                .current_dir(cwd)
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(args),
            120,
        )?)?
        .trim()
        .to_owned())
    };
    let url = git(config.source()?, &["remote", "get-url", "origin"])?;
    let result = (|| {
        // Main may have moved on. Commits alone resolve the short revision.
        git(
            &packages,
            &[
                "clone",
                "--quiet",
                "--filter=blob:none",
                "--no-checkout",
                "--single-branch",
                "--branch",
                "main",
                "--",
                &url,
                "checkout",
            ],
        )?;
        let history = git(&source, &["rev-list", "--topo-order", "HEAD"])?;
        if !behind(&history, revision, running)? {
            return Ok(None);
        }
        let folder = packages.join("built").join(format!("{revision}-{target}"));
        if !Release::load(&folder).is_ok_and(|release| release.revision.starts_with(revision)) {
            git(&source, &["checkout", "--quiet", "--detach", revision])?;
            build(host, config, &packages, &source, revision, target, &folder)?;
        }
        Ok(Some(folder))
    })();
    // A leftover checkout is removed next time. The build's own error or
    // result matters more.
    if let Err(error) = remove(&source) {
        tracing::warn!("cleaning up after a package: {error:#}");
    }
    result
}

fn build(
    host: &Host,
    config: &Install,
    packages: &Path,
    source: &Path,
    revision: &str,
    target: &str,
    folder: &Path,
) -> anyhow::Result<()> {
    let built = folder.parent().context("missing package folder")?;
    fs::create_dir_all(built)?;
    for old in fs::read_dir(built)? {
        let old = old?.path();
        // The other kinds of this revision are still wanted.
        let sibling = old != folder
            && old
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(revision));
        if !sibling {
            remove(&old)?;
        }
    }
    let mut build = Command::new(config.cargo()?);
    build
        .current_dir(source)
        // The updater's own cache holds builds for this processor only. A
        // shared folder would also make an update wait for this build.
        .env("CARGO_TARGET_DIR", packages.join("target"))
        .env("CARGO_BUILD_BUILD_DIR", packages.join("target"))
        .args(["run", "--release", "--locked", "--quiet"])
        .args(["--package", "xtask", "--", "package"])
        .arg(folder)
        .args(["--target", target]);
    pin_toolchain(&mut build, source)?;
    // An interrupted build leaves a folder without its manifest, which the
    // next attempt replaces.
    jobs::capture_until_stopped(&mut build, BUILD_SECONDS, &host.work.stopping)
        .context("building a package")?;
    let release = Release::load(folder)?;
    ensure!(
        release.revision.starts_with(revision) && release.target == target,
        "built an unexpected package"
    );
    Ok(())
}

/// The coordinator's half of an update, for a single machine.
fn install(host: &Host, address: SocketAddr, key: &str, operation: &str) -> anyhow::Result<()> {
    let call = |action| {
        let request = Request {
            operation: operation.to_owned(),
            action,
        };
        update::call(address, key, &host.identity, &request)
    };
    let wait = |seconds, done| wait(|| call(Action::Poll), Duration::from_secs(seconds), done);
    let run = || -> anyhow::Result<()> {
        call(Action::Stage)?;
        wait(60, |status| matches!(status, Status::Staged(_)))?;
        call(Action::Activate)?;
        wait(100, |status| matches!(status, Status::Healthy(_)))?;
        call(Action::Commit)?;
        wait(30, |status| matches!(status, Status::Committed))
    };
    run().inspect_err(|_| {
        if let Err(error) = call(Action::Abort) {
            tracing::warn!("could not cancel a machine's update: {error:#}");
        }
    })
}

fn wait(
    poll: impl Fn() -> anyhow::Result<Status>,
    limit: Duration,
    done: fn(&Status) -> bool,
) -> anyhow::Result<()> {
    let until = Instant::now() + limit;
    loop {
        // The host restarts halfway, so a refused connection is normal.
        let status = poll();
        match &status {
            Ok(Status::Failed(error)) => bail!("{error}"),
            Ok(status) if done(status) => return Ok(()),
            _ => ensure!(Instant::now() < until, "update stalled at {status:?}"),
        }
        std::thread::sleep(Duration::from_millis(750));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::secure;

    const REVISION: &str = "0123456789abcdef0123456789abcdef01234567";

    /// A laptop's host and a package its update would take. The second file
    /// of `docs` spans several chunks.
    fn laptop(root: &Path) -> (Host, PathBuf) {
        let bin = if cfg!(target_os = "macos") {
            root.join("Deck.app/Contents/MacOS")
        } else {
            root.join("bin")
        };
        let folder = root.join("package");
        fs::create_dir_all(folder.join("docs")).unwrap();
        fs::create_dir_all(folder.join("Deck Supervisor.app")).unwrap();
        fs::write(folder.join("Deck Supervisor.app/file"), "service").unwrap();
        for (name, _) in update::files(&bin, root).unwrap() {
            if name == Path::new("Deck.app") {
                fs::create_dir_all(folder.join("Deck.app/Contents/MacOS")).unwrap();
                fs::write(folder.join("Deck.app/Contents/MacOS/deck"), "program").unwrap();
            } else if name != Path::new("docs") {
                fs::write(folder.join(name), "program").unwrap();
            }
        }
        let large: Vec<u8> = (0..CHUNK * 2 + 77)
            .map(|index| u8::try_from(index * index % 251).unwrap())
            .collect();
        fs::write(folder.join("docs/README.md"), "guide").unwrap();
        fs::write(folder.join("docs/large"), large).unwrap();
        fs::write(folder.join("docs/empty"), "").unwrap();
        save(
            &folder.join(release::MANIFEST),
            &Release {
                target: release::WINDOWS.into(),
                revision: REVISION.into(),
            },
        )
        .unwrap();
        save(
            &root.join("install.json"),
            &serde_json::json!({"bin": bin, "package": release::WINDOWS}),
        )
        .unwrap();
        fs::create_dir(root.join("host")).unwrap();
        let (host, _events) =
            crate::tests::test_host(&root.join("host"), crate::starter::ProgramStarter);
        (host, folder)
    }

    fn delivery(package: &Path) -> Delivery {
        Delivery {
            operation: uuid::Uuid::new_v4().to_string(),
            release: Release::load(package).unwrap(),
            files: entries(package).unwrap(),
        }
    }

    /// Sends `package` to `host` over a real encrypted connection. `during`
    /// runs before each chunk leaves.
    fn send(
        host: &Host,
        package: &Path,
        delivery: Delivery,
        during: impl Fn(),
    ) -> anyhow::Result<()> {
        let keys = tempfile::tempdir().unwrap();
        let sender = secure::Identity::load_or_create_at(&keys.path().join("sender")).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (stream, _) = listener.accept().unwrap();
                let stream = secure::SharedStream::from(stream);
                let deadline = Instant::now() + Duration::from_secs(20);
                let mut handshake = DeadlineStream::new(stream.clone(), deadline);
                let (session, _) = secure::respond(&mut handshake, &host.identity).unwrap();
                let (mut reader, mut writer) = session.split(
                    BufReader::new(DeadlineStream::new(stream.clone(), deadline)),
                    stream,
                );
                let _hello: Option<deck_protocol::ClientMessage> =
                    reader.read_frame_within(1024).unwrap();
                serve(host, &mut reader, &mut writer).unwrap();
            });
            Exchange::open(address, &host.work.key, &sender, Duration::from_secs(20))?.deliver(
                package,
                delivery,
                |chunk| {
                    during();
                    Ok(zstd::bulk::compress(chunk, COMPRESSION)?)
                },
            )
        })
    }

    #[test]
    fn a_delivered_release_is_staged_intact_even_if_another_arrives_meanwhile() {
        let root = tempfile::tempdir().unwrap();
        let (host, package) = laptop(root.path());
        let delivery = delivery(&package);
        let updates = root.path().join("updates");
        let directory = updates.join(&delivery.operation);
        fs::create_dir_all(&directory).unwrap();
        assert!(stage(&directory, release::WINDOWS).is_err());

        let files = delivery.files.clone();
        send(&host, &package, delivery, || {
            let error = send(&host, &package, self::delivery(&package), || {}).unwrap_err();
            assert!(
                format!("{error:#}").contains("another machine"),
                "{error:#}"
            );
        })
        .unwrap();
        assert!(stage(&directory, release::INTEL_MAC).is_err());
        assert_eq!(stage(&directory, release::WINDOWS).unwrap(), REVISION);
        let staged = directory.join("staged");
        assert!(!staged.join("Deck Supervisor.app").exists());
        for file in files {
            assert_eq!(
                fs::read(staged.join(&file.path)).unwrap(),
                fs::read(package.join(&file.path)).unwrap(),
                "{}",
                file.path
            );
        }
    }

    #[test]
    fn a_damaged_delivery_never_becomes_an_update_and_the_sender_learns_why() {
        let root = tempfile::tempdir().unwrap();
        let (host, package) = laptop(root.path());
        let mut delivery = delivery(&package);
        // The rest of the package is still on its way when this is found.
        delivery.files[0].hash[0] ^= 1;
        let directory = root.path().join("updates").join(&delivery.operation);
        fs::create_dir_all(&directory).unwrap();
        let error = send(&host, &package, delivery, || {}).unwrap_err();
        assert!(format!("{error:#}").contains("damaged"), "{error:#}");
        assert!(stage(&directory, release::WINDOWS).is_err());
    }

    #[test]
    fn a_main_machine_never_replaces_a_newer_release_with_its_own() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::create_dir(&source).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(&source)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?} {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        fs::write(
            source.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.2.3\"\n",
        )
        .unwrap();
        git(&["add", "."]);
        let commit = || {
            git(&["commit", "--quiet", "--allow-empty", "-m", "release"]);
            git(&["rev-parse", "--short=12", "HEAD"])
        };
        let (old, new) = (commit(), commit());
        git(&["remote", "add", "origin", source.to_str().unwrap()]);
        save(
            &root.path().join("install.json"),
            &serde_json::json!({
                "bin": "bin", "source": source, "cargo": root.path().join("no-cargo")
            }),
        )
        .unwrap();
        let config: Install = load(&root.path().join("install.json")).unwrap();
        fs::create_dir(root.path().join("host")).unwrap();
        let (host, _events) =
            crate::tests::test_host(&root.path().join("host"), crate::starter::ProgramStarter);
        let updates = root.path().join("updates");
        let package = |own: &str, running: &str| {
            package_for(
                &host,
                &config,
                &updates,
                own,
                release::WINDOWS,
                Some(running),
            )
        };
        assert!(package(&old, &new).unwrap().is_none());
        // Reaching the missing compiler shows that this one would be built.
        let error = package(&new, &old).unwrap_err();
        assert!(format!("{error:#}").contains("building"), "{error:#}");
        assert!(!updates.join("packages/checkout").exists());

        let history = format!("{new}\n{old}");
        assert!(!behind(&history, &old, Some(&new)).unwrap());
        assert!(!behind(&history, &new, Some(&new)).unwrap());
        assert!(behind(&history, &old, Some("never pushed")).unwrap());
        assert!(behind(&history, &old, None).unwrap());
        assert!(behind(&history, "never pushed", Some(&old)).is_err());
    }

    #[test]
    fn a_failed_installation_is_reported_without_waiting_for_the_time_limit() {
        let started = Instant::now();
        let error = wait(
            || Ok(Status::Failed("no complete delivery".into())),
            Duration::from_secs(5),
            |status| matches!(status, Status::Committed),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "no complete delivery");
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn a_damaged_installation_record_does_not_stop_the_host() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(installed(root.path()), None);
        fs::write(root.path().join("install.json"), "{").unwrap();
        fs::create_dir(root.path().join("host")).unwrap();
        let (host, _events) =
            crate::tests::test_host(&root.path().join("host"), crate::starter::ProgramStarter);
        assert_eq!(host.work.package, None);
    }

    #[test]
    fn a_failing_machine_is_retried_less_and_less_often() {
        let mut retry = Retry::default();
        assert!(retry.due());
        let mut previous = Duration::ZERO;
        for _ in 0..40 {
            retry.failed();
            assert!(!retry.due());
            let delay = retry.after.unwrap() - Instant::now();
            assert!(delay <= LONGEST_RETRY && delay + Duration::from_secs(1) >= previous);
            previous = delay;
        }
    }

    #[test]
    fn a_rollout_in_progress_blocks_the_courier() {
        let updates = tempfile::tempdir().unwrap();
        let updates = updates.path();
        assert!(idle(updates).unwrap());
        let active = |expires| {
            save(
                &updates.join("active.json"),
                &Transaction {
                    owner: "owner".into(),
                    operation: "operation".into(),
                    expires,
                },
            )
            .unwrap();
        };
        active(now() + 60);
        assert!(!idle(updates).unwrap());
        active(0);
        assert!(idle(updates).unwrap());
        fs::write(updates.join("recover"), "operation").unwrap();
        assert!(!idle(updates).unwrap());
    }
}

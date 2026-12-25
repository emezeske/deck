//! What an installer runs on a new machine (`cargo xtask installer`): put a
//! finished build in place, start it at login, then ask the network's
//! machines to pair until someone there approves.
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    ClientMessage, HostMessage, PROTOCOL_VERSION,
    control::{Command as C, Link, Project, Reply},
    discovery, login, paths,
    release::{self, Machine, Network, Release},
    secure::{self, DeadlineStream, Identity},
    update, walk,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write as _,
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Someone has to walk to another machine or ask an agent there.
const APPROVAL: Duration = Duration::from_hours(2);
const RETRY: Duration = Duration::from_secs(3);

/// The same on every machine, so agents name one project for all of them.
fn testbench() -> Project {
    Project {
        id: "6b0f3c0e-6a53-4f0f-9d43-5f7e52a1c8d4".into(),
        name: "testbench".into(),
        remote: None,
        worktree: "c1f0a1de-2f4b-4c39-8a55-0d8c4be9f3a7".into(),
    }
}

fn say(line: impl std::fmt::Display) -> anyhow::Result<()> {
    writeln!(std::io::stdout().lock(), "{line}")?;
    Ok(())
}

pub(super) fn run(installer: &Path) -> anyhow::Result<u8> {
    let network: Network = serde_json::from_slice(&fs::read(installer.join(release::NETWORK))?)?;
    let root = paths::state_dir()?;
    fs::create_dir_all(&root)?;
    let running = login::supervised(&root)?;
    if let Some(deck) = previous(&root)? {
        if let Some(code) = hand_over(&deck, installer)? {
            return Ok(code);
        }
        say("Deck is already installed and keeps itself up to date.")?;
    } else {
        ensure!(!running, "quit Deck first");
        let target = release::own_target().context("no finished builds exist for this machine")?;
        let package = installer.join("packages").join(target);
        let release =
            Release::load(&package).context("this installer has no build for this machine")?;
        ensure!(
            release.target == target,
            "the package is for another machine"
        );
        say("Copying Deck...")?;
        install(&package, &root, target)?;
    }
    let added = trust(&root.join("host/peers.json"), &network)?;
    if running && added {
        // The host reads the list once, when it starts.
        let reload = root.join("host/reload");
        paths::write_atomically(&reload, b"")?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while reload.try_exists()? {
            ensure!(Instant::now() < deadline, "Deck did not restart");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    if !running {
        say("Starting Deck...")?;
        start(&root)?;
    }
    let source = home()?.join("Deck");
    prepare(&source)?;
    say("Deck is running. It starts again whenever you log in.")?;
    pair(&network)?;
    say("\nDone. This machine is paired and ready.")?;
    Ok(0)
}

/// Lets the installed Deck finish the setup and returns its result, or none
/// if this program is the installed one. The drive can hold an older release,
/// which must not replace the one here and may not speak the protocol the
/// network uses now.
fn hand_over(deck: &Path, installer: &Path) -> anyhow::Result<Option<u8>> {
    if fs::canonicalize(deck)? == fs::canonicalize(std::env::current_exe()?)? {
        return Ok(None);
    }
    let status = Command::new(deck)
        .arg("setup")
        .arg(installer)
        .status()
        .with_context(|| format!("running {}", deck.display()))?;
    Ok(Some(u8::from(!status.success())))
}

fn home() -> anyhow::Result<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .context("no home folder")
}

/// The command line of a complete finished build installed here. A machine
/// that compiles its own Deck is refused: this would replace it.
fn previous(root: &Path) -> anyhow::Result<Option<PathBuf>> {
    let path = root.join("install.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let installed: Value = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(
        installed["package"].is_string(),
        "this machine builds its own Deck. The installer is for other machines"
    );
    let bin = Path::new(
        installed["bin"]
            .as_str()
            .context("missing installed binary directory")?,
    );
    for (_, file) in installed_files(bin, root)? {
        // The drive can repair an installation that lost files.
        if !file.try_exists()? {
            return Ok(None);
        }
    }
    Ok(Some(
        bin.join(format!("deck{}", std::env::consts::EXE_SUFFIX)),
    ))
}

#[cfg(target_os = "macos")]
fn bin(_root: &Path) -> anyhow::Result<PathBuf> {
    Ok(paths::macos_app()?.join("Contents/MacOS"))
}

#[cfg(not(target_os = "macos"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "finding the app folder can fail on macOS"
)]
fn bin(root: &Path) -> anyhow::Result<PathBuf> {
    Ok(root.join("bin"))
}

/// What an update replaces and, on a Mac, the service it leaves alone.
fn installed_files(bin: &Path, root: &Path) -> anyhow::Result<Vec<(PathBuf, PathBuf)>> {
    let files = update::files(bin, root)?;
    #[cfg(target_os = "macos")]
    let files = [
        files,
        vec![("Deck Supervisor.app".into(), paths::macos_supervisor(root))],
    ]
    .concat();
    Ok(files)
}

/// `install.json` comes last, so an interrupted copy starts over next time.
/// A repair removes the old one first for the same reason.
fn install(package: &Path, root: &Path, target: &str) -> anyhow::Result<()> {
    let record = root.join("install.json");
    if record.try_exists()? {
        fs::remove_file(&record)?;
    }
    let bin = bin(root)?;
    for (name, path) in &installed_files(&bin, root)? {
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        }
        walk::copy(&package.join(name), path)
            .with_context(|| format!("copying {}", name.display()))?;
        #[cfg(target_os = "macos")]
        if name.extension().is_some_and(|extension| extension == "app") {
            executable(path)?;
        }
    }
    paths::write_atomically(
        &record,
        &serde_json::to_vec_pretty(&json!({"bin": bin, "package": target}))?,
    )
}

/// The drive's file system keeps no permissions.
#[cfg(target_os = "macos")]
fn executable(bundle: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    for entry in fs::read_dir(bundle.join("Contents/MacOS"))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o755))?;
        }
    }
    let status = Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict"])
        .arg(bundle)
        .status()?;
    ensure!(status.success(), "{} arrived damaged", bundle.display());
    Ok(())
}

/// Accept connections from the network's machines. Returns whether any was
/// new. They still have to approve this one.
fn trust(path: &Path, network: &Network) -> anyhow::Result<bool> {
    let mut peers: Vec<Value> = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let known = peers.len();
    let paired_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    for machine in &network.machines {
        if !peers.iter().any(|peer| {
            peer["key"]
                .as_str()
                .is_some_and(|key| key.eq_ignore_ascii_case(&machine.key))
        }) {
            peers.push(json!({
                "key": machine.key, "machine": machine.name, "paired_at": paired_at
            }));
        }
    }
    if peers.len() == known {
        return Ok(false);
    }
    fs::create_dir_all(path.parent().context("missing host folder")?)?;
    paths::write_atomically(path, &serde_json::to_vec_pretty(&peers)?)?;
    Ok(true)
}

#[cfg(not(target_os = "macos"))]
fn start(root: &Path) -> anyhow::Result<()> {
    let client = bin(root)?.join(format!("deck-client{}", std::env::consts::EXE_SUFFIX));
    login::install(&client)?;
    let mut command = Command::new(client);
    command
        .arg("--service")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    login::detach(&mut command, false);
    command.spawn().context("starting Deck")?;
    Ok(())
}

/// Through launchd, so that macOS attributes Deck's permissions to its own
/// signed service instead of this terminal.
#[cfg(target_os = "macos")]
fn start(root: &Path) -> anyhow::Result<()> {
    login::install(&paths::macos_supervisor(root).join("Contents/MacOS/deck-client"))?;
    let id = Command::new("id").arg("-u").output()?;
    let domain = format!("gui/{}", String::from_utf8(id.stdout)?.trim());
    // Fails when no earlier login loaded it, which is the usual case.
    let _unloaded = Command::new("launchctl")
        .arg("bootout")
        .arg(format!("{domain}/com.emezeske.deck"))
        .stderr(Stdio::null())
        .status()?;
    let agent = home()?.join("Library/LaunchAgents/com.emezeske.deck.plist");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        // Refused until launchd has finished unloading the earlier one.
        let output = Command::new("launchctl")
            .arg("bootstrap")
            .arg(&domain)
            .arg(&agent)
            .output()?;
        if output.status.success() {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "macOS did not start Deck: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Give agents a project to run jobs in.
fn prepare(source: &Path) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut link = loop {
        match Link::local() {
            Ok(link) => break link,
            Err(error) => ensure!(Instant::now() < deadline, "Deck did not start: {error:#}"),
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let project = testbench();
    let directory = link.directory()?;
    // Someone may have chosen another folder since an earlier setup.
    let source = directory
        .local
        .source
        .as_ref()
        .map_or_else(|| source.to_owned(), PathBuf::from);
    fs::create_dir_all(source.join(&project.name))?;
    if directory.local.source.is_none() {
        link.call(C::SetSource(source.display().to_string()))?;
    }
    if !directory
        .local
        .projects
        .iter()
        .any(|checkout| checkout.project.id == project.id)
    {
        let reply = link.call(C::Register {
            project,
            path: None,
            clone: false,
        })?;
        ensure!(matches!(reply, Reply::Checkout(_)), "unexpected reply");
    }
    Ok(())
}

enum Answer {
    Paired,
    Code(String),
}

fn pair(network: &Network) -> anyhow::Result<()> {
    let identity = Identity::load_or_create()?;
    say(format_args!(
        "\nThis machine is {} with key {}.",
        paths::machine_name(),
        secure::fingerprint(identity.public_key())
    ))?;
    say("Approve it from one of your other machines. Leave this window open.\n")?;
    let mut waiting: Vec<(&Machine, Option<String>, String)> = network
        .machines
        .iter()
        .map(|machine| (machine, None, String::new()))
        .collect();
    let deadline = Instant::now() + APPROVAL;
    loop {
        let mut left = Vec::new();
        for (machine, code, shown) in waiting {
            let (code, line) = match ask(machine, &identity, code.as_deref()) {
                Ok(Answer::Paired) => {
                    say(format_args!("{}: paired", machine.name))?;
                    continue;
                }
                Ok(Answer::Code(code)) => {
                    let line = format!("{}: waiting for approval, code {code}", machine.name);
                    (Some(code), line)
                }
                // It keeps its code: a dropped connection does not end the
                // request.
                Err(error) => (code, format!("{}: {error:#}", machine.name)),
            };
            if line != shown {
                say(&line)?;
            }
            left.push((machine, code, line));
        }
        waiting = left;
        if waiting.is_empty() {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "nobody approved this machine. Run the installer again to ask again"
        );
        std::thread::sleep(RETRY);
    }
}

fn ask(machine: &Machine, identity: &Identity, shown: Option<&str>) -> anyhow::Result<Answer> {
    // The address may have changed since the installer was made.
    ask_at(machine.address, &machine.key, identity, shown).or_else(|error| {
        match discovery::find(&machine.key) {
            Ok(address) if address != machine.address => {
                ask_at(address, &machine.key, identity, shown)
            }
            _ => Err(error),
        }
    })
}

fn ask_at(
    address: SocketAddr,
    key: &str,
    identity: &Identity,
    shown: Option<&str>,
) -> anyhow::Result<Answer> {
    let timeout = Duration::from_secs(4);
    let deadline = Instant::now() + timeout;
    let stream = TcpStream::connect_timeout(&address, timeout)
        .with_context(|| format!("cannot reach {address}"))?;
    let stream = secure::SharedStream::from(stream);
    let reader = DeadlineStream::new(stream.clone(), deadline);
    let mut stream = DeadlineStream::new(stream, deadline);
    let (session, handshake) = secure::initiate(&mut stream, identity)?;
    ensure!(
        secure::key_to_hex(&handshake.remote_key) == key,
        "another machine answers at {address}"
    );
    let (mut reader, mut writer) = session.split(reader, stream);
    writer.write_frame(&ClientMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        machine: paths::machine_name(),
        shown_code: shown.map(str::to_owned),
    })?;
    match reader.read_frame::<HostMessage>()? {
        Some(HostMessage::Welcome { .. }) => Ok(Answer::Paired),
        Some(HostMessage::PairingRequired { code }) => {
            // Same rule as a client window: only this handshake's code, or
            // the one already shown.
            ensure!(
                code == secure::pairing_code(&handshake.hash) || Some(code.as_str()) == shown,
                "sent a code from another connection"
            );
            Ok(Answer::Code(code))
        }
        Some(HostMessage::Refused { reason }) => bail!("{reason}"),
        _ => bail!("unexpected answer"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_that_compiles_deck_is_never_replaced() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("install.json");
        assert!(previous(root.path()).unwrap().is_none());
        fs::write(&file, r#"{"bin":"b","source":"s","cargo":"c"}"#).unwrap();
        assert!(previous(root.path()).is_err());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn an_interrupted_copy_starts_over_and_records_the_install_last() {
        let folder = tempfile::tempdir().unwrap();
        let (package, root) = (folder.path().join("package"), folder.path().join("state"));
        fs::create_dir_all(package.join("docs")).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(package.join("docs/README.md"), "new").unwrap();
        fs::write(root.join("docs/partial"), "old").unwrap();
        assert!(install(&package, &root, "target").is_err());
        assert!(!root.join("install.json").exists());
        let files = update::files(&root.join("bin"), &root).unwrap();
        for (name, _) in files.iter().filter(|(name, _)| name != Path::new("docs")) {
            fs::write(package.join(name), "program").unwrap();
        }
        install(&package, &root, "target").unwrap();
        let deck = previous(&root).unwrap().unwrap();
        assert_eq!(fs::read_to_string(&deck).unwrap(), "program");
        assert!(!root.join("docs/partial").exists());
        for (_, path) in files {
            assert!(path.exists(), "{}", path.display());
        }

        // An installation that lost a file can be repaired, and a repair
        // that stops partway is not taken for a complete one.
        fs::remove_file(&deck).unwrap();
        assert!(previous(&root).unwrap().is_none());
        fs::remove_dir_all(&package).unwrap();
        assert!(install(&package, &root, "target").is_err());
        assert!(!root.join("install.json").exists());
    }

    #[test]
    fn setup_from_a_drive_leaves_the_rest_to_the_installed_deck() {
        let installer = tempfile::tempdir().unwrap();
        let own = std::env::current_exe().unwrap();
        assert_eq!(hand_over(&own, installer.path()).unwrap(), None);
        // Stands in for an installed Deck whose setup fails.
        let other = std::env::var_os("CARGO").unwrap();
        let code = hand_over(Path::new(&other), installer.path()).unwrap();
        assert_eq!(code, Some(1));
    }

    #[test]
    fn trusting_the_network_keeps_other_machines_and_adds_each_once() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("host/peers.json");
        let machine = |key: &str| Machine {
            name: key.into(),
            key: key.into(),
            address: "192.0.2.1:7711".parse().unwrap(),
        };
        let network = Network {
            machines: vec![machine("aa"), machine("bb")],
        };
        fs::create_dir(root.path().join("host")).unwrap();
        fs::write(&path, r#"[{"key":"AA","machine":"mine","paired_at":4}]"#).unwrap();
        assert!(trust(&path, &network).unwrap());
        assert!(!trust(&path, &network).unwrap());
        let peers: Vec<Value> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0]["machine"], "mine");
        assert_eq!(peers[1]["key"], "bb");
    }

    #[test]
    fn asking_shows_one_code_until_it_is_approved() {
        let folder = tempfile::tempdir().unwrap();
        let load = |name: &str| Identity::load_or_create_at(&folder.path().join(name)).unwrap();
        let (host, own) = (load("host"), load("own"));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let key = secure::key_to_hex(host.public_key());
        let serve = |reply: &dyn Fn(&[u8], Option<String>) -> HostMessage| {
            let (stream, _) = listener.accept().unwrap();
            let stream = secure::SharedStream::from(stream);
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut handshake = DeadlineStream::new(stream.clone(), deadline);
            let (session, details) = secure::respond(&mut handshake, &host).unwrap();
            let (mut reader, mut writer) =
                session.split(DeadlineStream::new(stream.clone(), deadline), stream);
            let Some(ClientMessage::Hello { shown_code, .. }) = reader.read_frame().unwrap() else {
                panic!("expected a hello")
            };
            writer
                .write_frame(&reply(&details.hash, shown_code))
                .unwrap();
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                serve(&|hash, _| HostMessage::PairingRequired {
                    code: secure::pairing_code(hash),
                });
                serve(&|_, shown| HostMessage::PairingRequired {
                    code: shown.unwrap(),
                });
                serve(&|_, _| HostMessage::PairingRequired {
                    code: "forged".into(),
                });
            });
            let Answer::Code(code) = ask_at(address, &key, &own, None).unwrap() else {
                panic!("expected a code")
            };
            assert!(matches!(
                ask_at(address, &key, &own, Some(&code)).unwrap(),
                Answer::Code(again) if again == code
            ));
            assert!(ask_at(address, &key, &own, Some(&code)).is_err());
        });
    }
}

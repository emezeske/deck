//! Deck built to run on other machines, and the USB drive that installs it.
use crate::{CommandResult, Outcome, UsageError, instance, repo_root};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    control::Link,
    release::{self, Machine, Network, Release},
    walk,
};
use std::fs;
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::process::Command;

pub(crate) fn build(arguments: &[String]) -> CommandResult {
    let [folder, flag, target] = arguments else {
        return Err(UsageError(
            "package takes a new folder and --target <triple>".into(),
        ));
    };
    if flag != "--target" || !release::buildable().contains(&target.as_str()) {
        return Err(UsageError(format!(
            "this machine can package {:?}",
            release::buildable()
        )));
    }
    package(Path::new(folder), target).map_err(|error| UsageError(format!("{error:#}")))
}

fn output(program: &str, arguments: &[&str]) -> anyhow::Result<String> {
    let output = Command::new(program)
        .args(arguments)
        .current_dir(repo_root())
        .output()
        .with_context(|| format!("running {program}"))?;
    ensure!(
        output.status.success(),
        "{program} {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn package(folder: &Path, target: &str) -> anyhow::Result<Outcome> {
    let changes = output("git", &["status", "--porcelain", "--untracked-files=no"])?;
    ensure!(
        changes.is_empty(),
        "commit first: a package names the commit it was built from"
    );
    let revision = output("git", &["rev-parse", "HEAD"])?;
    if !output("rustup", &["target", "list", "--installed"])?
        .lines()
        .any(|installed| installed == target)
    {
        output("rustup", &["target", "add", target])?;
    }
    fs::create_dir(folder).with_context(|| format!("creating {}", folder.display()))?;
    if !compile(target)? {
        return Ok(Outcome::Failed);
    }
    let built = instance::target_dir().join(target).join("release");
    #[cfg(target_os = "macos")]
    let programs = crate::macos_bundle::package(&built, folder);
    #[cfg(not(target_os = "macos"))]
    let programs = instance::copy_programs(&built, folder);
    programs.map_err(|error| anyhow::anyhow!(error.0))?;
    instance::copy_docs(&folder.join("docs")).map_err(|error| anyhow::anyhow!(error.0))?;
    // Last, so an interrupted build never passes for a package.
    let release = Release {
        target: target.to_owned(),
        revision,
    };
    fs::write(
        folder.join(release::MANIFEST),
        serde_json::to_vec_pretty(&release)?,
    )?;
    println!("package: {} is in {}", release.revision, folder.display());
    Ok(Outcome::Passed)
}

fn compile(target: &str) -> anyhow::Result<bool> {
    let cargo = instance::cargo_for_build();
    // Someone is working on this machine while a host builds a package.
    #[cfg(windows)]
    let mut command = {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
        };
        // SAFETY: The pseudo handle always names this process. The programs
        // it starts from here on inherit the lower class.
        let lowered = unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) };
        ensure!(lowered != 0, "lowering the build's priority");
        cargo
    };
    #[cfg(unix)]
    let mut command = {
        let mut nice = Command::new("nice");
        nice.args(["-n", "10"]).arg(cargo.get_program());
        for (name, value) in cargo.get_envs() {
            if let Some(value) = value {
                nice.env(name, value);
            }
        }
        nice
    };
    command.args(["build", "--release", "--locked", "--target", target]);
    if cfg!(windows) {
        // A new Windows lacks the Visual C++ runtime a normal build needs.
        command.args([
            "--config",
            "build.rustflags=['-Ctarget-feature=+crt-static']",
        ]);
    } else {
        command.env("MACOSX_DEPLOYMENT_TARGET", "12.0");
    }
    let status = command
        .args(["-p", "deck-client", "-p", "deck-host", "-p", "deck"])
        .current_dir(repo_root())
        .status()
        .context("running cargo build")?;
    Ok(status.success())
}

pub(crate) fn installer(arguments: &[String]) -> CommandResult {
    let [folder, packages @ ..] = arguments else {
        return Err(UsageError(
            "installer takes a folder and at least one package".into(),
        ));
    };
    if packages.is_empty() {
        return Err(UsageError("installer needs at least one package".into()));
    }
    network()
        .and_then(|network| fill(Path::new(folder), packages, &network))
        .map_err(|error| UsageError(format!("{error:#}")))?;
    println!("installer: ready in {folder}");
    Ok(Outcome::Passed)
}

/// The machines a new one pairs with. Public keys only.
fn network() -> anyhow::Result<Network> {
    let directory = Link::local()?.directory()?;
    ensure!(
        directory.local.package.is_none(),
        "make installers on a machine that builds Deck"
    );
    let mut machines = Vec::new();
    let mut own = None;
    for peer in directory.peers {
        if peer.machine.package.is_some() {
            continue;
        }
        let address = peer
            .address
            .with_context(|| format!("{} has no known address", peer.machine.name))?;
        if own.is_none() {
            // Connecting a UDP socket sends nothing. It only picks the
            // interface that faces the other machines.
            let socket = UdpSocket::bind(("0.0.0.0", 0))?;
            socket.connect(address)?;
            let port = deck_protocol::DEFAULT_ADDRESS.parse::<SocketAddr>()?.port();
            own = Some(SocketAddr::new(socket.local_addr()?.ip(), port));
        }
        machines.push(Machine {
            name: peer.machine.name,
            key: peer.machine.key,
            address,
        });
    }
    machines.push(Machine {
        name: directory.local.name,
        key: directory.local.key,
        address: own.context("pair another machine first: this one's address is unknown")?,
    });
    Ok(Network { machines })
}

fn fill(folder: &Path, packages: &[String], network: &Network) -> anyhow::Result<()> {
    ensure!(folder.is_dir(), "{} is not a folder", folder.display());
    let mut releases = Vec::new();
    for package in packages {
        let release = Release::load(Path::new(package))?;
        releases.push((Path::new(package), release));
    }
    let revision = &releases[0].1.revision;
    for (package, release) in &releases {
        ensure!(
            release.revision == *revision,
            "{} is from another commit",
            package.display()
        );
    }
    let deck = folder.join("Deck");
    if deck.try_exists()? {
        // The drive holds other people's files. Only an installer this
        // command made is replaceable.
        if !deck.join(release::NETWORK).is_file() {
            bail!("{} exists and is not an installer", deck.display());
        }
        let replaced = fs::canonicalize(&deck)?;
        for (package, _) in &releases {
            ensure!(
                !fs::canonicalize(package)?.starts_with(&replaced),
                "{} is in the installer this replaces: copy it elsewhere first",
                package.display()
            );
        }
        fs::remove_dir_all(&deck)?;
    }
    fs::create_dir(&deck)?;
    fs::write(
        deck.join(release::NETWORK),
        serde_json::to_vec_pretty(network)?,
    )?;
    for (package, release) in &releases {
        walk::copy(package, &deck.join("packages").join(&release.target))?;
    }
    for (path, content) in [
        (
            deck.join("prepare.ps1"),
            include_str!("../installer/prepare.ps1"),
        ),
        (
            folder.join("Install Deck (Windows).cmd"),
            include_str!("../installer/windows.cmd"),
        ),
        (
            folder.join("Install Deck (Mac).command"),
            include_str!("../installer/mac.command"),
        ),
    ] {
        fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_installer_replaces_only_its_own_files_on_a_shared_drive() {
        let root = tempfile::tempdir().unwrap();
        let drive = root.path().join("drive");
        fs::create_dir(&drive).unwrap();
        fs::write(drive.join("pitches.zip"), "keep").unwrap();
        let package = |name: &str, target: &str, revision: &str| {
            let folder = root.path().join(name);
            fs::create_dir_all(folder.join("docs")).unwrap();
            fs::write(folder.join("docs/README.md"), name).unwrap();
            let release = Release {
                target: target.into(),
                revision: revision.repeat(40),
            };
            fs::write(
                folder.join(release::MANIFEST),
                serde_json::to_vec(&release).unwrap(),
            )
            .unwrap();
            folder.display().to_string()
        };
        let windows = package("windows", release::WINDOWS, "a");
        let mac = package("mac", release::INTEL_MAC, "a");
        let stale = package("stale", release::INTEL_MAC, "b");
        let network = Network {
            machines: Vec::new(),
        };
        assert!(fill(&drive, &[windows.clone(), stale], &network).is_err());
        assert!(!drive.join("Deck").exists());

        fill(&drive, &[windows.clone(), mac], &network).unwrap();
        let packages = drive.join("Deck/packages");
        assert!(
            packages
                .join(release::INTEL_MAC)
                .join("docs/README.md")
                .is_file()
        );
        let kept = packages.join(release::INTEL_MAC).display().to_string();
        assert!(fill(&drive, &[windows.clone(), kept], &network).is_err());
        assert!(packages.join(release::INTEL_MAC).is_dir());
        fill(&drive, std::slice::from_ref(&windows), &network).unwrap();
        assert!(packages.join(release::WINDOWS).is_dir());
        assert!(!packages.join(release::INTEL_MAC).exists());
        assert_eq!(
            fs::read_to_string(drive.join("pitches.zip")).unwrap(),
            "keep"
        );

        let other = root.path().join("other");
        fs::create_dir_all(other.join("Deck")).unwrap();
        fs::write(other.join("Deck/notes.txt"), "keep").unwrap();
        assert!(fill(&other, &[windows], &network).is_err());
        assert!(other.join("Deck/notes.txt").exists());
    }
}

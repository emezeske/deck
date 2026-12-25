//! Per-user login startup. No daemon runs before the desktop session.
use anyhow::Context as _;
use std::path::Path;
use std::process::Command;

/// The bundle id of the signed service launchd runs on macOS.
pub const MACOS_SUPERVISOR: &str = "io.github.emezeske.deck.supervisor";

pub fn install(client: &Path) -> anyhow::Result<()> {
    register(client).context("registering Deck at login")
}

/// Whether a Deck supervisor runs on this state folder.
pub fn supervised(root: &Path) -> anyhow::Result<bool> {
    let lock = root.join("host/service.lock");
    if !lock.exists() {
        return Ok(false);
    }
    let file = std::fs::File::options().write(true).open(lock)?;
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
pub fn detach(command: &mut Command, leave_job: bool) {
    use std::os::windows::process::CommandExt as _;
    // No console, and its own process group.
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let job = if leave_job {
        CREATE_BREAKAWAY_FROM_JOB
    } else {
        0
    };
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | job);
}

#[cfg(not(windows))]
pub fn detach(command: &mut Command, _leave_job: bool) {
    use std::os::unix::process::CommandExt as _;
    command.process_group(0);
}

#[cfg(windows)]
fn register(client: &Path) -> std::io::Result<()> {
    let status = Command::new("reg.exe")
        .args([
            "add",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "Deck",
            "/t",
            "REG_SZ",
            "/d",
            &format!("\"{}\" --service", client.display()),
            "/f",
        ])
        .status()?;
    if !status.success() {
        return Err(std::io::Error::other("writing the Deck login entry"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn register(client: &Path) -> std::io::Result<()> {
    let config = if let Some(path) = std::env::var_os("XDG_CONFIG_HOME") {
        std::path::PathBuf::from(path)
    } else {
        let home = std::env::var_os("HOME").ok_or_else(|| std::io::Error::other("missing HOME"))?;
        std::path::PathBuf::from(home).join(".config")
    };
    let folder = config.join("autostart");
    std::fs::create_dir_all(&folder)?;
    let path = client
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    std::fs::write(
        folder.join("deck.desktop"),
        format!(
            "[Desktop Entry]\nType=Application\nName=Deck\nExec=\"{path}\" --service\nTerminal=false\n"
        ),
    )
}

#[cfg(target_os = "macos")]
fn register(client: &Path) -> std::io::Result<()> {
    let home = std::env::var_os("HOME").ok_or_else(|| std::io::Error::other("missing HOME"))?;
    let home = Path::new(&home);
    let folder = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&folder)?;
    let file = folder.join("com.emezeske.deck.plist");
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map_or_else(|| home.join(".cargo"), std::path::PathBuf::from);
    std::fs::write(&file, launch_agent(client, &cargo_home)?)?;
    if !Command::new("plutil")
        .arg("-lint")
        .arg(file)
        .status()?
        .success()
    {
        return Err(std::io::Error::other("invalid Deck LaunchAgent"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn launch_agent(client: &Path, cargo_home: &Path) -> std::io::Result<String> {
    let bundle_id = MACOS_SUPERVISOR;
    let escape = |path: &Path| {
        path.to_str()
            .map(|s| {
                s.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            })
            .ok_or_else(|| std::io::Error::other("LaunchAgent paths must be UTF-8"))
    };
    let path = escape(client)?;
    // The updater invokes Cargo by absolute path but Cargo finds rustc
    // through PATH. Keep launchd's system tools first, then rustup's proxies.
    if !cargo_home.is_absolute() || cargo_home.as_os_str().as_encoded_bytes().contains(&b':') {
        return Err(std::io::Error::other(
            "CARGO_HOME must be an absolute path without a colon",
        ));
    }
    let tools = escape(&cargo_home.join("bin"))?;
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>com.emezeske.deck</string>
<key>AssociatedBundleIdentifiers</key><array><string>{bundle_id}</string></array>
<key>ProgramArguments</key><array><string>{path}</string><string>--service</string></array>
<key>EnvironmentVariables</key><dict>
<key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin:{tools}</string>
</dict>
<key>RunAtLoad</key><true/>
<key>AbandonProcessGroup</key><true/>
<key>ProcessType</key><string>Interactive</string>
</dict></plist>
"#
    ))
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn login_agent_names_the_bundle_responsible_for_local_network_access() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("login.plist");
    let client = Path::new("/Apps & Tools/deck-client");
    assert!(launch_agent(client, Path::new("/cargo:/bad")).is_err());
    let plist = launch_agent(client, Path::new("/Tools & More/.cargo")).unwrap();
    std::fs::write(&file, plist).unwrap();
    let path = Command::new("plutil")
        .args(["-extract", "EnvironmentVariables.PATH", "raw"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(path.status.success());
    assert_eq!(
        String::from_utf8(path.stdout).unwrap().trim(),
        "/usr/bin:/bin:/usr/sbin:/sbin:/Tools & More/.cargo/bin"
    );
    let output = Command::new("plutil")
        .args(["-extract", "AssociatedBundleIdentifiers.0", "raw"])
        .arg(file)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        MACOS_SUPERVISOR
    );
}

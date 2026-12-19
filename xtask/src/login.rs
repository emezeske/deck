//! Per-user login startup. No daemon runs before the desktop session.
use crate::UsageError;
use std::path::Path;
#[cfg(not(target_os = "linux"))]
use std::process::Command;

pub(super) fn install(client: &Path) -> Result<(), UsageError> {
    register(client).map_err(|error| UsageError(format!("registering Deck at login: {error}")))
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
    let folder = std::path::PathBuf::from(home).join("Library/LaunchAgents");
    std::fs::create_dir_all(&folder)?;
    let file = folder.join("com.emezeske.deck.plist");
    std::fs::write(&file, launch_agent(client))?;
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
fn launch_agent(client: &Path) -> String {
    let bundle_id = crate::macos_bundle::BUNDLE_ID;
    let path = client
        .display()
        .to_string()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>com.emezeske.deck</string>
<key>AssociatedBundleIdentifiers</key><array><string>{bundle_id}</string></array>
<key>ProgramArguments</key><array><string>{path}</string><string>--service</string></array>
<key>RunAtLoad</key><true/>
<key>AbandonProcessGroup</key><true/>
<key>ProcessType</key><string>Interactive</string>
</dict></plist>
"#
    )
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn login_agent_names_the_bundle_responsible_for_local_network_access() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("login.plist");
    std::fs::write(&file, launch_agent(Path::new("/Apps & Tools/deck-client"))).unwrap();
    let output = Command::new("plutil")
        .args(["-extract", "AssociatedBundleIdentifiers.0", "raw"])
        .arg(file)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        crate::macos_bundle::BUNDLE_ID
    );
}

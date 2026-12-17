//! Where Deck keeps its state on this machine. Every Deck folder is reached
//! through here, so `DECK_STATE_DIR` moves all of it: tests point it at a
//! temporary folder and never touch the real state.

use std::path::PathBuf;

use anyhow::Context as _;

/// The root of Deck's state: `DECK_STATE_DIR` if set, else the platform's
/// per-user state folder.
pub fn state_dir() -> anyhow::Result<PathBuf> {
    if let Some(directory) = std::env::var_os("DECK_STATE_DIR") {
        return Ok(PathBuf::from(directory));
    }
    if cfg!(windows) {
        let local = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
        return Ok(PathBuf::from(local).join("Deck"));
    }
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    if cfg!(target_os = "macos") {
        return Ok(home
            .join("Library")
            .join("Application Support")
            .join("Deck"));
    }
    Ok(std::env::var_os("XDG_STATE_HOME")
        .map_or_else(|| home.join(".local").join("state"), PathBuf::from)
        .join("deck"))
}

/// The host's state: its surfaces and their saved output.
pub fn host_dir() -> anyhow::Result<PathBuf> {
    Ok(state_dir()?.join("host"))
}

/// The client's state: its window and layout.
pub fn client_dir() -> anyhow::Result<PathBuf> {
    Ok(state_dir()?.join("client"))
}

/// The client's application id on Linux (its Wayland app id and X11
/// `WM_CLASS`), which is also the name of its desktop entry and icon there:
/// the desktop matches a window to its launcher and icon by it.
pub const APP_ID: &str = "deck";

/// This machine's name, for telling machines apart when they pair.
#[must_use]
pub fn machine_name() -> String {
    let from_environment = ["COMPUTERNAME", "HOSTNAME"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()));
    if let Some(name) = from_environment {
        return name;
    }
    // macOS and most Linux shells do not export HOSTNAME to programs.
    std::process::Command::new("uname")
        .arg("-n")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unnamed machine".to_owned())
}

/// The window title of the client for this instance: `Deck`, or for a
/// named instance (`DECK_INSTANCE=dev`), `Deck (dev)`. Dev tools find the
/// window by it.
#[must_use]
pub fn window_title() -> String {
    match std::env::var("DECK_INSTANCE") {
        Ok(instance) if !instance.is_empty() => format!("Deck ({instance})"),
        _ => "Deck".to_owned(),
    }
}

/// Records this process's id in `folder/name`, so the dev tools can stop
/// the instance it belongs to. A failure is returned for the caller to log:
/// the process works without it.
pub fn write_pid_file(folder: &std::path::Path, name: &str) -> anyhow::Result<()> {
    write_atomically(
        &folder.join(name),
        std::process::id().to_string().as_bytes(),
    )
}

/// Writes a file whole or not at all: to a temporary file beside it, then
/// renamed over it, so a crash mid-write never leaves a truncated file.
pub fn write_atomically(path: &std::path::Path, contents: &[u8]) -> anyhow::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)
            .with_context(|| format!("creating {}", folder.display()))?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, contents)
        .with_context(|| format!("writing {}", temporary.display()))?;
    std::fs::rename(&temporary, path).with_context(|| format!("replacing {}", path.display()))
}

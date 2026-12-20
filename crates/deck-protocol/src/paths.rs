//! Where Deck keeps its state on this machine. Every Deck folder is reached
//! through here, so `DECK_STATE_DIR` moves all of it: tests point it at a
//! temporary folder and never touch the real state.

use std::borrow::Cow;
use std::path::PathBuf;

use anyhow::Context as _;

/// The installed supervisor must find the live bundle even halfway through
/// a rollback, when neither the bundle nor its executables may exist.
#[cfg(target_os = "macos")]
pub fn macos_app() -> anyhow::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .context("HOME is not set")?;
    Ok(PathBuf::from(home).join("Applications/Deck.app"))
}

/// macOS attributes child privacy requests to this long-lived executable.
/// Keep it outside every target in `update::files`, including the docs tree.
#[cfg(target_os = "macos")]
#[must_use]
pub fn macos_supervisor(root: &std::path::Path) -> PathBuf {
    root.join("Deck Supervisor.app")
}

/// Human-readable spelling only. A Windows path can come from a peer even
/// on Unix, where native path parsing would treat backslashes as ordinary
/// characters. Keep the original for filesystem access and serialization.
#[must_use]
pub fn display_path(path: &str) -> Cow<'_, str> {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(path);
    };
    if matches!(rest.as_bytes(), [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic()) {
        return Cow::Borrowed(rest);
    }
    if let Some(share) = rest.strip_prefix(r"UNC\")
        && let Some((server, folder)) = share.split_once('\\')
        && !server.is_empty()
        && !folder.is_empty()
    {
        return Cow::Owned(format!(r"\\{share}"));
    }
    Cow::Borrowed(path)
}

/// The root of Deck's state: `DECK_STATE_DIR` if set, else the platform's
/// per-user state folder.
pub fn state_dir() -> anyhow::Result<PathBuf> {
    if let Some(directory) = std::env::var_os("DECK_STATE_DIR") {
        return Ok(PathBuf::from(directory));
    }
    default_state_dir()
}

/// Used by the Mac installer to check that its fixed app location and
/// the state folder containing its signing settings belong together.
pub fn default_state_dir() -> anyhow::Result<PathBuf> {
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

/// A local file watched by one Claude tab. Its contents carry no messages.
#[must_use]
pub fn claude_signal(host: &std::path::Path, session: crate::SurfaceId) -> PathBuf {
    host.join(format!("claude-{}.signal", session.0))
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
    system_host_name().unwrap_or_else(|| "unnamed machine".to_owned())
}

/// The kernel's host name, the one `uname -n` prints, read with
/// `gethostname(2)`: a call that neither starts a process nor blocks, since
/// this runs on every connection attempt.
#[cfg(target_os = "macos")]
fn system_host_name() -> Option<String> {
    unsafe extern "C" {
        fn gethostname(name: *mut std::ffi::c_char, length: usize) -> i32;
    }
    // MAXHOSTNAMELEN is 256 on macOS.
    let mut buffer = [0_u8; 256];
    // SAFETY: gethostname writes at most `length` bytes into the buffer;
    // the last byte is never handed to it, so the text always ends in a NUL.
    let result = unsafe { gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) };
    if result != 0 {
        return None;
    }
    let name = std::ffi::CStr::from_bytes_until_nul(&buffer).ok()?;
    Some(name.to_string_lossy().trim().to_owned()).filter(|name| !name.is_empty())
}

/// The kernel's host name, the one `uname -n` prints, read from a file for
/// the same reason: no process, no wait.
#[cfg(target_os = "linux")]
fn system_host_name() -> Option<String> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    Some(name.trim().to_owned()).filter(|name| !name.is_empty())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn system_host_name() -> Option<String> {
    std::process::Command::new("uname")
        .arg("-n")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// The everyday client has no instance label.
#[must_use]
pub fn instance_name() -> Option<String> {
    std::env::var("DECK_INSTANCE")
        .ok()
        .filter(|name| !name.is_empty())
}

pub const HOME_LABEL: &str = "home";
pub const GENERAL_LABEL: &str = "general";

/// The client and xtask must agree on the exact native window title.
#[must_use]
pub fn window_title(label: &str, instance: Option<&str>) -> String {
    match instance {
        Some(name) => format!("{label} ({name})"),
        None => label.to_owned(),
    }
}

/// Display the task first. Selectors and room addresses keep project/task.
#[must_use]
pub fn project_label(project: &str) -> Cow<'_, str> {
    match project.split_once('/') {
        Some((base, task)) => Cow::Owned(format!("{task}/{base}")),
        None => Cow::Borrowed(project),
    }
}

#[must_use]
pub fn location(project: Option<&str>, machine: &str) -> String {
    match project.filter(|name| !name.is_empty()) {
        Some(project) => format!("{}/{machine}", project_label(project)),
        None => machine.to_owned(),
    }
}

#[must_use]
pub fn workspace_title(project: Option<&str>, machine: &str, instance: Option<&str>) -> String {
    let project = project.unwrap_or(GENERAL_LABEL);
    window_title(&location(Some(project), machine), instance)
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

/// Each writer needs its own inode, even if another process is currently
/// publishing the same destination. A shared temporary name can truncate
/// data under a writer that has already renamed it into place.
pub(crate) fn prepare_file(
    path: &std::path::Path,
    contents: &[u8],
) -> anyhow::Result<tempfile::NamedTempFile> {
    use std::io::Write as _;
    let folder = path
        .parent()
        .with_context(|| format!("{} has no folder", path.display()))?;
    std::fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    let mut file = tempfile::NamedTempFile::new_in(folder)
        .with_context(|| format!("creating a file beside {}", path.display()))?;
    file.write_all(contents)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(file)
}

/// Replace a state file in one rename so readers always see a complete copy.
pub fn write_atomically(path: &std::path::Path, contents: &[u8]) -> anyhow::Result<()> {
    let delays: &[u64] = if cfg!(windows) {
        &[1, 2, 4, 8, 16]
    } else {
        &[]
    };
    write_with_retries(path, contents, delays)
}

/// For an event loop that schedules its own retries and cannot sleep.
pub fn write_atomically_once(path: &std::path::Path, contents: &[u8]) -> anyhow::Result<()> {
    write_with_retries(path, contents, &[])
}

fn write_with_retries(
    path: &std::path::Path,
    contents: &[u8],
    delays: &[u64],
) -> anyhow::Result<()> {
    let mut pending = prepare_file(path, contents)?;
    let start = std::time::Instant::now();
    let mut delays = delays.iter();
    loop {
        let Err(error) = pending.persist(path) else {
            return Ok(());
        };
        // Windows readers can briefly cause access denied, sharing violation
        // or lock violation. Reuse the complete file and never unlink the old one.
        if let Some(&delay) = delays.next()
            && matches!(error.error.raw_os_error(), Some(5 | 32 | 33))
            && start.elapsed() < std::time::Duration::from_millis(32)
        {
            pending = error.file;
            std::thread::sleep(std::time::Duration::from_millis(delay));
        } else {
            return Err(error).with_context(|| format!("replacing {}", path.display()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn atomic_save_survives_a_reader_that_temporarily_blocks_replacement() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("checkpoint");
        write_atomically(&path, b"previous").unwrap();
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        assert!(write_atomically(&path, b"blocked").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"previous");
        std::thread::scope(|scope| {
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("checkpoint-reader".into())
                .spawn_scoped(scope, move || {
                    receiver
                        .recv_timeout(std::time::Duration::from_secs(2))
                        .unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(4));
                    drop(reader);
                })
                .unwrap();
            sender.send(()).unwrap();
            write_atomically(&path, b"current").unwrap();
        });
        assert_eq!(std::fs::read(&path).unwrap(), b"current");
    }

    #[test]
    fn independent_writers_do_not_truncate_or_publish_each_others_files() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("state");
        let other = folder.path().join("state.tmp");
        std::fs::write(&other, b"unrelated").unwrap();
        let pending = prepare_file(&path, b"first").unwrap();
        write_atomically(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"unrelated");
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        pending.persist(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
    }

    #[test]
    fn workspace_titles_lead_with_the_project_and_distinguish_instances() {
        assert_eq!(
            workspace_title(Some("anukari/ewi"), "GLADOS", None),
            "ewi/anukari/GLADOS"
        );
        assert_eq!(
            workspace_title(Some("anukari"), "GLADOS", None),
            "anukari/GLADOS"
        );
        assert_eq!(window_title(HOME_LABEL, None), "home");
        assert_eq!(window_title("Connect", Some("dev")), "Connect (dev)");
        assert_eq!(workspace_title(None, "mac.lan", None), "general/mac.lan");
        assert_eq!(
            workspace_title(Some("General"), "mac.lan", None),
            "General/mac.lan"
        );
        assert_eq!(
            workspace_title(Some("anukari"), "GLADOS", Some("dev")),
            "anukari/GLADOS (dev)"
        );
    }

    #[test]
    fn windows_paths_are_readable_on_every_viewer() {
        assert_eq!(display_path(r"\\?\C:\Users\Ada\deck"), r"C:\Users\Ada\deck");
        assert_eq!(display_path(r"\\?\d:\"), r"d:\");
        assert_eq!(
            display_path(r"\\?\UNC\host\share\deck"),
            r"\\host\share\deck"
        );
        for path in [
            r"C:\src",
            r"\\host\share",
            "/home/ada/deck",
            r"\\?\Volume{abc}\",
            r"\\?\C:relative",
            r"\\?\UNC\host",
            r"\\.\pipe\deck",
        ] {
            assert_eq!(display_path(path), path);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn system_host_name_is_the_name_uname_prints() {
        let output = std::process::Command::new("uname")
            .arg("-n")
            .output()
            .unwrap();
        let uname = String::from_utf8(output.stdout).unwrap();
        assert_eq!(system_host_name().as_deref(), Some(uname.trim()));
    }
}

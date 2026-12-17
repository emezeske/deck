//! macOS: the login shell's `PATH` for surfaces.
//!
//! An app started from the Dock, Finder or Spotlight gets launchd's bare
//! `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`), not the one the owner's shell
//! profile builds, so programs installed by Homebrew or a vendor installer
//! (`nvim`, `claude`, `codex`) would not be found. The host therefore asks
//! the owner's login shell for its `PATH` once at start, the way editors do,
//! and starts every surface with it.

use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long the login shell may take. Profiles that start slowly (plugin
/// managers, version managers) take a second or two; past this the shell is
/// stopped and the host's own `PATH` is used.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Around the `PATH` in the shell's output, so whatever else the profile
/// prints (greetings, warnings, terminal escapes) cannot be mistaken for it.
const BEGIN: &str = "__DECK_PATH_BEGIN__";
const END: &str = "__DECK_PATH_END__";

/// The login shell's `PATH`, or `None` (logged) to keep the host's own.
pub(super) fn login_shell_path() -> Option<String> {
    let Some(shell) = std::env::var_os("SHELL").filter(|shell| !shell.is_empty()) else {
        tracing::warn!("SHELL is not set, so surfaces keep the host's PATH");
        return None;
    };
    match read_path(&shell, TIMEOUT) {
        Ok(path) => {
            tracing::info!(path, "surfaces use the login shell's PATH");
            Some(path)
        }
        Err(error) => {
            tracing::warn!(
                error = format!("{error:#}"),
                shell = %shell.to_string_lossy(),
                "could not read the login shell's PATH, so surfaces keep the host's"
            );
            None
        }
    }
}

/// Runs `shell` as an interactive login shell, which reads the profile files
/// a terminal's shell reads, and has it print its `PATH` between markers.
fn read_path(shell: &std::ffi::OsStr, timeout: Duration) -> anyhow::Result<String> {
    let mut child = Command::new(shell)
        .args([
            "-l",
            "-i",
            "-c",
            &format!("printf '\\n%s%s%s\\n' '{BEGIN}' \"$PATH\" '{END}'"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Its own process group, so a timeout stops whatever the profile
        // started too, and nothing is left holding the output pipe open.
        .process_group(0)
        .spawn()
        .map_err(|error| anyhow::anyhow!("starting the shell: {error}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("the shell's output was not piped"))?;
    // Read on a thread so the output cannot fill the pipe and stall the
    // shell while this one waits for it to exit.
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("login-shell-path".to_owned())
        .spawn(move || {
            let mut output = Vec::new();
            let read = stdout.read_to_end(&mut output).map(|_| output);
            // The receiver gives up after the timeout; nothing to tell then.
            let _unread = sender.send(read).is_err();
        })
        .map_err(|error| anyhow::anyhow!("starting the reader thread: {error}"))?;
    let deadline = Instant::now() + timeout;
    let Ok(output) = receiver.recv_timeout(timeout) else {
        stop_group(&mut child);
        anyhow::bail!("the shell did not finish within {} ms", timeout.as_millis());
    };
    let output = output.map_err(|error| anyhow::anyhow!("reading the shell: {error}"))?;
    // The output ended, so the shell is exiting; it is reaped within the
    // time left so it does not linger as a zombie.
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => anyhow::bail!("waiting for the shell: {error}"),
        }
    }
    if matches!(child.try_wait(), Ok(None)) {
        stop_group(&mut child);
    }
    parse_marked_path(&String::from_utf8_lossy(&output))
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("the shell printed no PATH between the markers"))
}

/// Ends the shell's process group and reaps the shell.
fn stop_group(child: &mut std::process::Child) {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: signals the process group this function's caller created
        // for the shell (its id is the shell's); no memory is involved.
        let killed = unsafe { kill(-pid, SIGKILL) };
        if killed != 0 {
            tracing::warn!("could not stop the login shell's process group");
        }
    }
    if let Err(error) = child.wait() {
        tracing::warn!(%error, "could not reap the login shell");
    }
}

/// The `PATH` between the last pair of markers in the shell's output, or
/// `None` if there is none or it is empty. The last pair: a profile that
/// echoes its commands could print the marker text before the real line.
fn parse_marked_path(output: &str) -> Option<&str> {
    let start = output.rfind(BEGIN)? + BEGIN.len();
    let length = output[start..].find(END)?;
    Some(&output[start..start + length]).filter(|path| !path.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_marked_path_ignores_what_the_profile_prints() {
        let output = format!(
            "Welcome!\n\x1b[1mlast login\x1b[0m\n{BEGIN}/opt/homebrew/bin:/usr/bin{END}\nbye\n"
        );
        assert_eq!(
            parse_marked_path(&output),
            Some("/opt/homebrew/bin:/usr/bin")
        );
    }

    #[test]
    fn parse_marked_path_takes_the_last_pair_and_refuses_an_empty_or_cut_one() {
        let echoed = format!("+ printf '{BEGIN}' x\n{BEGIN}/usr/bin{END}\n");
        assert_eq!(parse_marked_path(&echoed), Some("/usr/bin"));
        assert_eq!(parse_marked_path(&format!("{BEGIN}{END}")), None);
        assert_eq!(parse_marked_path(&format!("{BEGIN}/usr/bin")), None);
        assert_eq!(parse_marked_path("no markers"), None);
    }

    #[test]
    fn read_path_reads_a_login_shell() {
        // zsh is every Mac's login shell; its PATH always has /usr/bin.
        let path = read_path(std::ffi::OsStr::new("/bin/zsh"), TIMEOUT).unwrap();
        assert!(path.contains("/usr/bin"), "{path}");
    }

    #[test]
    fn read_path_stops_a_shell_that_never_finishes() {
        // A "shell" that ignores its arguments and hangs: the timeout must
        // end it rather than wait forever.
        let folder = tempfile::tempdir().unwrap();
        let script = folder.path().join("hang");
        std::fs::write(&script, "#!/bin/sh\nsleep 600\n").unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let started = Instant::now();
        let timeout = Duration::from_millis(300);
        let error = read_path(script.as_os_str(), timeout).unwrap_err();
        assert!(format!("{error:#}").contains("did not finish"), "{error:#}");
        assert!(started.elapsed() < timeout + Duration::from_secs(1));
    }
}

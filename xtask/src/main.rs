//! The repo's dev commands, run as `cargo xtask <command>`. `USAGE` is the
//! manual, and `cargo xtask help` prints it.
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command-line tool: printing is its interface"
)]

mod agent_compatibility;
mod files;
mod format;
mod hooks;
mod input;
mod instance;
mod lint;
#[cfg(target_os = "linux")]
mod linux_desktop;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod macos_bundle;
mod package;
mod packages;
mod peer;
mod prune;
mod screenshot;
mod test;
#[cfg(target_os = "linux")]
mod x11;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
Usage: cargo xtask <command> [arguments]

Commands:
  prune [--dry-run]
      Remove old redundant Deck and GPUI builds and Deck incremental caches
      in this checkout's target directory. Keep the newest of each kind
      and anything modified in the last 48 hours. --dry-run lists candidates.
      Dev, lint, test, test-ui and fuzz also check once per day.
  fmt <files>|--changed|--all [--check]
      Format Rust files with the pinned rustfmt. --check reports files that
      need formatting instead of rewriting them.
  lint --changed|--all
      Clippy, with every warning an error, over the packages the changed
      files belong to, or the whole workspace. A change to a workspace-wide
      file (the root Cargo.toml, clippy.toml, the toolchain) lints them all.
  test --changed|--all [-- <cargo test arguments>]
      cargo test over the changed packages or the whole workspace. The output
      is also written to a file under tmp/test-logs/ whose path is printed:
      read that file rather than rerunning or piping into grep.
  agent-compatibility
      Check local Codex and Claude Code handshakes and list their interfaces
      for comparison across upgrades. Runs without signing in or sending a prompt.
  test-ui
      Check focus, input and saved layouts in two temporary Deck windows.
      Uses the private display on Linux.
  fuzz <seed> <rounds>
      Exercise saved editor content, real hosts, frame updates and native
      windows in temporary state. Replay a failing seed with one round.
  check-peer <ip:port> <fingerprint> [send|receive unix|windows <token>]
      Check the encrypted connection and pairing with an everyday host.
      For a live test, run receive on one machine and send on another
      with the host's OS family and the same fresh alphanumeric token.
      Send opens a test shell and types into it. Receive checks the output
      and closes that tab. Both must see it disappear.
  dev [--network | --stop]
      Builds Deck and starts a dev instance beside the everyday one: from
      target/debug, with its state in tmp/dev-state, on port 7712. Project
      titles end in \" (dev)\". Running it again stops the old dev
      instance first; --network uses separate state and enables LAN peers on
      port 7712. --stop only stops it. On Linux the window opens on a
      private headless X display (Xvfb, :7712), where only the commands
      below can see and drive it.
  install [--restart]
      Builds a release Deck and installs it into Deck's state folder (bin/),
      where the everyday Deck runs from, so building never touches it.
      --restart stops the everyday Deck and starts the new one; its tabs come
      back from saved state. On macOS it installs ~/Applications/Deck.app
      and provisions Deck Supervisor.app in Application Support. For stable
      permissions across updates, configure Apple Development signing on
      that Mac as described in README.md.
  package <new folder> --target <triple>
      Builds the committed Deck to run on other machines of one kind:
      x86_64-pc-windows-msvc on Windows, x86_64-apple-darwin or
      aarch64-apple-darwin on macOS. Runs at low priority.
  installer <folder> <package>...
      Turns a folder, such as a USB drive, into an installer that needs no
      compiler. Adds two launchers and a Deck folder holding the packages
      and the public keys of this network's machines, and touches nothing
      else there. Replaces the Deck folder an earlier run made.
  screenshot [--dev | --window <title>] [--raise] [--out <file.png>]
      The window commands default to the local general window. Use --dev
      for the dev general window or --window for an exact title, such as
      \"anukari/GLADOS (dev)\" or \"home (dev)\".
      A PNG of the Deck client's window, even covered or unfocused, at most
      1900 pixels wide. Prints the file's path; by default it goes under
      tmp/screenshots/. Windows, macOS, and the dev instance on Linux.
      On macOS a completely covered window does not draw, so a covered dev
      window is raised to the front for the capture, and the app that was
      active gets the focus back 3 s after the last command; the everyday
      Deck is raised only with --raise, and covered without it is an error.
      Pixels are points there (one per point, not per Retina pixel), as
      click takes them. On Windows a dev window
      is lifted above the rest for the capture, without the focus, and put
      back. --raise does the same for the everyday Deck: only while the
      Captain is not using it.
  click [--dev | --window <title>] [--raise] <x> <y> [--double | --right]
      A click on the Deck client's window at a screenshot's pixel, sent to
      that window alone: the real mouse never moves, and a covered window
      works. Windows, macOS, and the dev instance on Linux. On macOS input
      needs the active window, so the dev window is raised as above unless
      it is already the active one, and the everyday Deck's with --raise
      (only while the Captain is not using it). Elsewhere input needs no
      raising, and --raise is refused.
  wheel [--dev | --window <title>] [--raise] <x> <y> <notches> [--pixels]
      Turns the mouse wheel over a screenshot's pixel of the Deck client's
      window, sent to that window alone; positive notches scroll up.
      Windows, macOS and the Linux dev instance. On macOS --pixels sends that
      many pixels as a touchpad does instead, and --raise works as for click.
  type [--dev | --window <title>] [--raise] <text>
      Typing into the Deck client's window, the same way. {enter},
      {escape}, {tab}, {backspace}, {up}, {down}, {left}, {right}, {pageup},
      {pagedown}, {shift+pageup} and {shift+pagedown} press those keys.
      Works on Windows, macOS and the Linux dev instance. On macOS
      {shift+name} holds Shift with any named key. On Windows {ctrl+tab}
      and {ctrl+shift+tab} press those chords. Typing a character
      missing from the active macOS keyboard layout fails.
  pre-commit
      The git pre-commit hook: refuses a staged diff that adds scratch
      markers (FIXME, NOCOMMIT, dbg!, todo!).
  commit-msg <file>
      The git commit-msg hook: refuses a message with AI attribution.
  install-hooks
      Installs both hooks as stubs that run this code, so they never go
      stale. Run once after cloning.

Exit status: 0 success, 1 a failed check, 2 bad usage or a missing tool.
";

/// The result of a command that ran: whether its check passed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Passed,
    Failed,
}

/// Bad usage, or a tool that could not run. Exits 2, so it can never be
/// mistaken for a check that ran and failed.
#[derive(Debug)]
pub(crate) struct UsageError(pub(crate) String);

pub(crate) type CommandResult = Result<Outcome, UsageError>;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = arguments.split_first() else {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    };
    if matches!(command.as_str(), "lint" | "test" | "test-ui" | "fuzz")
        || (command == "dev" && !rest.iter().any(|arg| arg == "--stop"))
    {
        prune::daily();
    }
    let result = match command.as_str() {
        "prune" => prune::run(rest),
        "fmt" => format::run(rest),
        "lint" => lint::run(rest),
        "test" => test::run(rest),
        "agent-compatibility" => agent_compatibility::run(rest),
        "test-ui" => instance::test_ui(rest),
        "fuzz" => instance::fuzz(rest),
        "check-peer" => peer::run(rest),
        "screenshot" => screenshot::run(rest),
        "click" => input::click(rest),
        "wheel" => input::wheel(rest),
        "dev" => instance::dev(rest),
        "install" => instance::install(rest),
        "stage" => instance::stage(rest),
        "package" => package::build(rest),
        "installer" => package::installer(rest),
        "type" => input::type_text(rest),
        "pre-commit" => hooks::pre_commit(rest),
        "commit-msg" => hooks::commit_msg(rest),
        "install-hooks" => hooks::install(rest),
        // Not in USAGE: screenshot, click and type start it themselves.
        #[cfg(target_os = "macos")]
        macos::RETURN_FOCUS_COMMAND => macos::return_focus(rest),
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(Outcome::Passed)
        }
        _ => Err(UsageError(format!(
            "unknown command: {command} (try `cargo xtask help`)"
        ))),
    };
    match result {
        Ok(Outcome::Passed) => ExitCode::SUCCESS,
        Ok(Outcome::Failed) => ExitCode::FAILURE,
        Err(UsageError(message)) => {
            eprintln!("xtask: {message}");
            ExitCode::from(2)
        }
    }
}

pub(crate) fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the repo root's xtask/ folder")
}

/// The cargo that started this run, so the toolchain stays the pinned one.
pub(crate) fn cargo() -> PathBuf {
    std::env::var_os("CARGO").map_or_else(|| PathBuf::from("cargo"), PathBuf::from)
}

pub(crate) fn is_dev_window(title: &str) -> bool {
    title.ends_with(" (dev)")
}

/// Takes `--dev` and `--window <title>` out of a command's arguments: the
/// title of the client window the command acts on (the dev instance's, the
/// one named, or else the everyday one's), and the remaining arguments.
pub(crate) fn window_title_and_rest(
    arguments: &[String],
) -> Result<(String, Vec<String>), UsageError> {
    let mut title = None;
    let general = |instance| {
        deck_protocol::paths::workspace_title(None, &deck_protocol::paths::machine_name(), instance)
    };
    let mut rest = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--dev" | "--window" if title.is_some() => {
                return Err(UsageError(
                    "choose one of --dev or --window <title>".to_owned(),
                ));
            }
            "--dev" => title = Some(general(Some("dev"))),
            "--window" => {
                let name = arguments
                    .next()
                    .filter(|name| !name.trim().is_empty() && !name.starts_with("--"))
                    .ok_or_else(|| UsageError("--window needs a window title".to_owned()))?;
                title = Some(name.clone());
            }
            _ => rest.push(argument.clone()),
        }
    }
    Ok((title.unwrap_or_else(|| general(None)), rest))
}

/// Which files or packages a command covers: the ones changed relative to
/// HEAD, or all of them.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Scope {
    Changed,
    All,
}

/// Parses a command's arguments that are exactly one of --changed or --all.
/// No scope at all is bad usage: a bare run that checked nothing and passed
/// would read as "checked, clean".
pub(crate) fn parse_scope(arguments: &[String]) -> Result<Scope, UsageError> {
    match arguments {
        [only] if only == "--changed" => Ok(Scope::Changed),
        [only] if only == "--all" => Ok(Scope::All),
        _ => Err(UsageError(
            "expected exactly one of --changed or --all (try `cargo xtask help`)".to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_options_match_the_clients_general_titles() {
        let title = format!("general/{}", deck_protocol::paths::machine_name());
        assert_eq!(window_title_and_rest(&[]).unwrap().0, title);
        assert_eq!(
            window_title_and_rest(&["--dev".into()]).unwrap().0,
            format!("{title} (dev)")
        );
    }

    #[test]
    fn is_dev_window_takes_the_dev_instance_s_windows_only() {
        assert!(is_dev_window("home (dev)"));
        assert!(is_dev_window("Connect (dev)"));
        assert!(is_dev_window("anukari/GLADOS (dev)"));
        assert!(!is_dev_window("home"));
        assert!(!is_dev_window("project (dev)/GLADOS"));
        assert!(!is_dev_window("general/GLADOS"));
        assert!(!is_dev_window("anukari/GLADOS (other)"));
    }

    #[test]
    fn an_incomplete_or_ambiguous_window_option_cannot_target_the_everyday_window() {
        for spec in [
            vec!["--window"],
            vec!["--window", ""],
            vec!["--dev", "--window", "Deck"],
        ] {
            let arguments: Vec<_> = spec.into_iter().map(str::to_owned).collect();
            assert!(window_title_and_rest(&arguments).is_err());
        }
    }
}

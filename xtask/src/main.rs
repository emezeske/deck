//! The repo's dev commands, run as `cargo xtask <command>`. `USAGE` is the
//! manual, and `cargo xtask help` prints it.
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command-line tool: printing is its interface"
)]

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
mod packages;
mod screenshot;
mod test;
#[cfg(target_os = "linux")]
mod x11;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
Usage: cargo xtask <command> [arguments]

Commands:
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
  dev [--stop]
      Builds Deck and starts a dev instance beside the everyday one: from
      target/debug, with its state in tmp/dev-state, on port 7712, in a
      window titled \"Deck (dev)\". Running it again stops the old dev
      instance first; --stop only stops it. On Linux the window opens on a
      private headless X display (Xvfb, :7712), where only the commands
      below can see and drive it.
  install [--restart]
      Builds a release Deck and installs it into Deck's state folder (bin/),
      where the everyday Deck runs from, so building never touches it.
      --restart stops the everyday Deck and starts the new one; its tabs come
      back from saved state. On macOS it installs ~/Applications/Deck.app
      instead, an app bundle with Deck's icon, signed ad hoc, which
      Spotlight and Launchpad find.
  screenshot [--dev | --window <title>] [--raise] [--out <file.png>]
      A PNG of the Deck client's window, even covered or unfocused, at most
      1900 pixels wide. Prints the file's path; by default it goes under
      tmp/screenshots/. Windows, macOS, and the dev instance on Linux.
      On macOS a completely covered window does not draw, so a covered dev
      window is raised to the front for the capture, and the app that was
      active gets the focus back 3 s after the last command; the everyday
      Deck is raised only with --raise, and covered without it is an error.
      Pixels are points there (one per point, not per Retina pixel), as
      click takes them. On Windows a window other than the everyday Deck's
      is lifted above the rest for the capture, without the focus, and put
      back. --raise does the same for the everyday Deck: only while the
      owner is not using it.
  click [--dev | --window <title>] [--raise] <x> <y> [--double | --right]
      A click on the Deck client's window at a screenshot's pixel, sent to
      that window alone: the real mouse never moves, and a covered window
      works. Windows, macOS, and the dev instance on Linux. On macOS input
      needs the active window, so the dev window is raised as above unless
      it is already the active one, and the everyday Deck's with --raise
      (only while the owner is not using it). Elsewhere input needs no
      raising, and --raise is refused.
  wheel [--dev | --window <title>] [--raise] <x> <y> <notches> [--pixels]
      Turns the mouse wheel over a screenshot's pixel of the Deck client's
      window, sent to that window alone; positive notches scroll up.
      Windows and macOS. On macOS --pixels sends that many pixels as a
      touchpad does instead, and --raise works as for click.
  type [--dev | --window <title>] [--raise] <text>
      Typing into the Deck client's window, the same way. {enter},
      {escape}, {tab}, {backspace}, {up}, {down}, {left} and {right} press
      those keys; on Windows and macOS so do {pageup}, {pagedown},
      {shift+pageup} and {shift+pagedown} (on macOS {shift+name} holds
      Shift with any named key). Windows, macOS, and the dev instance on
      Linux. On macOS each character is typed with the key that makes it
      on the active keyboard layout; one the layout lacks is an error.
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
    let result = match command.as_str() {
        "fmt" => format::run(rest),
        "lint" => lint::run(rest),
        "test" => test::run(rest),
        "screenshot" => screenshot::run(rest),
        "click" => input::click(rest),
        "wheel" => input::wheel(rest),
        "dev" => instance::dev(rest),
        "install" => instance::install(rest),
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

/// The everyday Deck's window title, which no tool ever raises.
pub(crate) const EVERYDAY_WINDOW_TITLE: &str = "Deck";

/// The dev instance's window title (`DECK_INSTANCE=dev`).
pub(crate) const DEV_WINDOW_TITLE: &str = "Deck (dev)";

/// Takes `--dev` and `--window <title>` out of a command's arguments: the
/// title of the client window the command acts on (the dev instance's, the
/// one named, or else the everyday one's), and the remaining arguments.
pub(crate) fn window_title_and_rest(arguments: &[String]) -> (String, Vec<String>) {
    let mut title = EVERYDAY_WINDOW_TITLE.to_owned();
    let mut rest = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--dev" => DEV_WINDOW_TITLE.clone_into(&mut title),
            "--window" => {
                if let Some(name) = arguments.next() {
                    title.clone_from(name);
                }
            }
            _ => rest.push(argument.clone()),
        }
    }
    (title, rest)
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

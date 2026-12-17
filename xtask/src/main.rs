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
      back from saved state.
  screenshot [--dev] [--out <file.png>]
      A PNG of the Deck client's window, even covered or unfocused, at most
      1900 pixels wide. Prints the file's path; by default it goes under
      tmp/screenshots/. Windows, and the dev instance on Linux.
  click [--dev] <x> <y> [--double | --right]
      A click on the Deck client's window at a screenshot's pixel, sent to
      that window alone: the real mouse never moves, and a covered window
      works. Windows, and the dev instance on Linux.
  type [--dev] <text>
      Typing into the Deck client's window, the same way. {enter} and
      {escape} press those keys; on Linux so do {tab}, {backspace}, {up},
      {down}, {left} and {right}. Windows, and the dev instance on Linux.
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
        "dev" => instance::dev(rest),
        "install" => instance::install(rest),
        "type" => input::type_text(rest),
        "pre-commit" => hooks::pre_commit(rest),
        "commit-msg" => hooks::commit_msg(rest),
        "install-hooks" => hooks::install(rest),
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

/// The dev instance's window title (`DECK_INSTANCE=dev`).
pub(crate) const DEV_WINDOW_TITLE: &str = "Deck (dev)";

/// Takes `--dev` out of a command's arguments: the title of the client
/// window the command acts on (the dev instance's, or the everyday one's),
/// and the remaining arguments.
pub(crate) fn window_title_and_rest(arguments: &[String]) -> (String, Vec<String>) {
    let dev = arguments.iter().any(|argument| argument == "--dev");
    let rest = arguments
        .iter()
        .filter(|argument| *argument != "--dev")
        .cloned()
        .collect();
    let title = if dev { DEV_WINDOW_TITLE } else { "Deck" };
    (title.to_owned(), rest)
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

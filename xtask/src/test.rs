//! `cargo xtask test`: cargo test, with its whole output also written to a
//! file. A failure's text is printed once; the file means nobody reruns a
//! long suite, or pipes it into grep, to see it again.

use std::fs::File;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{CommandResult, Outcome, Scope, UsageError, cargo, files, packages, parse_scope};

pub(crate) fn run(arguments: &[String]) -> CommandResult {
    let (scope_arguments, passthrough) =
        match arguments.iter().position(|argument| argument == "--") {
            Some(separator) => (&arguments[..separator], &arguments[separator + 1..]),
            None => (arguments, &[][..]),
        };
    let scope = parse_scope(scope_arguments)?;
    let mut command = Command::new(cargo());
    command.arg("test");
    match scope {
        Scope::All => {
            command.arg("--workspace");
        }
        Scope::Changed => {
            let changed = files::select(Scope::Changed, packages::PACKAGE_PATHSPECS)?;
            let names = packages::containing(&changed)?;
            if names.is_empty() {
                println!("test: no changed packages");
                return Ok(Outcome::Passed);
            }
            for name in &names {
                command.args(["--package", name]);
            }
        }
    }
    if !passthrough.is_empty() {
        command.arg("--").args(passthrough);
    }

    let (file, log_path) = create_log(&crate::repo_root().join("tmp/test-logs"))?;
    println!("test: full output in {}", log_path.display());
    let log = Mutex::new(file);
    let mut child = command
        .current_dir(crate::repo_root())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| UsageError(format!("could not run cargo test: {error}")))?;
    let stdout = child.stdout.take().expect("stdout was piped above");
    let stderr = child.stderr.take().expect("stderr was piped above");
    let copied = std::thread::scope(|scope| {
        let stdout_copy = std::thread::Builder::new()
            .name("test-stdout".to_owned())
            .spawn_scoped(scope, || tee(stdout, std::io::stdout(), &log));
        let stderr_copy = std::thread::Builder::new()
            .name("test-stderr".to_owned())
            .spawn_scoped(scope, || tee(stderr, std::io::stderr(), &log));
        // A copy thread that panicked has already printed why.
        [stdout_copy, stderr_copy]
            .into_iter()
            .all(|copy| copy.is_ok_and(|handle| handle.join().is_ok_and(|result| result.is_ok())))
    });
    let status = child
        .wait()
        .map_err(|error| UsageError(format!("could not wait for cargo test: {error}")))?;
    println!("test: full output in {}", log_path.display());
    if !copied {
        return Err(UsageError(format!(
            "could not copy cargo test's output; {} may be incomplete",
            log_path.display()
        )));
    }
    Ok(if status.success() {
        Outcome::Passed
    } else {
        Outcome::Failed
    })
}

fn create_log(directory: &std::path::Path) -> Result<(File, std::path::PathBuf), UsageError> {
    std::fs::create_dir_all(directory).map_err(|error| {
        UsageError(format!("could not create {}: {error}", directory.display()))
    })?;
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| UsageError(format!("the system clock is before 1970: {error}")))?
        .as_secs();
    let log = tempfile::Builder::new()
        .prefix(&format!("test-{seconds}-"))
        .suffix(".log")
        .tempfile_in(directory)
        .map_err(|error| {
            UsageError(format!(
                "could not create a log in {}: {error}",
                directory.display()
            ))
        })?;
    log.keep()
        .map_err(|error| UsageError(format!("could not keep test log: {error}")))
}

/// Copies a child's stream to the terminal and the shared log as it arrives.
fn tee(mut source: impl Read, mut terminal: impl Write, log: &Mutex<File>) -> std::io::Result<()> {
    let mut chunk = [0_u8; 8192];
    loop {
        let count = source.read(&mut chunk)?;
        if count == 0 {
            return Ok(());
        }
        terminal.write_all(&chunk[..count])?;
        terminal.flush()?;
        // A poisoned lock means the other copy thread panicked mid-write; the
        // bytes it left are still worth keeping, so write on.
        let mut file = log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        file.write_all(&chunk[..count])?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_test_runs_preserve_both_logs() {
        let root = tempfile::tempdir().unwrap();
        let (mut first, path) = create_log(root.path()).unwrap();
        first.write_all(b"failure").unwrap();
        drop(first);
        let (_, next) = create_log(root.path()).unwrap();
        assert_ne!(path, next);
        assert_eq!(std::fs::read(path).unwrap(), b"failure");
    }
}

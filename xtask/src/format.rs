//! `cargo xtask fmt`: rustfmt over named files, the changed ones, or all.

use std::process::Command;

use crate::{CommandResult, Outcome, Scope, UsageError, files};

const RUST_PATHSPECS: &[&str] = &[":(glob)**/*.rs"];

/// Files per rustfmt run: a Windows command line tops out at 32,767
/// characters.
const FILES_PER_BATCH: usize = 200;

pub(crate) fn run(arguments: &[String]) -> CommandResult {
    let mut check = false;
    let mut paths: Vec<String> = Vec::new();
    let mut scoped = false;
    for argument in arguments {
        match argument.as_str() {
            "--check" => check = true,
            "--changed" => {
                paths.extend(files::select(Scope::Changed, RUST_PATHSPECS)?);
                scoped = true;
            }
            "--all" => {
                paths.extend(files::select(Scope::All, RUST_PATHSPECS)?);
                scoped = true;
            }
            flag if flag.starts_with('-') => {
                return Err(UsageError(format!("unknown option for fmt: {flag}")));
            }
            path => {
                let is_rust = std::path::Path::new(path)
                    .extension()
                    .is_some_and(|extension| extension == "rs");
                if !is_rust {
                    return Err(UsageError(format!("not a Rust file: {path}")));
                }
                paths.push(path.to_owned());
                scoped = true;
            }
        }
    }
    // A bare run that formatted nothing and passed would read as "clean".
    if !scoped {
        return Err(UsageError(
            "name files, or pass --changed or --all (try `cargo xtask help`)".to_owned(),
        ));
    }
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        println!("fmt: no Rust files to format");
        return Ok(Outcome::Passed);
    }
    let mut outcome = Outcome::Passed;
    for batch in paths.chunks(FILES_PER_BATCH) {
        let mut command = Command::new("rustfmt");
        if check {
            command.arg("--check");
        }
        let status = command
            .args(batch)
            .current_dir(crate::repo_root())
            .status()
            .map_err(|error| UsageError(format!("could not run rustfmt: {error}")))?;
        if !status.success() {
            outcome = Outcome::Failed;
        }
    }
    Ok(outcome)
}

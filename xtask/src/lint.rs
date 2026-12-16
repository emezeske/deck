//! `cargo xtask lint`: clippy, with every warning an error.

use std::process::Command;

use crate::{CommandResult, Outcome, Scope, UsageError, cargo, files, packages, parse_scope};

pub(crate) fn run(arguments: &[String]) -> CommandResult {
    let scope = parse_scope(arguments)?;
    let mut command = Command::new(cargo());
    command.args(["clippy", "--all-targets", "--all-features"]);
    match scope {
        Scope::All => {
            command.arg("--workspace");
        }
        Scope::Changed => {
            let changed = files::select(Scope::Changed, packages::PACKAGE_PATHSPECS)?;
            let names = packages::containing(&changed)?;
            if names.is_empty() {
                println!("lint: no changed packages");
                return Ok(Outcome::Passed);
            }
            for name in &names {
                command.args(["--package", name]);
            }
        }
    }
    let status = command
        .args(["--", "--deny", "warnings"])
        .current_dir(crate::repo_root())
        .status()
        .map_err(|error| UsageError(format!("could not run cargo clippy: {error}")))?;
    Ok(if status.success() {
        Outcome::Passed
    } else {
        Outcome::Failed
    })
}

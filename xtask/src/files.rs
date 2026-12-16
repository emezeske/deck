//! Turning --changed and --all into file lists, for every command that takes
//! them. Callers pass git pathspecs, so scope stays each command's decision
//! while the git query, which is subtle, lives only here.

use std::process::Command;

use crate::{Scope, UsageError, repo_root};

pub(crate) fn select(scope: Scope, pathspecs: &[&str]) -> Result<Vec<String>, UsageError> {
    match scope {
        Scope::Changed => changed_files(pathspecs),
        Scope::All => all_files(pathspecs),
    }
}

/// The paths matching pathspecs that are new or modified relative to HEAD.
///
/// HEAD and not also `--cached`, deliberately: the tools read the working
/// tree, so the index is the wrong question. `--cached` only adds files whose
/// bytes on disk already match HEAD, and it brings back a file staged as new
/// and then deleted from the working tree, which `--diff-filter=d` cannot
/// catch. `--diff-filter=d` drops deleted paths, which a tool would be handed
/// as files that are not there. `ls-files --others` adds new files not yet
/// staged, which `git diff` cannot see: without it a new file goes unchecked
/// until someone stages it.
///
/// Before the first commit there is no HEAD, and every file is new.
fn changed_files(pathspecs: &[&str]) -> Result<Vec<String>, UsageError> {
    if !head_exists()? {
        return all_files(pathspecs);
    }
    let mut files = git_paths(
        &[
            &["diff", "--name-only", "--diff-filter=d", "HEAD", "--"],
            pathspecs,
        ]
        .concat(),
    )?;
    files.extend(git_paths(
        &[
            &["ls-files", "--others", "--exclude-standard", "--"],
            pathspecs,
        ]
        .concat(),
    )?);
    files.sort();
    files.dedup();
    Ok(files)
}

/// Every tracked or new but untracked path matching pathspecs. git rather
/// than a directory walk, so ignored build output is never picked up, and a
/// caller narrows the set with an `:(exclude)` pathspec rather than a second
/// filter. `--cached` still lists a file deleted from the working tree but
/// not from the index, so paths missing on disk are dropped.
fn all_files(pathspecs: &[&str]) -> Result<Vec<String>, UsageError> {
    let mut files = git_paths(
        &[
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "--",
            ],
            pathspecs,
        ]
        .concat(),
    )?;
    files.retain(|path| repo_root().join(path).is_file());
    files.sort();
    files.dedup();
    Ok(files)
}

fn head_exists() -> Result<bool, UsageError> {
    let status = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .current_dir(repo_root())
        .output()
        .map_err(|error| UsageError(format!("could not run git: {error}")))?
        .status;
    Ok(status.success())
}

/// The paths a git listing command prints. `-z` separates them with NULs and
/// leaves them unquoted: without it git quotes any path with a non-ASCII
/// byte, and a tool would be handed a name that does not exist.
fn git_paths(arguments: &[&str]) -> Result<Vec<String>, UsageError> {
    let (subcommand, rest) = arguments
        .split_first()
        .expect("callers pass a git subcommand");
    let output = Command::new("git")
        .arg(subcommand)
        .arg("-z")
        .args(rest)
        .current_dir(repo_root())
        .output()
        .map_err(|error| UsageError(format!("could not run git: {error}")))?;
    if !output.status.success() {
        return Err(UsageError(format!(
            "git {subcommand} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect())
}

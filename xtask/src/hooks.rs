//! The git hooks: pre-commit refuses scratch markers in the staged diff, and
//! commit-msg refuses AI attribution. `install-hooks` installs both as stubs
//! that run this code, never as copies, which would silently go stale.

use std::path::PathBuf;
use std::process::Command;

use crate::{CommandResult, Outcome, UsageError, repo_root};

/// Text a commit must not add. Plain substrings, matched anywhere in an
/// added line.
const BLOCKED: &[&str] = &[
    "FIXME",
    "FIMXE",
    "NOCOMMIT",
    "DO NOT SUBMIT",
    "dbg!(",
    "todo!(",
    "unimplemented!(",
];

/// This file and the files whose job is to name the blocked text.
const EXCLUDED_PATHSPECS: &[&str] = &[
    ":(exclude)xtask/src/hooks.rs",
    ":(exclude)xtask/src/main.rs",
    ":(exclude,glob)**/AGENTS.md",
    ":(exclude).claude",
];

pub(crate) fn pre_commit(arguments: &[String]) -> CommandResult {
    if !arguments.is_empty() {
        return Err(UsageError("pre-commit takes no arguments".to_owned()));
    }
    let output = Command::new("git")
        // --no-color, or color codes split the text being matched.
        .args(["diff", "--cached", "--no-color", "--", "."])
        .args(EXCLUDED_PATHSPECS)
        .current_dir(repo_root())
        .output()
        .map_err(|error| UsageError(format!("could not run git diff: {error}")))?;
    if !output.status.success() {
        return Err(UsageError(format!(
            "git diff failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let lines = blocked_lines(&String::from_utf8_lossy(&output.stdout));
    if lines.is_empty() {
        return Ok(Outcome::Passed);
    }
    eprintln!(
        "PRE-COMMIT ERROR: the staged diff adds blocked text ({})",
        BLOCKED.join(", ")
    );
    eprintln!("-------------------------------------------");
    for line in lines {
        eprintln!("{line}");
    }
    Ok(Outcome::Failed)
}

/// The lines the diff adds that contain blocked text, each under its file's
/// and hunk's header so the reader can tell where it is. Removed lines are
/// not checked: deleting a FIXME is the point of one.
fn blocked_lines(diff: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut file_header: Option<&str> = None;
    let mut hunk_header: Option<&str> = None;
    // Inside a hunk an added line can itself start with "+++" (an added
    // "++index"), so only a hunk's lines are read as additions.
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff ") {
            file_header = Some(line);
            hunk_header = None;
            in_hunk = false;
            continue;
        }
        if line.starts_with("@@") {
            hunk_header = Some(line);
            in_hunk = true;
            continue;
        }
        if !in_hunk || !line.starts_with('+') {
            continue;
        }
        if !BLOCKED.iter().any(|blocked| line.contains(blocked)) {
            continue;
        }
        if let Some(header) = file_header.take() {
            lines.push(String::new());
            lines.push(header.to_owned());
        }
        if let Some(header) = hunk_header.take() {
            lines.push(header.to_owned());
        }
        lines.push(line.to_owned());
    }
    lines
}

pub(crate) fn commit_msg(arguments: &[String]) -> CommandResult {
    let [message_path] = arguments else {
        return Err(UsageError(
            "commit-msg takes the message file's path".to_owned(),
        ));
    };
    let message = std::fs::read(message_path)
        .map_err(|error| UsageError(format!("could not read {message_path}: {error}")))?;
    let message = String::from_utf8_lossy(&message);
    let lines = attribution_lines(&message);
    if lines.is_empty() {
        return Ok(Outcome::Passed);
    }
    eprintln!("COMMIT-MSG ERROR: no AI attribution in commit messages (AGENTS.md)");
    eprintln!("-------------------------------------------");
    for line in lines {
        eprintln!("{line}");
    }
    Ok(Outcome::Failed)
}

/// The message's attribution lines: a Co-Authored-By trailer or a "Generated
/// with Claude" line. Whole lines only, so prose may still mention
/// co-authoring. Comment lines from git's editor template are ignored; git
/// strips them before committing.
fn attribution_lines(message: &str) -> Vec<&str> {
    message
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter(|line| {
            let lower = line.trim_start().to_lowercase();
            let trailer = lower
                .strip_prefix("co-authored-by")
                .is_some_and(|rest| rest.trim_start().starts_with(':'));
            trailer
                || lower.contains("generated with claude")
                || lower.contains("generated with [claude")
        })
        .collect()
}

pub(crate) fn install(arguments: &[String]) -> CommandResult {
    if !arguments.is_empty() {
        return Err(UsageError("install-hooks takes no arguments".to_owned()));
    }
    let hooks = hooks_directory()?;
    for (hook, command) in [("pre-commit", "pre-commit"), ("commit-msg", "commit-msg")] {
        let path = hooks.join(hook);
        // Removed first so an old symlink is replaced, not written through.
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(UsageError(format!(
                    "could not remove {}: {error}",
                    path.display()
                )));
            }
        }
        std::fs::write(
            &path,
            format!("#!/bin/sh\nexec cargo xtask {command} \"$@\"\n"),
        )
        .map_err(|error| UsageError(format!("could not write {}: {error}", path.display())))?;
        make_executable(&path)?;
        println!("installed {}", path.display());
    }
    Ok(Outcome::Passed)
}

fn hooks_directory() -> Result<PathBuf, UsageError> {
    let output = Command::new("git")
        .args(["rev-parse", "--git-path", "hooks"])
        .current_dir(repo_root())
        .output()
        .map_err(|error| UsageError(format!("could not run git: {error}")))?;
    if !output.status.success() {
        return Err(UsageError(format!(
            "git rev-parse failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let hooks = repo_root().join(String::from_utf8_lossy(&output.stdout).trim());
    std::fs::create_dir_all(&hooks)
        .map_err(|error| UsageError(format!("could not create {}: {error}", hooks.display())))?;
    Ok(hooks)
}

#[cfg(unix)]
fn make_executable(path: &std::path::Path) -> Result<(), UsageError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).map_err(|error| {
        UsageError(format!(
            "could not make {} executable: {error}",
            path.display()
        ))
    })
}

/// Git for Windows runs hooks through its own sh, which needs no mode bit.
#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Unix version's signature"
)]
fn make_executable(_path: &std::path::Path) -> Result<(), UsageError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,3 +1,3 @@ fn main() {
-    // FIXME: removed lines are fine
+    let value = 1; // FIXME before merging
     unchanged();
diff --git a/src/FIXME_notes.rs b/src/FIXME_notes.rs
--- a/src/FIXME_notes.rs
+++ b/src/FIXME_notes.rs
@@ -4,2 +4,3 @@
+    dbg!(value);
+++index; // NOCOMMIT
";

    #[test]
    fn blocked_lines_reports_added_lines_under_their_headers() {
        assert_eq!(
            blocked_lines(DIFF),
            vec![
                "",
                "diff --git a/src/a.rs b/src/a.rs",
                "@@ -1,3 +1,3 @@ fn main() {",
                "+    let value = 1; // FIXME before merging",
                "",
                "diff --git a/src/FIXME_notes.rs b/src/FIXME_notes.rs",
                "@@ -4,2 +4,3 @@",
                "+    dbg!(value);",
                "+++index; // NOCOMMIT",
            ]
        );
    }

    #[test]
    fn blocked_lines_is_empty_for_a_clean_diff() {
        let diff = "diff --git a/x b/x\n@@ -1 +1 @@\n-old\n+new\n";
        assert_eq!(blocked_lines(diff), Vec::<String>::new());
    }

    #[test]
    fn attribution_lines_finds_trailers_and_generated_lines() {
        let message = "Add the host\n\n\
            The co-authored-by rule stays in prose.\n\
            # Co-Authored-By: in a template comment\n\
            Co-Authored-By: Someone <someone@example.com>\n\
            \u{1f916} Generated with [Claude Code](https://claude.com/claude-code)\n";
        assert_eq!(
            attribution_lines(message),
            vec![
                "Co-Authored-By: Someone <someone@example.com>",
                "\u{1f916} Generated with [Claude Code](https://claude.com/claude-code)",
            ]
        );
    }
}

//! Reconcile and test in the task. Only a clean descendant of the current
//! main can enter the primary checkout. The Captain approves in chat: this
//! guards against accidents, since an agent has a shell anyway.
use super::{Host, git, git_command, jobs, projects::text, transfer, verify_clean, verify_update};
use crate::workbench::agent_of;
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{control::Reply, worktree::Request};
use std::path::Path;

/// What one integration publishes. Pinned at its start, so main or the task
/// moving on in the meantime stops it.
struct Change {
    head: String,
    base: String,
}

fn fetch(root: &Path, source: &Path, commit: &str) -> anyhow::Result<()> {
    // Fetch the exact object without changing FETCH_HEAD, tags or tracking
    // branches. Do not let a configured recursive fetch reach a network.
    jobs::capture(
        git_command(root)
            .args([
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--",
            ])
            .arg(dunce::simplified(source))
            .arg(commit),
        120,
    )?;
    Ok(())
}

fn check_primary(primary: &Path, expected: &str) -> anyhow::Result<()> {
    let status = crate::workbench::git::inspect(primary)?;
    ensure!(
        status.head.as_deref() == Some(expected)
            && status.branch == "main"
            && status.operation.is_none()
            && status.files.is_empty()
            && status
                .modules
                .iter()
                .all(|m| !m.dirty && m.checked_out.as_deref() == Some(m.recorded.as_str())),
        "primary must be clean and still on the main commit the task includes"
    );
    Ok(())
}

fn prepare(primary: &Path, root: &Path, change: &Change, message: &str) -> anyhow::Result<String> {
    ensure!(
        !message.trim().is_empty() && message.len() <= 8192,
        "provide a commit message up to 8192 bytes"
    );
    check_primary(primary, &change.base)?;
    verify_update(root, &change.base, &change.head)
        .context("fetch-primary, reconcile and test on the task before integrating")?;
    fetch(primary, root, &change.head)?;
    let tree = text(
        primary,
        &["rev-parse", &format!("{}^{{tree}}", change.head)],
    )?;
    ensure!(
        tree != text(primary, &["rev-parse", "HEAD^{tree}"])?,
        "no changes to integrate"
    );
    // Commit hooks run against an isolated index. A rejected or partially
    // reformatted candidate must leave both real checkouts untouched.
    // This disposable worktree never initializes submodules.
    let temp = tempfile::tempdir_in(primary.parent().context("no checkout parent")?)?;
    let candidate = temp.path().canonicalize()?.join("candidate");
    let location = dunce::simplified(&candidate);
    jobs::capture(
        git_command(primary)
            .args(["worktree", "add", "--quiet", "--detach", "--no-checkout"])
            .arg(location)
            .arg(&change.base),
        120,
    )?;
    let result = (|| -> anyhow::Result<String> {
        jobs::capture(
            git_command(&candidate).args([
                "-c",
                "submodule.recurse=false",
                "read-tree",
                "-m",
                "-u",
                &change.head,
            ]),
            120,
        )?;
        jobs::capture(git_command(&candidate).args(["commit", "-m", message]), 120)
            .context("commit rejected, main untouched")?;
        let id = transfer::revision(&candidate)?;
        ensure!(
            text(primary, &["rev-parse", &format!("{id}^{{tree}}")])? == tree
                && text(primary, &["show", "-s", "--format=%P", &id])? == change.base,
            "candidate differs from the task's changes, main untouched"
        );
        Ok(id)
    })();
    jobs::capture(
        git_command(primary)
            .args(["worktree", "remove", "--force"])
            .arg(location),
        120,
    )
    .context("removing the temporary integration checkout")?;
    result
}

fn publish(
    primary: &Path,
    root: &Path,
    name: &str,
    change: &Change,
    result: &str,
) -> anyhow::Result<()> {
    verify_clean(root, name, &change.head)?;
    check_primary(primary, &change.base)?;
    git(
        primary,
        &[
            "merge",
            "--ff-only",
            "--no-autostash",
            "--no-overwrite-ignore",
            result,
        ],
    )
    .context("publication failed, inspect main before retrying")?;
    ensure!(
        transfer::revision(primary)? == result
            && text(primary, &["symbolic-ref", "HEAD"])? == "refs/heads/main",
        "main changed during publication, inspect the checkout"
    );
    Ok(())
}

impl Host {
    pub(super) fn integration(&self, scope: &str, request: Request) -> anyhow::Result<Reply> {
        let guard = self
            .work
            .transfers
            .try_read()
            .map_err(|_| anyhow::anyhow!("another checkout operation is active, retry"))?;
        let task = self.work.checkout(scope)?;
        let (base, name) = task.project.task().context("select a secondary worktree")?;
        let id = super::lock(&self.work.registry)
            .projects
            .iter()
            .find(|c| c.project.name == base)
            .context("missing primary")?
            .project
            .id
            .clone();
        let parent = self.work.checkout(&id)?;
        let root = Path::new(&task.path);
        let primary = Path::new(&parent.path);
        ensure!(
            text(primary, &["symbolic-ref", "HEAD"])? == "refs/heads/main",
            "primary checkout must be on main"
        );
        let main = transfer::revision(primary)?;
        let (surface, message) = match request {
            Request::FetchPrimary => {
                fetch(root, primary, &main)?;
                git(
                    root,
                    &["update-ref", "--no-deref", "refs/deck/primary", &main],
                )?;
                return Ok(Reply::Text(main));
            }
            Request::Integrate { surface, message } => (surface, message),
            _ => bail!("invalid integration request"),
        };
        let check_session =
            || -> anyhow::Result<()> {
                let info = self.surface(surface)?.program.info();
                ensure!(
                    info.project.as_deref() == Some(scope) && agent_of(&info.kind).is_some(),
                    "integrate from the worktree agent itself"
                );

                for session in self.lock_surfaces().values() {
                    for buffer in session.program.buffers() {
                        let file = Path::new(&buffer.path);
                        ensure!(
                            buffer.lines.is_none()
                                || ![primary, root].iter().any(|dir| dunce::simplified(file)
                                    .starts_with(dunce::simplified(dir))),
                            "save pending editor buffers before publishing"
                        );
                    }
                }
                Ok(())
            };
        check_session()?;
        let head = transfer::revision(root)?;
        verify_clean(root, name, &head)?;
        let change = Change { head, base: main };
        let commit = prepare(primary, root, &change, &message)?;
        drop(guard);
        let _publication = self
            .work
            .transfers
            .try_write()
            .map_err(|_| anyhow::anyhow!("another checkout operation is active, retry"))?;
        ensure!(
            self.work.checkout(scope)? == task && self.work.checkout(&parent.project.id)? == parent,
            "checkout changed, retry"
        );
        check_session()?;
        ensure!(
            !self
                .work
                .jobs
                .list()?
                .iter()
                .any(|j| j.state == "running"
                    && (j.project == base || j.project == task.project.name)),
            "wait for primary and task jobs to finish"
        );
        publish(primary, root, name, &change, &commit)?;
        Ok(Reply::Text(commit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn squash_requires_the_pinned_clean_base_and_keeps_the_task() {
        let temp = tempfile::tempdir().unwrap();
        let primary = temp.path().canonicalize().unwrap().join("primary");
        let task = temp.path().canonicalize().unwrap().join("task");
        for dir in [&primary, &task] {
            std::fs::create_dir(dir).unwrap();
            git(dir, &["init", "-q", "-b", "main"]).unwrap();
            git(dir, &["config", "user.name", "Test"]).unwrap();
            git(dir, &["config", "user.email", "test@example.invalid"]).unwrap();
            git(dir, &["config", "commit.gpgsign", "false"]).unwrap();
        }
        std::fs::write(primary.join("a"), "base").unwrap();
        super::super::tests::record(&primary);
        let base = transfer::revision(&primary).unwrap();
        fetch(&task, &primary, &base).unwrap();
        git(&task, &["switch", "-c", "deck/test", &base]).unwrap();
        for value in ["edit", "final"] {
            std::fs::write(task.join("a"), value).unwrap();
            super::super::tests::record(&task);
        }
        let change = Change {
            base,
            head: transfer::revision(&task).unwrap(),
        };
        std::fs::write(primary.join("other"), "user").unwrap();
        assert!(prepare(&primary, &task, &change, "test").is_err());
        std::fs::remove_file(primary.join("other")).unwrap();
        let hook = primary.join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        git(
            &primary,
            &[
                "config",
                "core.hooksPath",
                dunce::simplified(hook.parent().unwrap()).to_str().unwrap(),
            ],
        )
        .unwrap();
        for script in ["exit 1", "echo unreviewed > a && git add a"] {
            std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            assert!(prepare(&primary, &task, &change, "test").is_err());
            check_primary(&primary, &change.base).unwrap();
        }
        std::fs::remove_file(hook).unwrap();
        let merged = prepare(&primary, &task, &change, "test").unwrap();
        std::fs::write(task.join("a"), "late").unwrap();
        assert!(publish(&primary, &task, "test", &change, &merged).is_err());
        std::fs::write(task.join("a"), "final").unwrap();
        publish(&primary, &task, "test", &change, &merged).unwrap();
        assert_ne!(merged, change.head);
        assert_eq!(transfer::revision(&task).unwrap(), change.head);
        assert_eq!(std::fs::read(primary.join("a")).unwrap(), b"final");
        assert!(prepare(&primary, &task, &change, "duplicate").is_err());
    }
}

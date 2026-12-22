//! Rebase and test in the task. Only a clean, linear descendant of the current
//! main can enter the primary checkout, which keeps each of its commits. The Captain approves in chat: this
//! guards against accidents, since an agent has a shell anyway.
use super::{Host, git, git_command, jobs, projects::text, same_modules, transfer, verify_clean};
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

const REBASE: &str = "run deck worktree fetch-primary, then git rebase refs/deck/primary, and test again before integrating";

/// Leaves both checkouts alone, whatever it finds.
fn prepare(primary: &Path, root: &Path, change: &Change) -> anyhow::Result<()> {
    let Change { head, base } = change;
    check_primary(primary, base)?;
    ensure!(head != base, "no commits to integrate");
    // The task may not have fetched main's newest commit yet.
    ensure!(
        super::commit(root, base)?
            && git(root, &["merge-base", "--is-ancestor", base, head]).is_ok(),
        "main has commits this branch is not based on: {REBASE}"
    );
    let range = format!("{base}..{head}");
    ensure!(
        git(root, &["rev-list", "--merges", &range])?.is_empty(),
        "this branch has merge commits and main stays linear: {REBASE}"
    );
    same_modules(root, base, head)?;
    fetch(primary, root, head)?;
    // This disposable worktree never initializes submodules.
    let temp = tempfile::tempdir_in(primary.parent().context("no checkout parent")?)?;
    let candidate = temp.path().canonicalize()?.join("candidate");
    let location = dunce::simplified(&candidate);
    jobs::capture(
        git_command(primary)
            .args(["worktree", "add", "--quiet", "--detach", "--no-checkout"])
            .arg(location)
            .arg(base),
        120,
    )?;
    let result = run_hooks(&candidate, temp.path(), &range, head);
    jobs::capture(
        git_command(primary)
            .args(["worktree", "remove", "--force"])
            .arg(location),
        120,
    )
    .context("removing the temporary integration checkout")?;
    result
}

/// A task's clone has none of the primary's commit hooks, so its commits have
/// not passed them. pre-commit checks the whole change at once, as staged on
/// main. commit-msg checks each message. The commits are kept as tested, so
/// a hook that edits what it checks counts as a refusal.
fn run_hooks(candidate: &Path, temp: &Path, range: &str, head: &str) -> anyhow::Result<()> {
    let hook = |name: &str, arguments: &[&std::ffi::OsStr]| {
        jobs::capture(
            git_command(candidate)
                .args(["hook", "run", "--ignore-missing", name, "--"])
                .args(arguments),
            120,
        )
    };
    jobs::capture(
        git_command(candidate).args([
            "-c",
            "submodule.recurse=false",
            "read-tree",
            "-m",
            "-u",
            head,
        ]),
        120,
    )?;
    hook("pre-commit", &[]).context("the primary's pre-commit hook refused, main untouched")?;
    ensure!(
        text(candidate, &["write-tree"])?
            == text(candidate, &["rev-parse", &format!("{head}^{{tree}}")])?,
        "the primary's pre-commit hook changed files, commit that in the task first, main untouched"
    );
    // A hook's shell may not take the extended form of a Windows path.
    let file = dunce::simplified(temp).join("message");
    for commit in text(candidate, &["rev-list", "--reverse", range])?.lines() {
        let message = git(candidate, &["show", "-s", "--format=%B", commit])?;
        std::fs::write(&file, &message)?;
        hook("commit-msg", &[file.as_os_str()]).with_context(|| {
            format!("the primary's commit-msg hook refused commit {commit}, main untouched")
        })?;
        ensure!(
            std::fs::read(&file)? == message,
            "the primary's commit-msg hook changed the message of {commit}, main untouched"
        );
    }
    Ok(())
}

fn publish(primary: &Path, root: &Path, name: &str, change: &Change) -> anyhow::Result<()> {
    verify_clean(root, name, &change.head)?;
    check_primary(primary, &change.base)?;
    git(
        primary,
        &[
            "merge",
            "--ff-only",
            "--no-autostash",
            "--no-overwrite-ignore",
            &change.head,
        ],
    )
    .context("publication failed, inspect main before retrying")?;
    ensure!(
        transfer::revision(primary)? == change.head
            && text(primary, &["symbolic-ref", "HEAD"])? == "refs/heads/main",
        "main changed during publication, inspect the checkout"
    );
    Ok(())
}

impl Host {
    pub(super) fn integration(&self, scope: &str, request: &Request) -> anyhow::Result<Reply> {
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
        let surface = match request {
            Request::FetchPrimary => {
                fetch(root, primary, &main)?;
                git(
                    root,
                    &["update-ref", "--no-deref", "refs/deck/primary", &main],
                )?;
                return Ok(Reply::Text(main));
            }
            Request::Integrate { surface } => *surface,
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
        prepare(primary, root, &change)?;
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
        publish(primary, root, name, &change)?;
        Ok(Reply::Text(change.head))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn main_takes_each_commit_of_a_clean_linear_branch_that_passes_its_hooks() {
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
        assert!(prepare(&primary, &task, &change).is_err());
        std::fs::remove_file(primary.join("other")).unwrap();
        let hooks = primary.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let path = dunce::simplified(&hooks).to_str().unwrap();
        git(&primary, &["config", "core.hooksPath", path]).unwrap();
        for (name, script, passes) in [
            ("pre-commit", "grep -q final a", true),
            ("commit-msg", "grep -q '^test$' \"$1\"", true),
            ("pre-commit", "exit 1", false),
            ("pre-commit", "echo unreviewed > a && git add a", false),
            // Refuses the first of the two commits.
            (
                "commit-msg",
                "test -e ../seen || { touch ../seen; exit 1; }",
                false,
            ),
            ("commit-msg", "echo unreviewed >> \"$1\"", false),
        ] {
            let hook = hooks.join(name);
            std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let result = prepare(&primary, &task, &change);
            assert_eq!(result.is_ok(), passes, "{script}: {result:?}");
            check_primary(&primary, &change.base).unwrap();
            std::fs::remove_file(hook).unwrap();
        }
        prepare(&primary, &task, &change).unwrap();
        std::fs::write(task.join("a"), "late").unwrap();
        assert!(publish(&primary, &task, "test", &change).is_err());
        std::fs::write(task.join("a"), "final").unwrap();
        publish(&primary, &task, "test", &change).unwrap();
        assert_eq!(transfer::revision(&task).unwrap(), change.head);
        assert_eq!(transfer::revision(&primary).unwrap(), change.head);
        assert_eq!(std::fs::read(primary.join("a")).unwrap(), b"final");

        let refusal = || {
            let change = Change {
                base: transfer::revision(&primary).unwrap(),
                head: transfer::revision(&task).unwrap(),
            };
            format!("{:#}", prepare(&primary, &task, &change).unwrap_err())
        };
        assert!(refusal().contains("no commits"));
        // Main moves on. Merging it into the task is not enough.
        std::fs::write(primary.join("other"), "main").unwrap();
        super::super::tests::record(&primary);
        std::fs::write(task.join("a"), "more").unwrap();
        super::super::tests::record(&task);
        assert!(refusal().contains("not based on"));
        let main = transfer::revision(&primary).unwrap();
        fetch(&task, &primary, &main).unwrap();
        assert!(refusal().contains("not based on"));
        let topic = transfer::revision(&task).unwrap();
        git(&task, &["merge", "-q", "-m", "merge", &main]).unwrap();
        assert!(refusal().contains("merge commits"));
        git(&task, &["reset", "-q", "--hard", &topic]).unwrap();
        git(&task, &["rebase", "-q", &main]).unwrap();
        let change = Change {
            base: main,
            head: transfer::revision(&task).unwrap(),
        };
        prepare(&primary, &task, &change).unwrap();
        publish(&primary, &task, "test", &change).unwrap();
        let commits = text(&primary, &["rev-list", "--count", "HEAD"]).unwrap();
        assert_eq!(commits, "5");
    }
}

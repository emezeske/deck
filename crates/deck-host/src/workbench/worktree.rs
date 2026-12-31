//! A registered task is a private Git repository. Check out only committed
//! files from a verified root. Never accept a destination path from a peer.
use super::{
    Host,
    git::object,
    jobs, lock,
    projects::{self, Registry, git, git_command},
    save, transfer,
};
use anyhow::{Context as _, ensure};
use deck_protocol::{
    control::{Checkout, Project, Reply, valid_name},
    worktree::{Request, valid_task_name},
};
use std::{
    io::{Seek as _, Write as _},
    path::Path,
};
use uuid::Uuid;
mod integration;
pub(super) mod pack;
mod preparation;
mod provision;

fn commit(root: &Path, id: &str) -> anyhow::Result<bool> {
    let mut input = tempfile::tempfile()?;
    writeln!(input, "{}", object(id)?)?;
    input.rewind()?;
    let result = jobs::capture_with_input(
        git_command(root).args(["cat-file", "--batch-check=%(objecttype)"]),
        10,
        &std::sync::atomic::AtomicBool::new(false),
        input.into(),
    )?;
    Ok(result == b"commit\n")
}

fn index(root: &Path, pack: std::fs::File) -> anyhow::Result<()> {
    jobs::capture_with_input(
        git_command(root).args(["index-pack", "--stdin", "--strict"]),
        pack::SECONDS,
        &std::sync::atomic::AtomicBool::new(false),
        pack.into(),
    )?;
    Ok(())
}

fn receive(root: &Path, head: &str, pack: &[u8]) -> anyhow::Result<()> {
    object(head)?;
    if !pack.is_empty() {
        ensure!(
            pack.len() <= 32 * 1024 * 1024,
            "worktree transfer exceeds 32 MiB"
        );
        let mut input = tempfile::tempfile()?;
        input.write_all(pack)?;
        input.rewind()?;
        index(root, input)?;
    }
    ensure!(commit(root, head)?, "missing worktree commit");
    Ok(())
}

fn clone_local(source: &Path, target: &Path, remote: Option<&str>) -> anyhow::Result<()> {
    jobs::capture(
        git_command(source)
            .args(["clone", "--quiet", "--local", "--no-checkout", "--", "."])
            .arg(dunce::simplified(target)),
        180,
    )?;
    ensure!(
        !target.join(".git/objects/info/alternates").try_exists()?,
        "cannot create a dependent clone"
    );
    // The temporary clone origin is a path to a writable primary. Never
    // leave it configured as a push destination.
    git(target, &["remote", "remove", "origin"])?;
    if let Some(url) = remote {
        git(target, &["remote", "add", "origin", url])?;
    }
    Ok(())
}

// A module's name can differ from its checkout path. Read only that
// mapping from the target commit, never its URLs or update commands.
fn module_names(target: &Path) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    let entries = git(
        target,
        &[
            "config",
            "--null",
            "--blob",
            "HEAD:.gitmodules",
            "--get-regexp",
            r"^submodule\..*\.path$",
        ],
    )?;
    let mut names = std::collections::BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    for entry in std::str::from_utf8(&entries)?.split_terminator('\0') {
        let (key, path) = entry.split_once('\n').context("missing submodule path")?;
        let key = key
            .strip_suffix(".path")
            .context("invalid submodule setting")?;
        ensure!(
            key.starts_with("submodule.")
                && key.len() > "submodule.".len()
                && !key.chars().any(char::is_control),
            "invalid submodule name"
        );
        ensure!(seen.insert(key), "duplicate submodule name");
        ensure!(
            names.insert(path.to_owned(), key.to_owned()).is_none(),
            "duplicate submodule path"
        );
    }
    Ok(names)
}

fn module_origin(source: &Path) -> anyhow::Result<String> {
    // Git fetch uses the first URL, while config --get returns the last.
    // Preserve the raw URL so machine-specific rewrites stay out of the clone.
    let urls = git(
        source,
        &[
            "config",
            "--local",
            "--null",
            "--get-all",
            "remote.origin.url",
        ],
    )?;
    let url = std::str::from_utf8(&urls)?
        .split_once('\0')
        .context("missing submodule origin")?
        .0;
    // A bare host/project is valid for Deck registration but Git would
    // resolve it relative to the new submodule's working directory.
    ensure!(
        url.starts_with("https://")
            || url.starts_with("ssh://git@")
            || url
                .strip_prefix("git@")
                .and_then(|ssh| ssh.split_once(':'))
                .is_some_and(|(host, _)| valid_name(host)),
        "expected an HTTPS or SSH submodule origin"
    );
    projects::remote(url)?;
    Ok(url.to_owned())
}

// Resolve gitlinks against local initialized repositories only. A task's
// .gitmodules must never cause a network fetch or select a local source.
fn modules(source: &Path, target: &Path, depth: usize) -> anyhow::Result<()> {
    ensure!(depth <= 8, "too many nested submodules");
    let tree = git(target, &["ls-tree", "-rz", "HEAD"])?;
    let mut links = tree
        .split(|b| *b == 0)
        .filter(|b| b.starts_with(b"160000 "))
        .peekable();
    if links.peek().is_none() {
        return Ok(());
    }
    let mut names = module_names(target)?;
    for line in links {
        let (entry, path) = std::str::from_utf8(line)?
            .split_once('\t')
            .context("missing gitlink path")?;
        let revision = object(
            entry
                .strip_prefix("160000 commit ")
                .context("invalid gitlink")?,
        )?;
        transfer::validate(path)?;
        let from = source.join(path);
        let to = target.join(path);
        ensure!(
            from.canonicalize()? == from && to.canonicalize()? == to,
            "submodule path redirected: {path}"
        );
        transfer::revision(&from)
            .with_context(|| format!("initialize {path} in the source checkout"))?;
        let key = names
            .remove(path)
            .with_context(|| format!("missing .gitmodules entry for {path}"))?;
        let url = module_origin(&from)
            .with_context(|| format!("set an upstream origin for {path} in the source checkout"))?;
        // Keep a normal fetch refspec in the child and register it in
        // the parent. A detached checkout alone looks uninitialized to Git.
        clone_local(&from, &to, Some(&url))?;
        if !commit(&to, revision)? {
            // Git copies only the local branches of a shallow source, and the
            // pinned commit is often on a remote branch alone.
            jobs::capture(
                git_command(&to)
                    .args(["fetch", "--quiet", "--no-tags", "--update-shallow", "--"])
                    .arg(dunce::simplified(&from))
                    .arg(revision),
                180,
            )
            .with_context(|| format!("copying the pinned commit of {path}"))?;
        }
        git(target, &["config", "--local", &format!("{key}.url"), &url])?;
        git(
            target,
            &["config", "--local", &format!("{key}.active"), "true"],
        )?;
        git(&to, &["switch", "--detach", revision])?;
        ensure!(
            transfer::revision(&to)? == revision,
            "wrong submodule revision at {path}"
        );
        modules(&from, &to, depth + 1)?;
    }
    Ok(())
}

fn prepare(
    registry: &Registry,
    source: &Checkout,
    name: &str,
    id: &str,
    head: &str,
    pack: &[u8],
) -> anyhow::Result<(Checkout, tempfile::TempDir)> {
    ensure!(
        valid_task_name(name),
        "invalid worktree name or reserved main"
    );
    ensure!(
        Uuid::parse_str(id)?.to_string() == id,
        "invalid worktree UUID"
    );
    let base = source
        .project
        .task()
        .map_or(source.project.name.as_str(), |(p, _)| p);
    ensure!(valid_name(base), "invalid primary project name");
    let root = Path::new(&source.path);
    let dir = tempfile::Builder::new()
        .prefix(&format!("{base}-wt-"))
        .tempdir_in(root.parent().context("missing project parent")?)?;
    let target = dir.path();
    clone_local(root, target, source.project.remote.as_deref())?;
    receive(target, head, pack)?;
    jobs::capture(
        git_command(target).args(["switch", "--no-track", "-c", &format!("deck/{name}"), head]),
        120,
    )?;
    modules(root, target, 0)?;
    // Each module was cloned with its own .git folder. A recursive fetch runs
    // inside that folder, where Git cannot find the module's own submodules.
    // Moving them into the parent's .git/modules, as `git submodule update`
    // lays them out, fixes that. The links are relative, so the checkout can
    // still move.
    git(target, &["submodule", "absorbgitdirs"])?;
    verify_clean(target, name, head)?;
    git(target, &["config", "--local", "deck.worktree", id])?;
    let item = Checkout {
        path: projects::folder(target)?,
        project: Project {
            name: format!("{base}/{name}"),
            id: id.into(),
            worktree: id.into(),
            remote: source.project.remote.clone(),
        },
    };
    projects::verify(&item)?;
    provision::install(registry, &item)?;
    Ok((item, dir))
}

fn available(registry: &Registry, task: &Project) -> anyhow::Result<()> {
    ensure!(
        !registry.projects.iter().chain(&registry.archived).any(|c| c
            .project
            .name
            .eq_ignore_ascii_case(&task.name)
            || c.project.id == task.id
            || c.project.worktree == task.id),
        "worktree already exists or is archived"
    );
    Ok(())
}

fn verify_clean(root: &Path, name: &str, expected: &str) -> anyhow::Result<()> {
    let status = super::git::inspect(root)?;
    ensure!(
        status.files.is_empty()
            && status.operation.is_none()
            && status
                .modules
                .iter()
                .all(|m| m.checked_out.as_deref() == Some(m.recorded.as_str()))
            && status.branch == format!("deck/{name}")
            && status.head.as_deref() == Some(expected),
        "worktree changed, dirty, or missing a pinned submodule"
    );
    Ok(())
}

fn advance(
    item: &Checkout,
    name: &str,
    previous: &str,
    head: &str,
    pack: &[u8],
) -> anyhow::Result<()> {
    let root = Path::new(&item.path);
    ensure!(
        item.project.task().is_some_and(|(_, n)| n == name),
        "different worktree"
    );
    ensure!(previous != head, "worktree already at the requested commit");
    receive(root, head, pack)?;
    same_modules(root, previous, head)?;
    verify_clean(root, name, previous)?;
    // Not a merge, since a rebase does not descend from the previous tip,
    // and not a reset, which overwrites ignored files. The previous tip stays
    // in this branch's reflog.
    let branch = format!("deck/{name}");
    // Everything new on main since the last send can be a lot to write.
    jobs::capture(
        git_command(root).args([
            "checkout",
            "--quiet",
            "--no-overwrite-ignore",
            "--no-track",
            "-B",
            &branch,
            head,
        ]),
        120,
    )?;
    verify_clean(root, name, head).context("branch moved, check the destination before retrying")
}

/// A branch that was rebased no longer descends from the copy it replaces on
/// another machine. The reflog tells that apart from commits made only there,
/// as `git push --force-if-includes` does.
fn verify_had(root: &Path, name: &str, previous: &str) -> anyhow::Result<()> {
    const MISSING: &str =
        "the other checkout has commits this branch never had, bring them here before sending";
    ensure!(commit(root, previous)?, MISSING);
    let branch = format!("refs/heads/deck/{name}");
    let tips = git(root, &["reflog", "show", "--format=%H", &branch, "--"])?;
    let mut input = tempfile::tempfile()?;
    writeln!(input, "{}\n^{branch}", object(previous)?)?;
    for tip in std::str::from_utf8(&tips)?.lines() {
        writeln!(input, "^{tip}")?;
    }
    input.rewind()?;
    let missing = jobs::capture_with_input(
        git_command(root).args(["rev-list", "--max-count=1", "--stdin"]),
        30,
        &std::sync::atomic::AtomicBool::new(false),
        input.into(),
    )?;
    ensure!(missing.is_empty(), MISSING);
    Ok(())
}

fn same_modules(root: &Path, previous: &str, head: &str) -> anyhow::Result<()> {
    ensure!(
        git(
            root,
            &[
                "diff",
                "--raw",
                "--ignore-submodules=none",
                "--no-ext-diff",
                previous,
                head,
                "--"
            ]
        )?
        .split(|b| *b == b'\n')
        .all(|line| !line.starts_with(b":160000 ") && line.get(8..14) != Some(b"160000")),
        "submodule changes require manual review"
    );
    Ok(())
}

impl Host {
    fn publish_worktrees(
        &self,
        original: &Registry,
        next: Registry,
        changing_visibility: Option<&Project>,
    ) -> anyhow::Result<()> {
        let _guard = self
            .work
            .transfers
            .try_write()
            .map_err(|_| anyhow::anyhow!("active transfer, retry later"))?;
        // Jobs take the transfer read lock. Session starts (including
        // history launches) hold the surface map through scope assignment.
        // Keep both locked until the archived scope is visible.
        let _surfaces;
        if let Some(task) = changing_visibility {
            self.quiet(&task.name)?;
            _surfaces = self.lock_surfaces();
            ensure!(
                !self
                    .lock_saved()
                    .surfaces
                    .iter()
                    .any(|s| s.project().as_deref() == Some(task.id.as_str())),
                "close the worktree tabs first"
            );
        }
        let mut registry = lock(&self.work.registry);
        ensure!(*registry == *original, "registrations changed, retry");
        save(&self.folder.join("projects.json"), &next)?;
        *registry = next;
        Ok(())
    }

    pub(super) fn worktree(&self, scope: &str, request: Request) -> anyhow::Result<Reply> {
        if matches!(request, Request::Integrate { .. } | Request::FetchPrimary) {
            return self.integration(scope, &request);
        }
        let original = lock(&self.work.registry).clone();
        let mut next = original.clone();
        if request == Request::Archived {
            return Ok(Reply::Worktrees(next.archived));
        }
        if request == Request::Restore {
            let pos = next
                .archived
                .iter()
                .position(|i| i.project.id == scope)
                .context("unknown archived worktree")?;
            let item = next.archived.remove(pos);
            next.preparations.remove(&item.project.id);
            projects::verify(&item)?;
            next.projects.push(item.clone());
            self.publish_worktrees(&original, next, Some(&item.project))?;
            return Ok(Reply::Checkout(item));
        }
        let source = self.work.checkout(scope)?;
        if request == Request::Ports {
            return Ok(Reply::Text(serde_json::to_string(
                &super::ports::assigned(&self.folder, &source)?,
            )?));
        }
        let root = Path::new(&source.path);
        let revision = transfer::revision(root)?;
        let (name, id, head, pack) = match request {
            Request::Provision => {
                let _guard = self
                    .work
                    .transfers
                    .try_write()
                    .map_err(|_| anyhow::anyhow!("checkout busy, retry"))?;
                ensure!(
                    *lock(&self.work.registry) == original,
                    "registrations changed, retry"
                );
                let (copied, kept) = provision::install(&original, &source)?;
                ensure!(
                    copied + kept > 0,
                    "no worktree files configured in the local primary's .deck"
                );
                return Ok(Reply::Text(format!(
                    "Copied {copied} files, kept {kept} existing files"
                )));
            }
            Request::RetireSpare => return self.retire_spare(&original, &source),
            Request::Prepare { arguments, seconds } => {
                return self.prewarm(&original, &source, &revision, &arguments, seconds);
            }
            Request::Claim { name } => return self.claim(&original, &source, &revision, &name),
            Request::Create { name } => (name, Uuid::new_v4().to_string(), revision, Vec::new()),
            Request::Receive {
                primary,
                name,
                id,
                head,
                previous,
                pack,
            } => {
                ensure!(revision == previous, "destination changed, check its state");
                let (base, task) = name
                    .split_once('/')
                    .context("expected a qualified worktree name")?;
                ensure!(
                    original
                        .projects
                        .iter()
                        .any(|c| c.project.name == base && c.project.id == primary),
                    "primary project identity mismatch"
                );
                if source.project.task().is_some() {
                    ensure!(
                        source.project.id == id && source.project.name == name,
                        "worktree identity mismatch"
                    );
                    let _guard = self
                        .work
                        .transfers
                        .try_write()
                        .map_err(|_| anyhow::anyhow!("active transfer"))?;
                    ensure!(
                        *lock(&self.work.registry) == original,
                        "registrations changed, retry"
                    );
                    advance(&source, task, &previous, &head, &pack)?;
                    return Ok(Reply::Checkout(source));
                }
                ensure!(source.project.id == primary, "different primary checkout");
                (task.to_owned(), id, head, pack)
            }
            Request::Archive | Request::ArchiveData { .. } => {
                ensure!(
                    source.project.task().is_some(),
                    "cannot archive the primary checkout"
                );
                let (keep, delete) = match request {
                    Request::ArchiveData { keep, delete } => (keep, delete),
                    _ => Default::default(),
                };
                let decisions = super::data::decide(&self.folder, &source, &keep, &delete)?;
                next.projects.retain(|c| c.project.id != scope);
                next.archived.push(source.clone());
                self.publish_worktrees(&original, next, Some(&source.project))?;
                // Only now is it certain that no tab or job uses them.
                decisions.carry_out().with_context(|| {
                    format!(
                        "archived, but not every task folder was moved or deleted. To finish, \
                            run deck worktree restore {} and archive it again",
                        source.project.name
                    )
                })?;
                return Ok(Reply::Done);
            }
            Request::Head => return Ok(Reply::Text(revision)),
            Request::Contains(id) => {
                return Ok(if commit(root, &id)? {
                    Reply::Done
                } else {
                    Reply::Text("missing".into())
                });
            }
            Request::Had(previous) => {
                let (_, name) = source
                    .project
                    .task()
                    .context("select a secondary worktree")?;
                verify_had(root, name, &previous)?;
                return Ok(Reply::Done);
            }
            Request::Pack { head, base } => {
                return Ok(Reply::Chunk(pack::whole(root, &revision, &head, &base)?));
            }
            Request::Restore
            | Request::Archived
            | Request::Ports
            | Request::Integrate { .. }
            | Request::FetchPrimary
            | Request::PackOpen { .. }
            | Request::PackNext
            | Request::PackAppend(_)
            | Request::PackImport { .. } => {
                anyhow::bail!("unexpected worktree request")
            }
        };
        let (item, dir) = prepare(&original, &source, &name, &id, &head, &pack)?;
        available(&next, &item.project)?;
        next.projects.push(item.clone());
        self.publish_worktrees(&original, next, None)?;
        drop(dir.keep());
        Ok(Reply::Checkout(item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    pub(super) fn record(root: &Path) {
        git(root, &["add", "."]).unwrap();
        git(
            root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=dev@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "test",
            ],
        )
        .unwrap();
    }

    #[test]
    fn submodules_require_unique_names_and_a_portable_fetch_url() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-q"]).unwrap();
        fs::write(
            root.join(".gitmodules"),
            "[submodule \"shared\"]\npath = one\npath = two\n",
        )
        .unwrap();
        record(root);
        assert_eq!(
            module_names(root).unwrap_err().to_string(),
            "duplicate submodule name"
        );
        assert!(module_origin(root).is_err());
        for url in [
            "local/project",
            "git@host/project",
            "https://user@example.invalid/project",
        ] {
            git(root, &["config", "--local", "remote.origin.url", url]).unwrap();
            assert!(module_origin(root).is_err());
        }
        let origin = "git@example.invalid:team/project.git";
        git(root, &["config", "--local", "remote.origin.url", origin]).unwrap();
        git(
            root,
            &[
                "remote",
                "set-url",
                "--add",
                "origin",
                "https://example.invalid/second",
            ],
        )
        .unwrap();
        assert_eq!(module_origin(root).unwrap(), origin);
    }

    #[test]
    fn a_shallow_submodule_pinned_to_a_remote_branch_is_copied() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory.path().canonicalize().unwrap();
        let upstream = folder.join("upstream");
        fs::create_dir(&upstream).unwrap();
        git(&upstream, &["init", "-q", "-b", "main"]).unwrap();
        for text in ["one", "two"] {
            fs::write(upstream.join("file"), text).unwrap();
            record(&upstream);
        }
        git(&upstream, &["switch", "-qc", "feature"]).unwrap();
        fs::write(upstream.join("file"), "pinned").unwrap();
        record(&upstream);
        let pinned = transfer::revision(&upstream).unwrap();

        let primary = folder.join("primary");
        fs::create_dir(&primary).unwrap();
        git(&primary, &["init", "-q", "-b", "main"]).unwrap();
        let module = primary.join("sub");
        let source = dunce::simplified(&upstream).display().to_string();
        let clone = ["clone", "-q", "--no-local", "--depth=1", "--branch=main"];
        git(&primary, &[&clone[..], &[&source, "sub"]].concat()).unwrap();
        let branch = "feature:refs/remotes/origin/feature";
        git(&module, &["fetch", "-q", "--depth=1", "origin", branch]).unwrap();
        let url = "https://example.invalid/sub";
        git(&module, &["remote", "set-url", "origin", url]).unwrap();
        fs::write(
            primary.join(".gitmodules"),
            format!("[submodule \"sub\"]\npath = sub\nurl = {url}\n"),
        )
        .unwrap();
        git(&module, &["checkout", "-q", "--detach", &pinned]).unwrap();
        record(&primary);
        git(&module, &["checkout", "-q", "main"]).unwrap();

        let target = folder.join("target");
        clone_local(&primary, &target, None).unwrap();
        git(&target, &["checkout", "-q", "main"]).unwrap();
        modules(&primary, &target, 0).unwrap();
        assert_eq!(fs::read(target.join("sub/file")).unwrap(), b"pinned");
    }

    #[test]
    fn worktree_commit_transfer_is_scoped_clean_and_reversible_by_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().join("primary");
        let state = tmp.path().join("host");
        fs::create_dir(&state).unwrap();
        fs::create_dir(&primary).unwrap();
        git(&primary, &["init", "-q", "-b", "main"]).unwrap();
        fs::write(primary.join("a"), "committed").unwrap();
        fs::write(primary.join(".gitignore"), "ignored\n").unwrap();
        let module = primary.join("sub");
        fs::create_dir(&module).unwrap();
        git(&module, &["init", "-q"]).unwrap();
        let upstream = "https://example.invalid/upstream.git";
        git(&module, &["remote", "add", "origin", upstream]).unwrap();
        let nested = module.join("nested");
        fs::create_dir(&nested).unwrap();
        git(&nested, &["init", "-q"]).unwrap();
        git(&nested, &["remote", "add", "origin", upstream]).unwrap();
        fs::write(nested.join("inside"), "nested").unwrap();
        record(&nested);
        fs::write(
            module.join(".gitmodules"),
            "[submodule \"other name\"]\npath = nested\nurl = https://example.invalid/other\n",
        )
        .unwrap();
        fs::write(module.join("file"), "module").unwrap();
        record(&module);
        fs::write(
            primary.join(".gitmodules"),
            "[submodule \"sub\"]\npath = sub\nurl = https://example.invalid/sub\n",
        )
        .unwrap();
        record(&primary);
        fs::write(module.join("file"), "dirty").unwrap();
        fs::write(primary.join("a"), "dirty").unwrap();
        git(&primary, &["add", "a"]).unwrap();
        fs::write(primary.join("ignored"), "private").unwrap();
        let id = Uuid::new_v4().to_string();
        let (host, _events) = crate::tests::test_host(&state, crate::starter::ProgramStarter);
        host.command(
            None,
            super::super::Command::Register {
                project: Project {
                    id: id.clone(),
                    name: "test".into(),
                    remote: None,
                    worktree: Uuid::new_v4().to_string(),
                },
                path: Some(primary.display().to_string()),
                clone: false,
            },
        )
        .unwrap();
        let create = |name: &str| host.worktree(&id, Request::Create { name: name.into() });
        for name in ["../a", "main", "MAIN", "foo/bar", "a..b", "a.lock"] {
            assert!(create(name).is_err());
        }
        let Reply::Checkout(a) = create("one").unwrap() else {
            panic!()
        };
        let base = transfer::revision(Path::new(&a.path)).unwrap();
        let Reply::Checkout(b) = host
            .worktree(
                &id,
                Request::Receive {
                    primary: id.clone(),
                    name: "test/two".into(),
                    id: Uuid::new_v4().to_string(),
                    head: base.clone(),
                    previous: base.clone(),
                    pack: Vec::new(),
                },
            )
            .unwrap()
        else {
            panic!()
        };
        let root = Path::new(&a.path);
        let target = Path::new(&b.path);
        assert_eq!(fs::read(root.join("a")).unwrap(), b"committed");
        assert_eq!(fs::read(root.join("sub/file")).unwrap(), b"module");
        let status = projects::text(root, &["submodule", "status", "--recursive"]).unwrap();
        assert_eq!(status.lines().count(), 2, "{status}");
        assert!(
            status
                .lines()
                .all(|line| !line.starts_with(['-', '+', 'U'])),
            "{status}"
        );
        for (parent, name, path) in [
            (root.to_owned(), "sub", "sub"),
            (root.join("sub"), "other name", "nested"),
        ] {
            assert_eq!(
                projects::text(
                    &parent,
                    &[
                        "config",
                        "--local",
                        "--get",
                        &format!("submodule.{name}.url")
                    ]
                )
                .unwrap(),
                upstream
            );
            assert_eq!(
                projects::text(&parent.join(path), &["remote", "get-url", "origin"]).unwrap(),
                upstream
            );
            assert_eq!(
                projects::text(
                    &parent.join(path),
                    &["config", "--get", "remote.origin.fetch"]
                )
                .unwrap(),
                "+refs/heads/*:refs/remotes/origin/*"
            );
        }
        // A recursive fetch, the default with submodule.recurse, finds nested
        // modules only in the layout `git submodule update` makes.
        jobs::capture(
            git_command(root)
                .args(["-c", "protocol.file.allow=always", "-c"])
                .arg(format!("url.{}.insteadOf={upstream}", module.display()))
                .args(["fetch", "--quiet", "--recurse-submodules=yes"])
                .arg(&primary),
            30,
        )
        .unwrap();
        assert!(!root.join("ignored").exists());
        assert_eq!(host.work.checkout(&a.project.id).unwrap(), a);
        assert!(host.worktree(&id, Request::Archive).is_err());
        let mut registration = b.project.clone();
        "renamed".clone_into(&mut registration.name);
        assert!(
            lock(&host.work.registry)
                .clone()
                .register(registration, None, false, true)
                .is_err()
        );
        let tab = host
            .open(&deck_protocol::SurfaceKind::Files, b.path.clone())
            .unwrap();
        assert!(host.worktree(&b.project.id, Request::Archive).is_err());
        host.close(tab).unwrap();
        let missing = tmp.path().join("missing");
        fs::rename(target.join("sub"), &missing).unwrap();
        fs::create_dir(target.join("sub")).unwrap();
        assert!(verify_clean(target, "two", &base).is_err());
        fs::remove_dir(target.join("sub")).unwrap();
        fs::rename(missing, target.join("sub")).unwrap();
        fs::write(target.join("sub/file"), "independent").unwrap();
        assert!(verify_clean(target, "two", &base).is_err());
        fs::write(target.join("sub/file"), "module").unwrap();
        fs::write(root.join("a"), "sent").unwrap();
        record(root);
        let head = transfer::revision(root).unwrap();
        let Reply::Chunk(pack) = host
            .worktree(
                &a.project.id,
                Request::Pack {
                    head: head.clone(),
                    base: base.clone(),
                },
            )
            .unwrap()
        else {
            panic!()
        };
        let delivery = || Request::Receive {
            primary: id.clone(),
            name: b.project.name.clone(),
            id: b.project.id.clone(),
            head: head.clone(),
            previous: base.clone(),
            pack: pack.clone(),
        };
        fs::write(target.join("a"), "independent").unwrap();
        assert!(host.worktree(&b.project.id, delivery()).is_err());
        assert_eq!(fs::read(target.join("a")).unwrap(), b"independent");
        fs::write(target.join("a"), "committed").unwrap();
        fs::write(target.join(".git/MERGE_HEAD"), &head).unwrap();
        assert!(verify_clean(target, "two", &base).is_err());
        assert!(host.worktree(&b.project.id, delivery()).is_err());
        fs::remove_file(target.join(".git/MERGE_HEAD")).unwrap();
        let mut wrong_project = delivery();
        if let Request::Receive { primary, .. } = &mut wrong_project {
            primary.clone_from(&a.project.id);
        }
        assert!(host.worktree(&b.project.id, wrong_project).is_err());
        assert_eq!(transfer::revision(target).unwrap(), base);
        host.worktree(&b.project.id, delivery()).unwrap();
        assert_eq!(fs::read(target.join("a")).unwrap(), b"sent");
        assert!(host.worktree(&b.project.id, delivery()).is_err());
        assert!(advance(&b, "two", &head, &head, &[]).is_err());

        // The sender rebases onto a newer main, which replaces the commit
        // that the other checkout has.
        let had = |commit: &str| host.worktree(&a.project.id, Request::Had(commit.into()));
        git(root, &["switch", "-q", "--detach", &base]).unwrap();
        fs::write(root.join("b"), "main").unwrap();
        record(root);
        git(root, &["checkout", "-q", "-B", "deck/one"]).unwrap();
        fs::write(root.join("a"), "rebased").unwrap();
        record(root);
        let rebased = transfer::revision(root).unwrap();
        assert!(git(root, &["merge-base", "--is-ancestor", &head, &rebased]).is_err());
        had(&head).unwrap();
        had(&base).unwrap();
        let Reply::Chunk(pack) = host
            .worktree(
                &a.project.id,
                Request::Pack {
                    head: rebased.clone(),
                    base: head.clone(),
                },
            )
            .unwrap()
        else {
            panic!()
        };
        // An ignored file in the way of a tracked one survives.
        fs::write(target.join(".git/info/exclude"), "b\n").unwrap();
        fs::write(target.join("b"), "private").unwrap();
        assert!(advance(&b, "two", &head, &rebased, &pack).is_err());
        assert_eq!(fs::read(target.join("b")).unwrap(), b"private");
        assert_eq!(transfer::revision(target).unwrap(), head);
        fs::remove_file(target.join("b")).unwrap();
        advance(&b, "two", &head, &rebased, &pack).unwrap();
        assert_eq!(fs::read(target.join("a")).unwrap(), b"rebased");
        assert_eq!(transfer::revision(target).unwrap(), rebased);

        // The sender knows of a commit made only there, but its branch never
        // had it.
        fs::write(target.join("a"), "made here").unwrap();
        record(target);
        let theirs = transfer::revision(target).unwrap();
        assert!(had(&theirs).is_err());
        let from = dunce::simplified(target).to_str().unwrap();
        let options = ["--no-recurse-submodules", "--quiet"];
        git(root, &["fetch", options[0], options[1], from, &theirs]).unwrap();
        assert!(had(&theirs).is_err());
        let results = target.join(".agent-data/task/results");
        fs::create_dir_all(&results).unwrap();
        assert!(host.worktree(&b.project.id, Request::Archive).is_err());
        let archive = || super::super::Command::Worktree {
            project: b.project.id.clone(),
            request: Request::ArchiveData {
                keep: Vec::new(),
                delete: vec!["results".into()],
            },
        };
        assert!(host.command(Some("peer"), archive()).is_err());
        assert_eq!(host.work.checkout(&b.project.id).unwrap(), b);
        assert!(results.exists());
        host.command(None, archive()).unwrap();
        assert!(!results.exists());
        assert!(host.work.checkout(&b.project.id).is_err());
        assert!(
            host.open(&deck_protocol::SurfaceKind::Files, b.path.clone())
                .is_err()
        );
        host.worktree(&b.project.id, Request::Restore).unwrap();
        assert_eq!(host.work.checkout(&b.project.id).unwrap(), b);
        assert_eq!(fs::read(primary.join("a")).unwrap(), b"dirty");
        assert_eq!(fs::read(module.join("file")).unwrap(), b"dirty");
    }
}

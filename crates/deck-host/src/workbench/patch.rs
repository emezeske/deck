//! Materialize a checked Git patch in a private index first. Git may only
//! check files out into the scratch directory. The ordinary transfer path
//! publishes validated regular files and checks each preimage again.
use super::{Host, git, jobs, projects, transfer};
use anyhow::{Context as _, ensure};
use cap_std::fs::Dir;
use deck_protocol::{
    control::{Change, Checkout, Reply, valid_name},
    patch::{Patch, Request},
    paths,
};
use serde::{Deserialize, Serialize};
#[cfg(test)]
mod tests;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Seek as _, Write as _},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

/// Bounds the diff and, separately, the resulting files. Several copies are
/// in memory at once.
const LIMIT: usize = 128 * 1024 * 1024;
const MAX_FILES: usize = 4096;
type Versions = BTreeMap<String, (String, bool)>;

struct Index<'a> {
    repo: &'a Path,
    scratch: tempfile::TempDir,
}

fn path_input<'a>(paths: impl IntoIterator<Item = &'a String>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for path in paths {
        bytes.extend_from_slice(path.as_bytes());
        bytes.push(0);
    }
    bytes
}

fn checked_names<'a>(
    names: impl IntoIterator<Item = &'a String>,
    scope: &[String],
) -> anyhow::Result<()> {
    transfer::validate_scope(scope)?;
    let mut seen = BTreeSet::new();
    for path in names {
        transfer::validate(path)?;
        ensure!(
            transfer::selected(scope, path),
            "outside patch scope: {path}"
        );
        ensure!(
            seen.insert(path.to_lowercase()),
            "duplicate or case-conflicting patch path {path}"
        );
        ensure!(seen.len() <= MAX_FILES, "too many patch paths");
    }
    Ok(())
}

impl<'a> Index<'a> {
    fn new(repo: &'a Path, head: &str) -> anyhow::Result<Self> {
        let scratch = tempfile::tempdir()?;
        // Keep uncommitted files out of the real object database too.
        // A mark stores its delta, so Git GC cannot invalidate it.
        let base = projects::text(
            repo,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ],
        )?;
        ensure!(!base.contains(['\n', '\r']), "invalid object directory");
        let info = scratch.path().join("objects/info");
        fs::create_dir_all(&info)?;
        fs::write(info.join("alternates"), format!("{base}\n"))?;
        let index = Self { repo, scratch };
        index.run(&["read-tree", head], &[], &[])?;
        Ok(index)
    }

    fn run(&self, args: &[&str], scope: &[String], input: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut command = projects::git_command(self.repo);
        command
            .env("GIT_INDEX_FILE", self.scratch.path().join("index"))
            .env("GIT_OBJECT_DIRECTORY", self.scratch.path().join("objects"))
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            // Scratch index writes must not trigger the checkout's
            // post-index-change hook, even during a dry run.
            .arg("-c")
            .arg(format!("core.hooksPath={}", self.scratch.path().display()))
            .args([
                "--literal-pathspecs",
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.fsmonitor=false",
            ])
            .args(args);
        if !scope.is_empty() {
            command.arg("--").args(scope);
        }
        let mut file = tempfile::tempfile()?;
        file.write_all(input)?;
        file.rewind()?;
        jobs::capture_up_to(
            &mut command,
            120,
            &AtomicBool::new(false),
            file.into(),
            LIMIT,
        )
    }

    fn tree(&self) -> anyhow::Result<String> {
        Ok(String::from_utf8(self.run(&["write-tree"], &[], &[])?)?
            .trim()
            .to_owned())
    }

    fn diff_paths(&self, against: &str, scope: &[String]) -> anyhow::Result<Vec<String>> {
        let bytes = self.run(
            &[
                "diff",
                "--cached",
                "--no-ext-diff",
                "--no-renames",
                "--name-only",
                "-z",
                against,
            ],
            scope,
            &[],
        )?;
        let paths = transfer::names(&bytes)?;
        checked_names(&paths, scope)?;
        Ok(paths.into_iter().collect())
    }

    fn add(&self, names: &[String]) -> anyhow::Result<()> {
        if !names.is_empty() {
            self.run(
                &["update-index", "--add", "--remove", "-z", "--stdin"],
                &[],
                &path_input(names),
            )?;
        }
        Ok(())
    }

    fn scripts(&self, head: &str, scripts: &BTreeSet<String>) -> anyhow::Result<()> {
        if scripts.is_empty() {
            return Ok(());
        }
        let additions = transfer::names(&self.run(
            &[
                "diff",
                "--cached",
                "--name-only",
                "--diff-filter=A",
                "--no-renames",
                "-z",
                head,
            ],
            &[],
            &[],
        )?)?;
        let names = path_input(additions.intersection(scripts));
        if !names.is_empty() {
            self.run(
                &["update-index", "--chmod=+x", "-z", "--stdin"],
                &[],
                &names,
            )?;
        }
        Ok(())
    }

    fn versions(&self, paths: &[String]) -> anyhow::Result<Versions> {
        let bytes = self.run(&["ls-files", "--stage", "-z"], &[], &[])?;
        let mut result = BTreeMap::new();
        for line in std::str::from_utf8(&bytes)?.split_terminator('\0') {
            let (meta, path) = line.split_once('\t').context("invalid index entry")?;
            if paths.binary_search_by(|p| p.as_str().cmp(path)).is_err() {
                continue;
            }
            let mut fields = meta.split_whitespace();
            let mode = fields.next().context("missing mode")?;
            ensure!(
                matches!(mode, "100644" | "100755"),
                "not a regular file: {path}"
            );
            let id = fields.next().context("missing blob")?;
            ensure!(fields.next() == Some("0"), "unresolved index entry: {path}");
            result.insert(path.to_owned(), (id.to_owned(), mode == "100755"));
        }
        Ok(result)
    }

    fn apply(&self, diff: &[u8], reverse: bool) -> anyhow::Result<()> {
        let mut args = vec![
            "apply",
            "--cached",
            "--whitespace=nowarn",
            "--no-ignore-whitespace",
            "--binary",
        ];
        if reverse {
            args.push("--reverse");
        }
        // Git only touches this disposable index. Read back its complete
        // change set before letting any resulting bytes near the checkout.
        self.run(&args, &[], diff)
            .context("patch conflicts with the current files")?;
        Ok(())
    }

    // A clean "git apply" can silently move a conflicting hunk to a
    // second copy of the same block. For independent edits, require
    // agreement with a three-way merge from the actual sender baseline.
    // merge-file uses Git's built-in merge, without custom drivers or
    // apply --3way's fallback to another context-only application.
    fn check_merge(
        &self,
        patch: &Patch,
        reverse: bool,
        current: &Versions,
        candidate: &Versions,
    ) -> anyhow::Result<()> {
        let prior = if reverse { candidate } else { current };
        self.run(&["read-tree", "--reset", &patch.head], &[], &[])?;
        let mut entries = Vec::new();
        for (path, required) in &patch.prerequisites {
            let file = prior.get(path);
            ensure!(
                file.map(|f| &f.0) == required.as_ref(),
                "missing prior round at {path}"
            );
            if let Some((id, executable)) = file {
                let mode = if *executable { "100755" } else { "100644" };
                write!(entries, "{mode} {id}\t{path}\0")?;
            } else {
                write!(entries, "0 {}\t{path}\0", "0".repeat(patch.head.len()))?;
            }
        }
        if !entries.is_empty() {
            self.run(&["update-index", "-z", "--index-info"], &[], &entries)?;
        }
        let base = self.versions(&patch.paths)?;
        // On reverse the proposed result can equal HEAD even when the
        // changed text has moved. Compare the real input to the postimage.
        if !reverse && &base == prior {
            return Ok(());
        }
        self.apply(&patch.diff, false)?;
        let updated = self.versions(&patch.paths)?;
        let (from, to) = if reverse {
            (&updated, &base)
        } else {
            (&base, &updated)
        };
        let start = std::time::Instant::now();
        for path in &patch.paths {
            if from.get(path) == current.get(path)
                || (cfg!(windows)
                    && from.get(path).map(|f| &f.0) == current.get(path).map(|f| &f.0))
            {
                continue;
            }
            let conflict = || format!("patch conflicts with independent changes at {path}");
            let (ours, _) = current.get(path).with_context(conflict)?;
            let (original, _) = from.get(path).with_context(conflict)?;
            let (theirs, _) = to.get(path).with_context(conflict)?;
            let (expected, _) = candidate.get(path).with_context(conflict)?;
            ensure!(start.elapsed().as_secs() < 60, "merge checks timed out");
            let merged = self
                .run(
                    &["merge-file", "--object-id", ours, original, theirs],
                    &[],
                    &[],
                )
                .with_context(conflict)?;
            ensure!(
                std::str::from_utf8(&merged)?.trim() == expected,
                "{}",
                conflict()
            );
        }
        Ok(())
    }

    fn materialize(&self, files: &Versions) -> anyhow::Result<BTreeMap<String, (Vec<u8>, bool)>> {
        let dest = self.scratch.path().join("out");
        fs::create_dir(&dest)?;
        let prefix = format!(
            "--prefix={}/",
            dunce::simplified(&dest)
                .to_str()
                .context("invalid temporary folder")?
                .replace('\\', "/")
        );
        self.run(
            &["checkout-index", &prefix, "-z", "--stdin"],
            &[],
            &path_input(files.keys()),
        )?;
        let directory = Dir::open_ambient_dir(dest, cap_std::ambient_authority())?;
        let mut result = BTreeMap::new();
        let mut remaining = LIMIT;
        for (path, (_, executable)) in files {
            let (bytes, _) = transfer::bounded_contents(&directory, path, remaining)?
                .context("missing patch result")?;
            remaining -= bytes.len();
            result.insert(path.clone(), (bytes, *executable));
        }
        Ok(result)
    }
}

fn validate_repo(repo: &Path, scope: &[String]) -> anyhow::Result<String> {
    let status = git::inspect(repo)?;
    let head = status.head.context("patches require a committed HEAD")?;
    // A staged gitlink can agree with the nested checkout while both
    // disagree with HEAD. Removing the gitlink also hides it from status.
    let tree = projects::git(repo, &["ls-tree", "-r", "-z", &head])?;
    let mut links = BTreeMap::new();
    for entry in std::str::from_utf8(&tree)?.split_terminator('\0') {
        if let Some(module) = entry.strip_prefix("160000 commit ") {
            let (id, path) = module.split_once('\t').context("invalid gitlink")?;
            links.insert(path, id);
        }
    }
    for module in status.modules {
        ensure!(
            module.checked_out.as_ref() == Some(&module.recorded)
                && links.remove(module.path.as_str()) == Some(module.recorded.as_str()),
            "submodule {} is out of step",
            module.path
        );
        ensure!(
            !module.dirty || !transfer::selected(scope, &module.path),
            "uncommitted submodule changes at {}",
            module.path
        );
    }
    ensure!(links.is_empty(), "submodule missing from the index");
    ensure!(
        !status.files.iter().any(|f| f.conflict),
        "resolve merge conflicts first"
    );
    Ok(head)
}

fn prepare(
    item: &Checkout,
    scope: Vec<String>,
    since: Option<(String, Patch)>,
    mark: bool,
) -> anyhow::Result<Patch> {
    let repo = Path::new(&item.path);
    let root = transfer::root(item)?;
    transfer::validate_scope(&scope)?;
    let head = validate_repo(repo, &scope)?;
    let paths: Vec<_> = transfer::changed_paths(repo, &scope)?.into_iter().collect();
    checked_names(&paths, &scope)?;
    let mut scripts = BTreeSet::new();
    for path in &paths {
        if let Some((bytes, _)) = transfer::contents(&root, path)?
            && bytes.starts_with(b"#!")
        {
            scripts.insert(path.clone());
        }
    }
    let index = Index::new(repo, &head)?;
    let mut against = head.clone();
    let mut required = BTreeMap::new();
    let mut label = None;
    if let Some((name, baseline)) = since {
        ensure!(baseline.head == head, "HEAD changed after the mark");
        if !baseline.diff.is_empty() {
            index.apply(&baseline.diff, false)?;
            against = index.tree()?;
            let files = index.versions(&baseline.paths)?;
            for path in baseline.paths {
                let version = files.get(&path).map(|v| v.0.clone());
                required.insert(path, version);
            }
            index.run(&["read-tree", "--reset", &head], &[], &[])?;
        }
        label = Some(name);
    }
    index.add(&paths)?;
    index.scripts(&head, &scripts)?;
    let paths = index.diff_paths(&against, &scope)?;
    ensure!(mark || !paths.is_empty(), "no changes to send");
    let prerequisites = paths
        .iter()
        .filter_map(|p| Some((p.clone(), required.get(p)?.clone())))
        .collect();
    let diff = index.run(
        &[
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--binary",
            "--unified=3",
            "--full-index",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &against,
        ],
        &scope,
        &[],
    )?;
    ensure!(transfer::revision(repo)? == head, "source HEAD changed");
    Ok(Patch {
        project: item.project.id.clone(),
        worktree: item.project.worktree.clone(),
        head,
        since: label,
        scope,
        paths,
        prerequisites,
        diff,
    })
}

// Only an interrupted publication retains the checked result bytes. Finished
// receipts keep fingerprints, so a retry cannot double-apply an insertion.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Fingerprint {
    digest: String,
    executable: bool,
}

impl Fingerprint {
    fn of(bytes: &[u8], executable: bool) -> Self {
        Self {
            digest: transfer::digest(bytes),
            executable: cfg!(unix) && executable,
        }
    }
}

fn current(dir: &Dir, path: &str) -> anyhow::Result<Option<Fingerprint>> {
    Ok(transfer::contents(dir, path)?.map(|(bytes, mode)| Fingerprint::of(&bytes, mode)))
}

#[derive(Serialize, Deserialize)]
struct Edit {
    path: String,
    before: Option<Fingerprint>,
    after: Option<Fingerprint>,
    bytes: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    reverse: bool,
    pending: bool,
    edits: Vec<Edit>,
}

fn plan(item: &Checkout, patch: &Patch, head: &str, reverse: bool) -> anyhow::Result<Receipt> {
    let repo = Path::new(&item.path);
    let dir = transfer::root(item)?;
    let index = Index::new(repo, head)?;
    let before = patch
        .paths
        .iter()
        .map(|path| current(&dir, path))
        .collect::<anyhow::Result<Vec<_>>>()?;
    index.add(&patch.paths)?;
    let tree = index.tree()?;
    let files = index.versions(&patch.paths)?;
    index.apply(&patch.diff, reverse)?;
    ensure!(
        index.diff_paths(&tree, &[])? == patch.paths,
        "unexpected paths or no change after patch"
    );
    let candidate = index.versions(&patch.paths)?;
    let mut results = index.materialize(&candidate)?;
    index.check_merge(patch, reverse, &files, &candidate)?;
    let mut edits = Vec::new();
    for (path, before) in patch.paths.iter().zip(before) {
        let (after, bytes) = if let Some((bytes, executable)) = results.remove(path) {
            (Some(Fingerprint::of(&bytes, executable)), bytes)
        } else {
            (None, vec![])
        };
        ensure!(after != before, "patch has no effect at {path}");
        edits.push(Edit {
            path: path.clone(),
            before,
            after,
            bytes,
        });
    }
    Ok(Receipt {
        reverse,
        pending: true,
        edits,
    })
}

fn store(path: &Path, value: &impl Serialize) -> anyhow::Result<()> {
    paths::write_atomically(path, &postcard::to_allocvec(value)?)
}

fn load<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    ensure!(
        file.metadata()?.len() <= u64::from(deck_protocol::MAX_FRAME_BYTES),
        "oversized patch record"
    );
    use std::io::Read as _;
    let mut bytes = vec![];
    file.take(u64::from(deck_protocol::MAX_FRAME_BYTES))
        .read_to_end(&mut bytes)?;
    Ok(postcard::from_bytes(&bytes)?)
}

fn id_of(patch: &Patch) -> anyhow::Result<String> {
    let bytes = postcard::to_allocvec(patch)?;
    ensure!(
        bytes.len() <= LIMIT + 12 * 1024 * 1024,
        "patch record too large"
    );
    Ok(transfer::digest(&bytes))
}

fn validate_patch(item: &Checkout, id: &str, patch: &Patch) -> anyhow::Result<()> {
    ensure!(
        patch.project == item.project.id && patch.worktree == item.project.worktree,
        "different project or worktree"
    );
    ensure!(
        matches!(patch.head.len(), 40 | 64) && patch.head.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid base revision"
    );
    checked_names(&patch.paths, &patch.scope)?;
    ensure!(
        !patch.paths.is_empty() && patch.paths.windows(2).all(|p| p[0] < p[1]),
        "invalid patch file list"
    );
    ensure!(
        patch.prerequisites.windows(2).all(|p| p[0].0 < p[1].0)
            && patch
                .prerequisites
                .iter()
                .all(|(path, _)| patch.paths.binary_search(path).is_ok()),
        "invalid patch prerequisites"
    );
    ensure!(
        !patch.diff.is_empty() && patch.diff.len() <= LIMIT && id_of(patch)? == id,
        "patch ID or size mismatch"
    );
    Ok(())
}

fn publish(dir: &Dir, receipt: &mut Receipt, journal: &Path) -> anyhow::Result<()> {
    store(journal, receipt)?;
    for edit in &receipt.edits {
        let existing = current(dir, &edit.path)?;
        if existing == edit.after {
            continue;
        }
        ensure!(
            existing == edit.before,
            "destination changed at {}",
            edit.path
        );
        let change = Change {
            path: edit.path.clone(),
            digest: edit.after.as_ref().map(|f| f.digest.clone()),
            executable: edit.after.as_ref().is_some_and(|f| f.executable),
            restore: false,
        };
        transfer::write_file(
            dir,
            &change,
            &edit.bytes,
            existing.as_ref().map(|f| &f.digest),
            true,
        )?;
    }
    for edit in &mut receipt.edits {
        edit.bytes.clear();
    }
    receipt.pending = false;
    store(journal, receipt)
}

fn deliver(
    item: &Checkout,
    folder: &Path,
    id: &str,
    patch: &Patch,
    reverse: bool,
    dry_run: bool,
    local: bool,
) -> anyhow::Result<&'static str> {
    validate_patch(item, id, patch)?;
    let repo = Path::new(&item.path);
    let dir = transfer::root(item)?;
    let head = validate_repo(repo, &patch.scope)?;
    projects::git(repo, &["merge-base", "--is-ancestor", &patch.head, &head])
        .with_context(|| format!("destination does not contain {}", patch.head))?;
    let journal = folder.join(format!("{id}.receipt"));
    let mut resume = None;
    if journal.try_exists()? {
        let previous: Receipt = load(&journal)?;
        ensure!(
            previous.edits.iter().map(|e| &e.path).eq(&patch.paths),
            "invalid delivery receipt"
        );
        ensure!(
            !previous.pending || previous.reverse == reverse,
            "finish the interrupted delivery first"
        );
        if previous.reverse == reverse {
            for edit in &previous.edits {
                let existing = current(&dir, &edit.path)?;
                ensure!(
                    existing == edit.after || (previous.pending && existing == edit.before),
                    "changed since delivery: {}",
                    edit.path
                );
                if previous.pending {
                    ensure!(
                        edit.after.as_ref().map_or_else(
                            || edit.bytes.is_empty(),
                            |f| f.digest == transfer::digest(&edit.bytes)
                        ),
                        "invalid pending contents"
                    );
                }
            }
            if !previous.pending {
                return Ok(if reverse {
                    "Already reversed"
                } else {
                    "Already applied"
                });
            }
            resume = Some(previous);
        }
    } else {
        ensure!(!reverse || local, "no matching delivery to reverse");
    }
    let mut receipt = match resume {
        Some(previous) => previous,
        None => plan(item, patch, &head, reverse)?,
    };
    ensure!(
        transfer::revision(repo)? == head,
        "destination HEAD changed"
    );
    if dry_run {
        return Ok(if reverse {
            "Would reverse"
        } else {
            "Would apply"
        });
    }
    store(&folder.join(id), patch)?;
    publish(&dir, &mut receipt, &journal).with_context(|| {
        format!("publishing patch {id}, retry the same ID after checking the destination")
    })?;
    Ok(if reverse { "Reversed" } else { "Applied" })
}

fn mark_path(folder: &Path, name: &str) -> anyhow::Result<PathBuf> {
    ensure!(valid_name(name), "invalid mark name");
    Ok(folder.join(format!("mark-{name}")))
}

impl Host {
    pub(super) fn patch(
        &self,
        project: &str,
        request: Request,
        local: bool,
    ) -> anyhow::Result<Reply> {
        let _guard = self
            .work
            .transfers
            .try_write()
            .map_err(|_| anyhow::anyhow!("transfer or registration in progress"))?;
        let item = self.work.checkout(project)?;
        let folder = self
            .folder
            .join("patches-v1")
            .join(transfer::digest(&serde_json::to_vec(&(
                &item.path,
                project,
                &item.project.worktree,
            ))?));
        match request {
            Request::Mark { name } => {
                let path = mark_path(&folder, &name)?;
                let patch = prepare(&item, vec![], None, true)?;
                store(&path, &patch)?;
                Ok(Reply::Text(patch.head))
            }
            Request::Create { since, scope } => {
                let mark = if let Some(name) = since {
                    let baseline = load(&mark_path(&folder, &name)?)
                        .with_context(|| format!("reading mark {name}"))?;
                    Some((name, baseline))
                } else {
                    None
                };
                let patch = prepare(&item, scope, mark, false)?;
                let id = id_of(&patch)?;
                validate_patch(&item, &id, &patch)?;
                store(&folder.join(&id), &patch)?;
                Ok(Reply::Patch { id, patch })
            }
            Request::Load { id } => {
                ensure!(
                    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid patch ID"
                );
                let patch = load(&folder.join(&id))?;
                validate_patch(&item, &id, &patch)?;
                Ok(Reply::Patch { id, patch })
            }
            Request::Deliver {
                id,
                patch,
                reverse,
                dry_run,
            } => {
                let state = deliver(&item, &folder, &id, &patch, reverse, dry_run, local)?;
                Ok(Reply::Text(state.into()))
            }
        }
    }
}

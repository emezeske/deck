//! All repository paths are resolved on the host. Revision arguments are
//! full object names. Path arguments are literal, even for glob characters.
mod editor;

use super::{
    Host, jobs, lock,
    projects::{git, git_command, text},
};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    SurfaceId, SurfaceKind,
    git::{Change, Commit, File, Module, Range, Request, Status, View},
};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(super) fn object(name: &str) -> anyhow::Result<&str> {
    ensure!(
        matches!(name.len(), 40 | 64) && name.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected a full commit id"
    );
    Ok(name)
}

fn git_path(root: &Path, path: &str) -> anyhow::Result<PathBuf> {
    ensure!(
        path.len() <= 4096
            && !path.contains(['\\', ':', '\0'])
            && path.split('/').all(|name| !matches!(name, "" | "." | "..")
                && !name
                    .trim_end_matches(['.', ' '])
                    .eq_ignore_ascii_case(".git")),
        "invalid repository path"
    );
    let path = root.join(path);
    let parent = path.parent().context("missing parent")?;
    if parent.exists() {
        ensure!(parent.canonicalize()?.starts_with(root), "outside checkout");
    }
    Ok(path)
}

fn status(root: &Path) -> anyhow::Result<Status> {
    read_status(root, false)
}

fn git_directory(root: &Path) -> anyhow::Result<PathBuf> {
    let directory = root.join(".git");
    if directory.is_dir() {
        return Ok(directory.canonicalize()?);
    }
    Ok(PathBuf::from(text(root, &["rev-parse", "--absolute-git-dir"])?).canonicalize()?)
}

// Reserve the submodule rows from the index on first paint. Resolve their
// checked-out revisions and branches only during full verification.
fn read_modules(
    root: &Path,
    result: &mut Status,
    mut hash: Option<&mut blake3::Hasher>,
    inventory: bool,
) -> anyhow::Result<()> {
    // The manifest may itself be missing from a damaged checkout.
    if inventory || root.join(".gitmodules").is_file() {
        let files = git(root, &["ls-files", "--stage", "-z"])?;
        for line in std::str::from_utf8(&files)?
            .split_terminator('\0')
            .filter(|l| l.starts_with("160000 "))
        {
            let (meta, path) = line.split_once('\t').context("bad gitlink")?;
            let recorded = meta
                .split_whitespace()
                .nth(1)
                .context("missing gitlink id")?
                .to_owned();
            let nested = git_path(root, path)?;
            let (checked_out, branch) = if let Some(hash) = hash.as_deref_mut()
                && nested.join(".git").exists()
            {
                ensure!(
                    nested.canonicalize()?.starts_with(root),
                    "submodule escaped the checkout"
                );
                let info = text(&nested, &["rev-parse", "HEAD", "--abbrev-ref", "HEAD"])?;
                let (head, branch) = info.split_once('\n').context("missing submodule HEAD")?;
                hash.update(info.as_bytes());
                (
                    Some(head.to_owned()),
                    (branch != "HEAD").then(|| branch.to_owned()),
                )
            } else {
                (None, None)
            };
            let dirty = result.files.iter().any(|f| f.path == path && f.work != '.');
            result.modules.push(Module {
                path: path.into(),
                recorded,
                checked_out,
                branch,
                dirty,
            });
        }
    }
    Ok(())
}

fn read_status(root: &Path, overview: bool) -> anyhow::Result<Status> {
    read_tree(
        root,
        if overview {
            Detail::Overview
        } else {
            Detail::Full
        },
    )
}

#[derive(Clone, Copy)]
enum Detail {
    Overview,
    Full,
    Inventory,
}

pub(super) fn inspect(root: &Path) -> anyhow::Result<Status> {
    ensure!(
        Path::new(&text(root, &["rev-parse", "--show-toplevel"])?).canonicalize()? == root,
        "expected a Git checkout root"
    );
    read_tree(root, Detail::Inventory)
}

fn read_tree(root: &Path, detail: Detail) -> anyhow::Result<Status> {
    let overview = matches!(detail, Detail::Overview);
    let defer_modules = overview && root.join(".gitmodules").is_file();
    let bytes = git(
        root,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--untracked-files=all",
            if defer_modules {
                "--ignore-submodules=dirty"
            } else {
                "--ignore-submodules=none"
            },
        ],
    )?;
    let mut hash = blake3::Hasher::new();
    hash.update(blake3::hash(root.as_os_str().as_encoded_bytes()).as_bytes());
    hash.update(&bytes);
    let mut result = Status {
        root: dunce::simplified(root).display().to_string(),
        ..Status::default()
    };
    // Return large lists before opening thousands of files. An empty revision
    // cannot authorize a mutation. Status and Apply always compute the full hash.
    let preview = defer_modules || (overview && bytes.split(|b| *b == 0).nth(100).is_some());
    let mut budget = 256_u64 << 20;
    let mut entries = std::str::from_utf8(&bytes)?.split_terminator('\0');
    while let Some(entry) = entries.next() {
        if let Some(header) = entry.strip_prefix("# ") {
            let (name, value) = header.split_once(' ').context("bad Git header")?;
            match name {
                "branch.head" => value.clone_into(&mut result.branch),
                "branch.oid" if value != "(initial)" => {
                    result.head = Some(object(value)?.to_owned());
                }
                "branch.upstream" => result.upstream = Some(value.to_owned()),
                "branch.ab" => {
                    let (a, b) = value.split_once(' ').context("bad tracking counts")?;
                    result.ahead = a.trim_start_matches('+').parse()?;
                    result.behind = b.trim_start_matches('-').parse()?;
                }
                _ => {}
            }
            continue;
        }
        let kind = entry.as_bytes().first().context("missing change kind")?;
        let fields = match kind {
            b'1' => 9,
            b'2' => 10,
            b'u' => 11,
            b'?' => 2,
            _ => bail!("unknown status record"),
        };
        let parts: Vec<_> = entry.splitn(fields, ' ').collect();
        ensure!(parts.len() == fields, "truncated status");
        let path = parts[fields - 1];
        if *kind == b'?' && crate::files::staging(Path::new(path)) {
            continue;
        }
        let (index, work) = if *kind == b'?' {
            ('.', '?')
        } else {
            let mut codes = parts[1].chars();
            (
                codes.next().context("missing index state")?,
                codes.next().context("missing file state")?,
            )
        };
        let original = if *kind == b'2' {
            Some(entries.next().context("missing rename source")?.to_owned())
        } else {
            None
        };
        if !preview && !matches!(detail, Detail::Inventory) && work != '.' && work != 'D' {
            let file = git_path(root, path)?;
            if let Ok(meta) = file.symlink_metadata() {
                if meta.is_file() {
                    use std::io::Read as _;
                    budget = budget
                        .checked_sub(meta.len())
                        .context("changes exceed the 256 MiB Git review limit")?;
                    hash.update(&meta.len().to_le_bytes());
                    let mut reader = fs::File::open(file)?.take(meta.len() + 1);
                    ensure!(
                        std::io::copy(&mut reader, &mut hash)? == meta.len(),
                        "file changed while reviewing {path}"
                    );
                } else if meta.is_symlink() {
                    hash.update(fs::read_link(file)?.as_os_str().as_encoded_bytes());
                }
            }
        }
        result.files.push(File {
            path: path.to_owned(),
            original,
            index,
            work,
            conflict: *kind == b'u',
        });
    }
    let dir = git_directory(root)?;
    result.operation = [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
    ]
    .into_iter()
    .find(|name| dir.join(name).exists())
    .map(String::from);
    // Inventory needs actual submodule heads but no mutation fingerprint,
    // refs or file bodies, even for a multi-gigabyte dirty checkout.
    if matches!(detail, Detail::Inventory) {
        read_modules(root, &mut result, Some(&mut hash), true)?;
        return Ok(result);
    }
    if preview {
        read_modules(root, &mut result, None, false)?;
        return Ok(result);
    }
    let refs = text(
        root,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)%(if:equals=*)%(HEAD)%(then) %(upstream) %(upstream:remotename) %(upstream:remoteref)%(end)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    hash.update(refs.as_bytes());
    for line in refs.lines() {
        let (reference, info) = line.split_once(' ').context("invalid ref")?;
        if let Some(name) = reference.strip_prefix("refs/heads/") {
            result.branches.push(name.to_owned());
            // A local branch named origin/main can itself be an upstream.
            // Never derive a push destination from the shortened display name.
            let fields: Vec<_> = info.split(' ').collect();
            if let [_, tracking, remote, destination] = fields.as_slice()
                && valid_remote(remote)
                && *remote != "."
                && tracking.starts_with("refs/remotes/")
                && destination.starts_with("refs/heads/")
            {
                result.tracking = Some(((*remote).to_owned(), (*destination).to_owned()));
                result.upstream = tracking.strip_prefix("refs/remotes/").map(str::to_owned);
            }
        }
        if let Some(name) = reference.strip_prefix("refs/remotes/")
            && !name.ends_with("/HEAD")
        {
            result.remotes.push(name.to_owned());
            if result.tracking.is_some() && result.upstream.as_deref() == Some(name) {
                result.upstream_id = Some(object(info)?.to_owned());
            }
        }
    }
    read_modules(root, &mut result, Some(&mut hash), false)?;
    if let Some(operation) = &result.operation {
        hash.update(operation.as_bytes());
    }
    result.revision = hash.finalize().to_string();
    Ok(result)
}

fn commits(root: &Path, offset: u32, id: Option<&str>) -> anyhow::Result<Vec<Commit>> {
    let skip = format!("--skip={offset}");
    let mut args = vec![
        "log",
        "--no-color",
        "--no-show-signature",
        "--decorate=short",
    ];
    if let Some(id) = id {
        args.extend([
            "-1",
            "--format=|%H%x00%P%x00%an%x00%at%x00%D%x00%B%x00",
            object(id)?,
        ]);
    } else {
        args.extend([
            "--graph",
            "--all",
            "--max-count=60",
            &skip,
            "--format=|%H%x00%P%x00%an%x00%at%x00%D%x00%s%x00",
        ]);
    }
    let data = git(root, &args)?;
    let mut fields = std::str::from_utf8(&data)?.split('\0').peekable();
    let mut result = Vec::new();
    while let Some(prefix) = fields.next() {
        // Every field of a commit ends in a NUL. What follows the last one is
        // a newline or, where a branch leaves, lanes such as "|/", whose bar
        // must not pass for the one before a commit id.
        if fields.peek().is_none() {
            break;
        }
        let (graph, hash) = prefix.rsplit_once('|').context("invalid Git log")?;
        let mut take = || fields.next().context("truncated Git log");
        result.push(Commit {
            id: object(hash)?.to_owned(),
            graph: graph.trim_start_matches('\n').to_owned(),
            parents: take()?.split_whitespace().map(String::from).collect(),
            author: take()?.into(),
            time: take()?.parse()?,
            refs: take()?.into(),
            message: take()?.trim_end().to_owned(),
        });
    }
    Ok(result)
}

fn trees<'a>(base: Option<&'a str>, head: &'a str) -> anyhow::Result<Vec<&'a str>> {
    let head = object(head)?;
    if let Some(base) = base {
        Ok(vec!["diff", object(base)?, head])
    } else {
        Ok(vec!["diff-tree", "--root", "--no-commit-id", "-r", head])
    }
}

fn compare(root: &Path, base: Option<&str>, head: &str) -> anyhow::Result<Vec<File>> {
    changed_files(root, trees(base, head)?)
}

fn changed_files(root: &Path, mut args: Vec<&str>) -> anyhow::Result<Vec<File>> {
    args.extend(["-M", "--name-status", "-z", "--"]);
    let output = git(root, &args)?;
    let mut records = std::str::from_utf8(&output)?.split_terminator('\0');
    let mut files = Vec::new();
    while let Some(code) = records.next() {
        let index = code.chars().next().context("invalid change")?;
        let mut path = records.next().context("missing change path")?;
        let original = if matches!(index, 'R' | 'C') {
            let previous = path;
            path = records.next().context("missing rename destination")?;
            Some(previous.to_owned())
        } else {
            None
        };
        files.push(File {
            path: path.into(),
            original,
            index,
            work: '.',
            conflict: false,
        });
    }
    Ok(files)
}

fn cumulative(root: &Path, primary: &Path) -> anyhow::Result<View> {
    let main = super::transfer::revision(primary)?;
    // The primary can have advanced since cloning. Consult its objects
    // only for this merge-base calculation. Neither repo acquires a
    // persistent dependency on the other's object store.
    let objects = text(
        primary,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )?;
    let bytes = jobs::capture(
        git_command(root)
            .env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                std::env::join_paths([objects])?,
            )
            .args(["merge-base", "HEAD", &main]),
        20,
    )?;
    let base = object(std::str::from_utf8(&bytes)?.trim())?.to_owned();
    let mut files = changed_files(root, vec!["diff", &base])?;
    let untracked = git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    for path in std::str::from_utf8(&untracked)?.split_terminator('\0') {
        files.push(File {
            path: path.into(),
            original: None,
            index: '?',
            work: '?',
            conflict: false,
        });
    }
    Ok(View::Worktree { base, files })
}

fn diff(
    root: &Path,
    range: &Range,
    path: &str,
    original: Option<&str>,
    context: u16,
) -> anyhow::Result<String> {
    let file = git_path(root, path)?;
    if *range == Range::Untracked
        || (matches!(range, Range::Since(_))
            && !git(
                root,
                &[
                    "--literal-pathspecs",
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                    "-z",
                    "--",
                    path,
                ],
            )?
            .is_empty())
    {
        ensure!(
            git(
                root,
                &[
                    "--literal-pathspecs",
                    "ls-files",
                    "-z",
                    "--others",
                    "--exclude-standard",
                    "--",
                    path
                ]
            )? == format!("{path}\0").as_bytes(),
            "not an untracked file"
        );
        ensure!(file.symlink_metadata()?.is_file(), "not a regular file");
        ensure!(file.metadata()?.len() <= 2_000_000, "file exceeds 2 MB");
        let bytes = fs::read(file)?;
        if bytes.contains(&0) {
            return Ok("Binary file".into());
        }
        let text = std::str::from_utf8(&bytes)?;
        let mut patch = format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
            text.lines().count()
        );
        for line in text.lines() {
            patch.push('+');
            patch.push_str(line);
            patch.push('\n');
        }
        return Ok(patch);
    }
    let mut args = match range {
        Range::Since(base) => vec!["diff", object(base)?],
        Range::Work => vec!["diff"],
        Range::Index => vec!["diff", "--cached"],
        Range::Trees { base, head } => trees(base.as_deref(), head)?,
        Range::Untracked => bail!("unexpected untracked file"),
    };
    let context = format!("--unified={context}");
    args.extend([
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "-M",
        "-p",
        &context,
        "--",
        path,
    ]);
    if let Some(old) = original {
        git_path(root, old)?;
        args.push(old);
    }
    let output = jobs::capture(git_command(root).arg("--literal-pathspecs").args(args), 15)?;
    ensure!(output.len() <= 2_000_000, "diff exceeds 2 MB");
    Ok(String::from_utf8_lossy(&output).into_owned())
}

// One Git invocation for common small worktree edits. Only exact, unquoted
// headers can be mapped unambiguously. Other files keep the single-file path.
fn small_patches(root: &Path, state: &mut Status) -> anyhow::Result<()> {
    let mut names = std::collections::BTreeMap::new();
    let mut budget = 2_u64 << 20;
    for file in &state.files {
        if file.work != 'M' || file.original.is_some() || file.conflict || file.path.len() > 256 {
            continue;
        }
        let Ok(meta) = git_path(root, &file.path)?.symlink_metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > budget {
            continue;
        }
        budget -= meta.len();
        let path = &file.path;
        names.insert(format!("diff --git a/{path} b/{path}"), path.as_str());
        if names.len() == 32 {
            break;
        }
    }
    if names.is_empty() {
        return Ok(());
    }
    let output = jobs::capture(
        git_command(root)
            .args([
                "--literal-pathspecs",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--unified=3",
                "--no-renames",
                "--",
            ])
            .args(names.values()),
        2,
    )?;
    if output.len() > 512 * 1024 {
        return Ok(());
    }
    let mut current = None;
    for line in std::str::from_utf8(&output)?.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            current = names.get(line.trim_end_matches('\n'));
        }
        if let Some(path) = current {
            state
                .patches
                .entry((*path).to_owned())
                .or_default()
                .push_str(line);
        }
    }
    Ok(())
}

fn qualify_modules(state: &mut Status, parent: Option<&str>) {
    // Git reports paths relative to this repository. Sessions are always
    // opened relative to the registered project, even several levels down.
    if let Some(parent) = parent {
        for module in &mut state.modules {
            module.path = format!("{parent}/{}", module.path);
        }
    }
}

impl Host {
    pub(super) fn repository(
        &self,
        id: SurfaceId,
        request: Request,
        local: bool,
    ) -> anyhow::Result<View> {
        let _guard = if matches!(request, Request::Apply { .. } | Request::OpenDiff { .. }) {
            Some(
                self.work
                    .transfers
                    .try_read()
                    .map_err(|_| anyhow::anyhow!("sync or registration active"))?,
            )
        } else {
            None
        };
        let info = self.surface(id)?.program.info();
        let SurfaceKind::Git { module } = info.kind else {
            bail!("not a Git session")
        };
        let item = self.work.checkout(
            info.project
                .as_deref()
                .context("Git needs a registered checkout")?,
        )?;
        ensure!(
            dunce::simplified(Path::new(&item.path))
                == dunce::simplified(Path::new(&info.directory)),
            "Git checkout changed, reopen the Git tab"
        );
        // checkout already checked the working tree root for a registered origin.
        let verified_root = item.project.remote.is_some() && module.is_none();
        let mut root = PathBuf::from(item.path);
        if let Some(module) = &module {
            let nested = git_path(&root, module)?.canonicalize()?;
            ensure!(
                nested.starts_with(&root) && nested != root,
                "invalid submodule"
            );
            root = nested;
        }
        ensure!(
            root.join(".git").exists()
                && (verified_root
                    || Path::new(&text(&root, &["rev-parse", "--show-toplevel"])?)
                        .canonicalize()?
                        == root),
            "not an initialized Git checkout"
        );
        let read = |overview| -> anyhow::Result<View> {
            let directory = git_directory(&root)?;
            let watch = self
                .surface(id)?
                .program
                .watch_document(&root, Some(&directory));
            let mut state = read_status(&root, overview)?;
            state.secondary = module.is_none() && item.project.task().is_some();
            if let Err(error) = watch {
                state.watch_error = Some(format!("Automatic refresh unavailable: {error:#}"));
            } else if local
                && !state.revision.is_empty()
                && let Err(error) = small_patches(&root, &mut state)
            {
                tracing::debug!(%error,"skipping batch diff");
            }
            qualify_modules(&mut state, module.as_deref());
            for surface in self.lock_surfaces().values() {
                for buffer in surface.program.buffers() {
                    if buffer.lines.is_some()
                        && let Ok(path) =
                            Path::new(&buffer.path).strip_prefix(dunce::simplified(&root))
                    {
                        state.unsaved.push(path.display().to_string());
                    }
                }
            }
            Ok(View::Status(Box::new(state)))
        };
        Ok(match request {
            Request::Overview | Request::Status => read(matches!(request, Request::Overview))?,
            Request::OpenDiff {
                range,
                path,
                original,
            } => View::Editor(editor::open(
                self,
                &root,
                &range,
                &path,
                original.as_deref(),
            )?),
            Request::Worktree => {
                let (parent, _) = item
                    .project
                    .task()
                    .filter(|_| module.is_none())
                    .context("select a secondary worktree")?;
                let id = lock(&self.work.registry)
                    .projects
                    .iter()
                    .find(|c| c.project.name == parent)
                    .context("missing primary checkout")?
                    .project
                    .id
                    .clone();
                let primary = self.work.checkout(&id)?;
                cumulative(&root, Path::new(&primary.path))?
            }
            Request::History(offset) => View::History(commits(&root, offset, None)?),
            Request::Commit(id) => View::Commit(
                commits(&root, 0, Some(&id))?
                    .pop()
                    .context("no such commit")?,
            ),
            Request::Compare { base, head } => {
                View::Comparison(compare(&root, base.as_deref(), &head)?)
            }
            Request::Diff {
                range,
                path,
                original,
                context,
            } => View::Diff(diff(&root, &range, &path, original.as_deref(), context)?),
            Request::Apply { revision, change } => {
                ensure!(
                    lock(&self.work.repositories).insert(root.clone()),
                    "another operation is running"
                );
                let result = apply_checked(&root, &revision, &change, |path| {
                    self.lock_surfaces().values().any(|surface| {
                        surface.program.buffers().iter().any(|buffer| {
                            buffer.lines.is_some()
                                && Path::new(&buffer.path) == dunce::simplified(path)
                        })
                    })
                });
                lock(&self.work.repositories).remove(&root);
                let update = result?;
                if matches!(
                    change,
                    Change::Stage(_) | Change::Unstage(_) | Change::StageAll | Change::Discard(_)
                ) {
                    // Reuse the verified checkout and control connection.
                    read(false).context("change applied, refreshing Git status")?
                } else {
                    update
                }
            }
        })
    }
}

// Even literal pathspecs recurse into a directory replacing a deleted file.
// update-index takes exact names, so late arrivals and partial uploads stay out.
fn stage_reviewed(root: &Path, files: &[File]) -> anyhow::Result<()> {
    exact_paths(
        root,
        &["update-index", "--add", "--remove", "-z", "--stdin"],
        files.iter().filter(|file| file.work != '.'),
    )
}

fn exact_paths<'a>(
    root: &Path,
    args: &[&str],
    files: impl Iterator<Item = &'a File>,
) -> anyhow::Result<()> {
    use std::io::{Seek as _, Write as _};
    let mut paths = tempfile::tempfile()?;
    for file in files {
        paths.write_all(file.path.as_bytes())?;
        paths.write_all(&[0])?;
    }
    ensure!(paths.stream_position()? > 0, "no matching changes");
    paths.rewind()?;
    jobs::capture_with_input(
        git_command(root).args(args),
        30,
        &std::sync::atomic::AtomicBool::new(false),
        paths.into(),
    )?;
    Ok(())
}

fn discard(
    root: &Path,
    state: &Status,
    path: Option<&str>,
    unsaved: impl Fn(&Path) -> bool,
) -> anyhow::Result<()> {
    let targets = state
        .files
        .iter()
        .filter(|file| match path {
            Some(name) => file.path == name && file.work != '.',
            None => !matches!(file.work, '.' | '?'),
        })
        .collect::<Vec<_>>();
    ensure!(!targets.is_empty(), "no matching changes");
    for file in &targets {
        let name = &file.path;
        let absolute = git_path(root, name)?;
        ensure!(
            !unsaved(&absolute),
            "save or close unsaved edits to {name} first"
        );
        ensure!(
            !file.conflict && !state.modules.iter().any(|m| m.path == *name),
            "resolve conflicts or submodule changes separately: {name}"
        );
        // Intent-to-add entries have a placeholder empty blob. Checking
        // that out would silently truncate the only copy of a new file.
        ensure!(
            matches!(file.work, 'M' | 'D' | 'T' | '?'),
            "no staged version to restore: {name}"
        );
        // Never recurse into a directory that replaced a tracked file.
        if file.work == 'D' {
            // A missing child may have an untracked file or symlink where
            // its parent used to be. Validate the whole batch before writing.
            for parent in absolute.ancestors().skip(1).take_while(|p| *p != root) {
                match parent.symlink_metadata() {
                    Ok(meta) => {
                        ensure!(meta.is_dir(), "cannot restore through {}", parent.display());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("checking {}", parent.display()));
                    }
                }
            }
            ensure!(
                matches!(absolute.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
                "path no longer missing: {name}"
            );
        } else {
            ensure!(
                absolute.symlink_metadata()?.is_file(),
                "not a regular file: {name}"
            );
        }
    }
    if let [file] = targets.as_slice()
        && file.work == '?'
        && path.is_some()
    {
        return fs::remove_file(git_path(root, &file.path)?).context("deleting untracked file");
    }
    // checkout-index takes exact names and restores the staged version,
    // including when the same file has both staged and working edits.
    // Never force a missing path. Even a new arrival blocking a parent
    // directory would otherwise be unlinked by Git.
    let (missing, changed): (Vec<_>, Vec<_>) =
        targets.into_iter().partition(|file| file.work == 'D');
    if !missing.is_empty() {
        exact_paths(
            root,
            &["checkout-index", "-z", "--stdin"],
            missing.into_iter(),
        )?;
    }
    if !changed.is_empty() {
        exact_paths(
            root,
            &["checkout-index", "--force", "-z", "--stdin"],
            changed.into_iter(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
fn apply(root: &Path, revision: &str, change: &Change) -> anyhow::Result<View> {
    apply_checked(root, revision, change, |_| false)
}

fn apply_checked(
    root: &Path,
    revision: &str,
    change: &Change,
    unsaved: impl Fn(&Path) -> bool,
) -> anyhow::Result<View> {
    let before = status(root)?;
    ensure!(
        revision == before.revision,
        "repository changed, review again"
    );
    let literal =
        |args: &[&str]| jobs::capture(git_command(root).arg("--literal-pathspecs").args(args), 30);
    let mut message = "Updated".to_owned();
    match change {
        Change::StageAll => {
            ensure!(
                !before.files.iter().any(|f| f.conflict),
                "resolve conflicts first"
            );
            stage_reviewed(root, &before.files)?;
        }
        Change::Discard(path) => discard(root, &before, path.as_deref(), unsaved)?,
        Change::Stage(path) | Change::Unstage(path) => {
            // A staged deletion and its untracked replacement are separate
            // records for the same path. Select the side the user clicked.
            let stage = matches!(change, Change::Stage(_));
            let file = before
                .files
                .iter()
                .find(|f| f.path == *path && if stage { f.work != '.' } else { f.index != '.' })
                .context("file changed")?;
            if stage {
                stage_reviewed(root, std::slice::from_ref(file))?;
            } else {
                let mut args = if before.head.is_some() {
                    vec!["restore", "--staged", "--"]
                } else {
                    vec!["rm", "--cached", "--"]
                };
                args.push(path);
                if let Some(old) = &file.original {
                    args.push(old);
                }
                literal(&args)?;
            }
        }
        Change::Commit { all, message: body } => {
            ensure!(
                !body.trim().is_empty() && body.len() <= 65536,
                "enter a commit message"
            );
            ensure!(
                before.operation.is_none() && !before.files.iter().any(|f| f.conflict),
                "finish the current Git operation first"
            );
            if *all && before.files.iter().any(|f| f.work != '.') {
                stage_reviewed(root, &before.files)?;
            }
            let result = literal(&["commit", "-m", body])?;
            message = String::from_utf8_lossy(&result).into_owned();
        }
        Change::Switch { branch, remote } => {
            if *remote {
                ensure!(before.remotes.contains(branch), "unknown remote branch");
                literal(&["switch", "--no-overwrite-ignore", "--track", "--", branch])?;
            } else {
                ensure!(before.branches.contains(branch), "unknown branch");
                literal(&["switch", "--no-overwrite-ignore", "--", branch])?;
            }
        }
        Change::Pull | Change::Push | Change::Sync => {
            ensure!(
                before.operation.is_none(),
                "finish the current Git operation first"
            );
            let upstream = before.upstream.as_ref().context("no upstream configured")?;
            let (remote, destination) = before
                .tracking
                .as_ref()
                .context("expected a remote upstream")?;
            let mut head = before
                .head
                .as_deref()
                .context("nothing committed")?
                .to_owned();
            if !matches!(change, Change::Push) {
                jobs::capture(
                    // Request this exact ref. A broad fetch can leave a
                    // deleted upstream looking current in the tracking refs.
                    git_command(root).args([
                        "fetch",
                        "--no-recurse-submodules",
                        "--",
                        remote,
                        destination,
                    ]),
                    45,
                )?;
                let fetched = status(root)?;
                ensure!(
                    fetched.head == before.head
                        && fetched.upstream == before.upstream
                        && fetched.tracking == before.tracking
                        && fetched.branch == before.branch,
                    "checkout changed during fetch"
                );
                let upstream_id = fetched.upstream_id.context("upstream no longer exists")?;
                if fetched.ahead > 0 && fetched.behind > 0 {
                    return Ok(View::Updated {
                        message: "Branches diverged. No merge or push was attempted.".into(),
                        diverged: Some(fetched.revision),
                    });
                }
                if fetched.behind > 0 {
                    literal(&[
                        "-c",
                        "merge.autoStash=false",
                        "merge",
                        "--ff-only",
                        "--no-autostash",
                        "--no-overwrite-ignore",
                        &upstream_id,
                    ])?;
                    head = upstream_id;
                    "Fast-forwarded".clone_into(&mut message);
                } else {
                    "Already up to date".clone_into(&mut message);
                }
            }
            if !matches!(change, Change::Pull) {
                let current = status(root)?;
                ensure!(
                    current.branch == before.branch
                        && current.head.as_deref() == Some(&head)
                        && current.tracking == before.tracking
                        && current.upstream_id.is_some()
                        && current.upstream == before.upstream,
                    "branch changed, push stopped"
                );
                let destination = format!("{head}:{destination}");
                jobs::capture(
                    git_command(root).args([
                        "-c",
                        "push.followTags=false",
                        "push",
                        "--no-recurse-submodules",
                        "--",
                        remote,
                        &destination,
                    ]),
                    45,
                )
                .with_context(|| {
                    if matches!(change, Change::Sync) {
                        format!("{message}. Push failed")
                    } else {
                        "Push failed".into()
                    }
                })?;
                message = format!("Pushed to {upstream}");
            }
        }
    }
    Ok(View::Updated {
        message,
        diverged: None,
    })
}
fn valid_remote(remote: &str) -> bool {
    !remote.is_empty()
        && !remote.starts_with('-')
        && remote
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn submodule_reports_a_branch_only_for_an_attached_head() {
        let folder = setup();
        let root = folder.path().canonicalize().unwrap();
        let module = root.join("lib");
        std::fs::create_dir(&module).unwrap();
        git(&module, &["init", "-b", "v2"]).unwrap();
        git(
            &module,
            &[
                "-c",
                "user.name=Deck",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "module",
            ],
        )
        .unwrap();
        std::fs::write(
            root.join(".gitmodules"),
            "[submodule \"lib\"]\n path = lib\n",
        )
        .unwrap();
        git(&root, &["add", ".gitmodules", "lib"]).unwrap();
        let overview = read_status(&root, true).unwrap();
        assert_eq!(overview.revision, "");
        let attached = status(&root).unwrap();
        let inventory = inspect(&root).unwrap();
        assert_eq!(inventory.modules, attached.modules);
        assert_eq!(inventory.head, attached.head);
        assert_eq!(inventory.files, attached.files);
        assert_eq!(inventory.revision, "");
        std::fs::remove_file(root.join(".gitmodules")).unwrap();
        assert_eq!(inspect(&root).unwrap().modules, inventory.modules);
        git(&root, &["restore", "--", ".gitmodules"]).unwrap();
        assert_eq!(overview.modules[0].path, attached.modules[0].path);
        assert_eq!(overview.modules[0].checked_out, None);
        assert_eq!(attached.modules[0].branch.as_deref(), Some("v2"));
        git(&module, &["switch", "--detach"]).unwrap();
        let detached = status(&root).unwrap();
        assert_eq!(detached.modules[0].branch, None);
        assert_eq!(
            detached.modules[0].checked_out,
            attached.modules[0].checked_out
        );
    }

    #[test]
    fn nested_modules_use_the_full_path_from_the_project_root() {
        let mut state = Status {
            modules: vec![Module {
                path: "lib/nested".into(),
                recorded: "abc".into(),
                checked_out: None,
                branch: None,
                dirty: false,
            }],
            ..Status::default()
        };
        qualify_modules(&mut state, None);
        assert_eq!(state.modules[0].path, "lib/nested");
        qualify_modules(&mut state, Some("vendor/first"));
        assert_eq!(state.modules[0].path, "vendor/first/lib/nested");
    }
    fn setup() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "Deck test"],
            &["config", "user.email", "test@example.invalid"],
            &["config", "commit.gpgsign", "false"],
        ] {
            git(root.path(), args).unwrap();
        }
        root
    }
    #[test]
    fn worktree_comparison_includes_committed_and_local_changes_after_primary_advances() {
        let primary = setup();
        let root = primary.path().canonicalize().unwrap();
        fs::write(root.join("base"), "start").unwrap();
        git(&root, &["add", "."]).unwrap();
        git(&root, &["commit", "-qm", "base"]).unwrap();
        let task = tempfile::tempdir().unwrap();
        let dest = task.path().canonicalize().unwrap();
        git(
            &root,
            &[
                "clone",
                "-q",
                ".",
                dunce::simplified(&dest).to_str().unwrap(),
            ],
        )
        .unwrap();
        for (dir, name) in [(&root, "primary"), (&dest, "committed")] {
            fs::write(dir.join(name), "example").unwrap();
            git(dir, &["add", name]).unwrap();
            git(
                dir,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.org",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    name,
                ],
            )
            .unwrap();
        }
        fs::write(dest.join("base"), "modified").unwrap();
        fs::write(dest.join("new"), "untracked").unwrap();
        let View::Worktree { base, files } = cumulative(&dest, &root).unwrap() else {
            panic!()
        };
        assert_eq!(
            files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            ["base", "committed", "new"]
        );
        assert!(
            diff(&dest, &Range::Since(base), "new", None, 3)
                .unwrap()
                .contains("+untracked")
        );
    }
    #[test]
    fn discard_restores_the_index_and_never_sweeps_untracked_files() {
        let dir = setup();
        let root = &dir.path().canonicalize().unwrap();
        let file = root.join("[a]");
        fs::write(&file, "staged").unwrap();
        fs::write(root.join("gone"), "original").unwrap();
        apply(root, &status(root).unwrap().revision, &Change::StageAll).unwrap();
        fs::write(&file, "edited").unwrap();
        fs::remove_file(root.join("gone")).unwrap();
        fs::write(root.join("a"), "untracked").unwrap();
        let revision = status(root).unwrap().revision;
        assert!(
            apply_checked(root, &revision, &Change::Discard(None), |path| path == file).is_err()
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), "edited");
        apply(root, &revision, &Change::Discard(Some("[a]".into()))).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "staged");
        assert!(!root.join("gone").exists());
        assert!(apply(root, &revision, &Change::Discard(None)).is_err());
        apply(
            root,
            &status(root).unwrap().revision,
            &Change::Discard(None),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(root.join("gone")).unwrap(), "original");
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "untracked");
        apply(
            root,
            &status(root).unwrap().revision,
            &Change::Discard(Some("a".into())),
        )
        .unwrap();
        assert!(!root.join("a").exists());
        assert!(status(root).unwrap().files.iter().all(|f| f.index == 'A'));
    }

    #[test]
    fn discard_refuses_obstructions_and_intent_to_add_before_restoring_anything() {
        let directory = setup();
        let root = &directory.path().canonicalize().unwrap();
        let edited = root.join("edited");
        let parent = root.join("nested");
        let child = parent.join("child");
        fs::create_dir(&parent).unwrap();
        fs::write(&child, "original").unwrap();
        fs::write(&edited, "original").unwrap();
        git(root, &["add", "."]).unwrap();
        fs::write(&edited, "edited").unwrap();
        fs::remove_file(&child).unwrap();
        fs::remove_dir(&parent).unwrap();
        fs::write(&parent, "untracked").unwrap();
        let discard_all = || {
            apply(
                root,
                &status(root).unwrap().revision,
                &Change::Discard(None),
            )
        };
        assert!(discard_all().is_err());
        assert_eq!(fs::read_to_string(&parent).unwrap(), "untracked");
        assert_eq!(fs::read_to_string(&edited).unwrap(), "edited");

        fs::remove_file(&parent).unwrap();
        let intent = root.join("intent");
        fs::write(&intent, "only copy").unwrap();
        git(root, &["add", "-N", "intent"]).unwrap();
        assert!(discard_all().is_err());
        assert_eq!(fs::read_to_string(&intent).unwrap(), "only copy");
        assert_eq!(fs::read_to_string(&edited).unwrap(), "edited");
        assert!(!child.exists());
    }

    #[test]
    fn stage_recreated_path_after_staging_its_deletion() {
        let directory = setup();
        let root = &directory.path().canonicalize().unwrap();
        let file = root.join("recreated");
        fs::write(&file, "old").unwrap();
        git(root, &["add", "."]).unwrap();
        git(root, &["commit", "-qm", "base"]).unwrap();
        git(root, &["rm", "--cached", "recreated"]).unwrap();
        fs::write(&file, "new").unwrap();
        apply(
            root,
            &status(root).unwrap().revision,
            &Change::Stage("recreated".into()),
        )
        .unwrap();
        assert_eq!(text(root, &["show", ":recreated"]).unwrap(), "new");
    }

    #[test]
    fn stage_all_only_adds_reviewed_files() {
        let temp = setup();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join(crate::files::staging_name()), "partial").unwrap();
        fs::write(root.join("replaced"), "original").unwrap();
        git(&root, &["add", "replaced"]).unwrap();
        fs::remove_file(root.join("replaced")).unwrap();
        fs::create_dir(root.join("replaced")).unwrap();
        fs::write(
            root.join("replaced").join(crate::files::staging_name()),
            "partial",
        )
        .unwrap();
        fs::write(root.join("[a].txt"), "reviewed").unwrap();
        let reviewed = status(&root).unwrap();
        fs::write(root.join("a.txt"), "late").unwrap();
        stage_reviewed(&root, &reviewed.files).unwrap();
        assert_eq!(
            text(&root, &["diff", "--cached", "--name-only"]).unwrap(),
            "[a].txt"
        );
    }

    #[test]
    fn rejected_hook_keeps_the_index_and_literal_names_work() {
        let temp = setup();
        let root = &temp.path().canonicalize().unwrap();
        let hook = root.join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, "#!/bin/sh\necho rejected-by-hook >&2\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
        git(root, &["config", "core.hooksPath", ".git/hooks"]).unwrap();
        for name in ["[a].txt", "a.txt", ".env.example"] {
            fs::write(root.join(name), name).unwrap();
        }
        let revision = status(root).unwrap().revision;
        apply(root, &revision, &Change::Stage("[a].txt".into())).unwrap();
        let revision = status(root).unwrap().revision;
        let error = apply(
            root,
            &revision,
            &Change::Commit {
                all: false,
                message: "rejected".into(),
            },
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("rejected-by-hook"),
            "{error:#}"
        );
        assert_eq!(
            text(root, &["diff", "--cached", "--name-only"]).unwrap(),
            "[a].txt"
        );
        assert!(status(root).unwrap().head.is_none());
        assert!(git_path(root, "../path").is_err());
        assert!(git_path(root, ".git/config").is_err());
    }

    #[test]
    fn switch_and_pull_preserve_ignored_local_files() {
        let folder = setup();
        let root = &folder.path().canonicalize().unwrap();
        let peer = setup();
        let remote = peer.path();
        fs::write(remote.join(".gitignore"), "local.txt\n").unwrap();
        git(remote, &["add", ".gitignore"]).unwrap();
        git(remote, &["commit", "-m", "base"]).unwrap();
        git(root, &["remote", "add", "origin", remote.to_str().unwrap()]).unwrap();
        git(root, &["fetch", "origin"]).unwrap();
        git(root, &["switch", "-C", "main", "--track", "origin/main"]).unwrap();
        let local = root.join("local.txt");
        fs::write(&local, "only copy").unwrap();
        fs::write(remote.join("local.txt"), "incoming").unwrap();
        git(remote, &["add", "-f", "local.txt"]).unwrap();
        git(remote, &["commit", "-m", "track local.txt"]).unwrap();
        git(root, &["fetch", "origin"]).unwrap();
        git(root, &["branch", "incoming", "origin/main"]).unwrap();
        let before = status(root).unwrap();
        for change in [
            Change::Switch {
                branch: "incoming".into(),
                remote: false,
            },
            Change::Pull,
        ] {
            let result = apply(root, &before.revision, &change);
            assert_eq!(
                fs::read_to_string(&local).unwrap(),
                "only copy",
                "{change:?}"
            );
            assert!(result.is_err());
            assert_eq!(status(root).unwrap().head, before.head);
        }
    }

    #[test]
    fn sync_stops_on_divergence_even_with_rebase_configured() {
        let folder = setup();
        let canonical = folder.path().canonicalize().unwrap();
        let root = canonical.as_path();
        let peer = setup();
        let remote = peer.path();
        let commit = |dir: &Path, name: &str| {
            fs::write(dir.join(name), name).unwrap();
            git(dir, &["add", name]).unwrap();
            git(dir, &["commit", "-m", name]).unwrap();
        };
        commit(remote, "base");
        git(root, &["remote", "add", "origin", remote.to_str().unwrap()]).unwrap();
        git(root, &["fetch", "origin"]).unwrap();
        git(root, &["switch", "-C", "main", "--track", "origin/main"]).unwrap();
        git(root, &["config", "pull.rebase", "true"]).unwrap();
        commit(remote, "upstream");
        apply(root, &status(root).unwrap().revision, &Change::Pull).unwrap();
        assert!(root.join("upstream").exists());
        commit(root, "local");
        commit(remote, "another");
        let before = status(root).unwrap();
        assert!(matches!(
            apply(root, &before.revision, &Change::Sync).unwrap(),
            View::Updated { diverged: Some(revision), .. } if revision == status(root).unwrap().revision
        ));
        assert_eq!(before.head, status(root).unwrap().head);
        assert!(!remote.join("local").exists());
        assert!(!root.join("another").exists());

        git(remote, &["branch", "-m", "renamed"]).unwrap();
        let current = status(root).unwrap();
        assert!(apply(root, &current.revision, &Change::Sync).is_err());
        assert_eq!(text(remote, &["branch", "--list", "main"]).unwrap(), "");

        git(root, &["branch", "origin/local"]).unwrap();
        git(
            root,
            &["branch", "--set-upstream-to=refs/heads/origin/local"],
        )
        .unwrap();
        let local = status(root).unwrap();
        assert!(apply(root, &local.revision, &Change::Push).is_err());
        assert_eq!(text(remote, &["branch", "--list", "local"]).unwrap(), "");
    }

    #[test]
    fn an_open_git_tab_cannot_follow_a_reassigned_project() {
        use crate::tests::{ExitsWhenTold, test_host};
        use deck_protocol::control::{Command, Project, Reply};

        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = std::sync::mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(sender));
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for checkout in [&first, &second] {
            git(checkout.path(), &["init", "-q"]).unwrap();
        }
        let project = Project {
            id: uuid::Uuid::new_v4().to_string(),
            worktree: uuid::Uuid::new_v4().to_string(),
            name: "example".into(),
            remote: None,
        };
        let register = |path: &Path| {
            host.command(
                None,
                Command::Register {
                    project: project.clone(),
                    path: Some(path.display().to_string()),
                    clone: false,
                },
            )
            .unwrap();
        };
        register(first.path());
        let Reply::Opened(id) = host
            .command(
                None,
                Command::Open {
                    project: project.id.clone(),
                    kind: SurfaceKind::Git { module: None },
                },
            )
            .unwrap()
        else {
            panic!("expected Git tab");
        };
        register(second.path());
        let error = host.repository(id, Request::Status, true).unwrap_err();
        assert!(error.to_string().contains("checkout changed"));
    }

    #[test]
    fn identical_checkouts_do_not_share_an_approval() {
        let first = setup();
        let second = setup();
        let first = first.path().canonicalize().unwrap();
        let second = second.path().canonicalize().unwrap();
        let path = "changes.txt";
        for checkout in [&first, &second] {
            fs::write(checkout.join(path), "same").unwrap();
        }
        let review = status(&first).unwrap();
        assert!(apply(&second, &review.revision, &Change::Stage(path.into())).is_err());
    }

    #[test]
    fn opening_a_patch_does_not_hash_unrelated_untracked_files() {
        let temp = setup();
        let root = &temp.path().canonicalize().unwrap();
        for name in ["[a].cc", "a.cc"] {
            fs::write(root.join(name), "before\n").unwrap();
        }
        git(root, &["add", "."]).unwrap();
        for name in ["[a].cc", "a.cc"] {
            fs::write(root.join(name), format!("after {name}\n")).unwrap();
        }
        for index in 0..105 {
            fs::write(root.join(format!("other{index}")), "small\n").unwrap();
        }
        fs::File::create(root.join("huge"))
            .unwrap()
            .set_len((256 << 20) + 1)
            .unwrap();
        let mut state = read_status(root, true).unwrap();
        assert_eq!(state.revision, "");
        assert!(status(root).is_err());
        small_patches(root, &mut state).unwrap();
        for name in ["[a].cc", "a.cc"] {
            let patch = diff(root, &Range::Work, name, None, 3).unwrap();
            assert!(patch.contains(&format!("+after {name}")));
            assert_eq!(state.patches[name], patch);
            assert!(diff(root, &Range::Untracked, name, None, 3).is_err());
        }
        assert!(
            diff(root, &Range::Untracked, "other3", None, 3)
                .unwrap()
                .contains("+small")
        );
        assert!(diff(root, &Range::Work, "a.cc", Some("../secret"), 3).is_err());
    }

    #[test]
    fn a_history_page_can_end_where_a_side_branch_leaves() {
        use std::fmt::Write as _;
        let folder = setup();
        let root = folder.path().canonicalize().unwrap();
        // The newest commit and then 59 older ones on another branch fill the
        // first page. Both start at the root commit, which is on the next one.
        let mut input = String::new();
        let mut commit = |branch: &str, time: u32, from: &str| {
            writeln!(
                input,
                "commit refs/heads/{branch}\ncommitter A <a@b> {time} +0000\ndata 1\nx{from}"
            )
            .unwrap();
        };
        commit("side", 100, "");
        commit("long", 101, "\nfrom refs/heads/side");
        commit("side", 1000, "");
        for time in 102..160 {
            commit("long", time, "");
        }
        let stream = root.join("stream");
        fs::write(&stream, input).unwrap();
        let import = git_command(&root)
            .args(["fast-import", "--quiet"])
            .stdin(fs::File::open(&stream).unwrap())
            .status()
            .unwrap();
        assert!(import.success());

        let first = commits(&root, 0, None).unwrap();
        assert_eq!(first.len(), 60);
        let rest = commits(&root, 60, None).unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(first[59].parents, [rest[0].id.clone()]);
    }

    #[test]
    fn partial_stage_dirty_revision_and_root_diff() {
        let folder = setup();
        let canonical = folder.path().canonicalize().unwrap();
        let root = canonical.as_path();
        let path = "a b.txt";
        let edit = |value: &str| fs::write(root.join(path), value).unwrap();
        edit("before\n");
        let change = |action| apply(root, &status(root).unwrap().revision, &action).unwrap();
        change(Change::Stage(path.into()));
        edit("after\n");
        let state = status(root).unwrap();
        assert_eq!(state.files[0].index, 'A');
        assert_eq!(state.files[0].work, 'M');
        assert!(
            diff(root, &Range::Work, path, None, 3)
                .unwrap()
                .contains("+after")
        );
        assert!(
            diff(root, &Range::Index, path, None, 3)
                .unwrap()
                .contains("+before")
        );
        edit("other\n");
        assert!(
            apply(
                root,
                &state.revision,
                &Change::Commit {
                    all: true,
                    message: "stale".into()
                }
            )
            .is_err()
        );
        change(Change::Commit {
            all: false,
            message: "initial".into(),
        });
        let first = commits(root, 0, None).unwrap().remove(0);
        assert_eq!(first.message, "initial");
        assert_eq!(compare(root, None, &first.id).unwrap()[0].path, path);
        assert!(
            diff(
                root,
                &Range::Trees {
                    base: None,
                    head: first.id.clone()
                },
                path,
                None,
                3
            )
            .unwrap()
            .contains("+before")
        );
        assert_eq!(text(root, &["show", "HEAD:a b.txt"]).unwrap(), "before");
        change(Change::Commit {
            all: true,
            message: "second".into(),
        });
        let second = status(root).unwrap().head.unwrap();
        assert_eq!(
            compare(root, Some(&first.id), &second).unwrap()[0].index,
            'M'
        );
        assert_eq!(
            commits(root, 0, Some(&second)).unwrap()[0].parents,
            [first.id]
        );
        assert!(object("--help").is_err());
    }
}

//! Agents' own files: where they go, what each folder says about itself, and
//! the daily cleanup. Only `scratch` and the uv cache are ever deleted
//! without being asked for by name.
use super::{Host, lock, projects::Registry, read, save};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    SurfaceId,
    control::{Checkout, Reply, valid_name},
    data::{Entry, GENERAL, Kind, Reference, Request},
    paths,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FOLDER: &str = ".agent-data";
const ABOUT: &str = "ABOUT.md";
/// Deletions start with a rename into here, so that a slow one holds nobody
/// up and an interrupted one is finished the next day.
const TRASH: &str = "trash";
const DAY: u64 = 24 * 60 * 60;
const UNTOUCHED: u64 = 7 * DAY;
const UV_LIMIT: u64 = 10 << 30;
/// Also the wait before the first check, to stay out of a starting host's way.
const CHECK: Duration = Duration::from_mins(10);
/// Sizes not counted by then are reported as a minimum.
const COUNTING: Duration = Duration::from_secs(30);

fn base(name: &str) -> &str {
    name.split_once('/').map_or(name, |(base, _)| base)
}

fn in_checkout(path: &str) -> PathBuf {
    dunce::simplified(Path::new(path)).join(FOLDER)
}

/// False for a link, whose target is not ours to clean.
fn real_folder(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|data| data.is_dir())
}

pub(super) fn uv_cache(checkout: &Checkout) -> PathBuf {
    in_checkout(&checkout.path).join(Kind::UvCache.name())
}

/// Makes the checkout's scratch folder. Git ignores all of it without a
/// change to the project. A session or job works without it, so a failure is
/// only logged.
pub(crate) fn prepare(checkout: &Checkout) {
    let root = in_checkout(&checkout.path);
    let ignore = root.join(".gitignore");
    let make = || -> std::io::Result<()> {
        // `git clone URL .` and project generators need an empty folder.
        if fs::read_dir(&checkout.path)?.next().is_none() {
            return Ok(());
        }
        // Not create_dir_all, which would put an empty folder where a moved
        // or unmounted checkout was.
        match fs::create_dir(&root) {
            Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        if !ignore.try_exists()? {
            fs::write(&ignore, "*\n")?;
        }
        fs::create_dir_all(root.join(Kind::Scratch.name()))
    };
    if let Err(error) = make() {
        tracing::warn!(%error, root = %root.display(), "making the folder for agent data");
    }
}

#[derive(Default)]
struct Size {
    bytes: u64,
    newest: Option<SystemTime>,
    complete: bool,
}

/// `exact` asks each file for its own times. A folder's listing is faster but
/// on Windows shows a file that a program writes to as it was when last closed.
fn measure(path: &Path, until: Instant, exact: bool) -> Size {
    let mut size = Size {
        complete: true,
        ..Size::default()
    };
    #[cfg(unix)]
    let mut device = None;
    for item in walkdir::WalkDir::new(path).follow_root_links(false) {
        if Instant::now() >= until {
            size.complete = false;
            break;
        }
        let data = item.map_err(std::io::Error::from).and_then(|item| {
            if exact {
                item.path().symlink_metadata()
            } else {
                item.metadata().map_err(Into::into)
            }
        });
        let Ok(data) = data else {
            size.complete = false;
            continue;
        };
        if data.is_file() {
            size.bytes += data.len();
        }
        // Deleting a folder would empty a drive mounted inside it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            size.complete &= *device.get_or_insert(data.dev()) == data.dev();
        }
        // A copied or unpacked file can keep its original's modification
        // time. Not every file system records the creation time.
        let changed = data.modified().ok();
        size.complete &= changed.is_some();
        size.newest = size.newest.max(changed).max(data.created().ok());
    }
    size
}

/// PowerShell starts a UTF-8 file with a byte order mark.
fn bare(line: &str) -> &str {
    line.trim_start_matches('\u{feff}').trim()
}

fn field(line: &str) -> Option<(String, &str)> {
    let (name, value) = bare(line).split_once(':')?;
    Some((name.trim().to_lowercase(), value.trim()))
}

/// The header of an `ABOUT.md`, by lowercase name.
struct About(BTreeMap<String, String>);

impl About {
    fn read(folder: &Path) -> anyhow::Result<Option<Self>> {
        let file = match File::open(folder.join(ABOUT)) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(64 * 1024).read_to_end(&mut bytes)?;
        Ok(Some(Self::parse(&String::from_utf8_lossy(&bytes))))
    }

    fn parse(text: &str) -> Self {
        let lines: Vec<_> = text.lines().collect();
        // A line without a name must not hide a Needs below it.
        let fields = lines[Self::header(&lines)]
            .iter()
            .filter_map(|line| field(line))
            .map(|(name, value)| (name, value.to_owned()))
            .collect();
        Self(fields)
    }

    /// The first lines, up to an empty one.
    fn header(lines: &[&str]) -> std::ops::Range<usize> {
        let blank = |line: &&str| bare(line).is_empty();
        let start = lines.iter().take_while(|line| blank(line)).count();
        let length = lines[start..]
            .iter()
            .take_while(|line| !blank(line))
            .count();
        start..start + length
    }

    /// None if it is missing or says that there is none.
    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .get(name)
            .map(String::as_str)
            .filter(|value| !matches!(value.to_lowercase().as_str(), "" | "none" | "never" | "no"))
    }

    fn needs(&self) -> impl Iterator<Item = &str> {
        self.get("needs")
            .into_iter()
            .flat_map(|list| list.split(','))
            .map(str::trim)
            .filter(|need| !need.is_empty())
    }
}

/// When a folder's contents can go.
fn delete_rule(folder: Kind) -> &'static str {
    match folder {
        Kind::Task => "When the task is finished",
        Kind::Keep => "Only when the Captain says so",
        Kind::Cache | Kind::Scratch | Kind::UvCache => "When space is short",
    }
}

fn header(folder: Kind, about: &str, author: &str, remake: &str, needs: &[String]) -> String {
    let needs = if needs.is_empty() {
        "none".to_owned()
    } else {
        needs.join(", ")
    };
    let mut text = format!(
        "What:       {about}\nMade by:    {author}\nRemake:     {remake}\nDelete:     {}\nNeeds:      {needs}\n",
        delete_rule(folder)
    );
    if folder == Kind::Keep {
        text.push_str("Backed up:  never\n");
    }
    text
}

fn names(folder: &Path) -> anyhow::Result<Vec<String>> {
    if !real_folder(folder) {
        return Ok(Vec::new());
    }
    let mut names = fs::read_dir(folder)
        .with_context(|| format!("reading {}", folder.display()))?
        .map(|item| Ok(item?.file_name().to_string_lossy().into_owned()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    // Finder leaves this in every folder it shows.
    names.retain(|name| name != ".DS_Store");
    names.sort();
    Ok(names)
}

/// Moves `path` out of sight, on the same volume. `empty_trash` deletes it.
fn discard(root: &Path, path: &Path) -> std::io::Result<()> {
    let trash = root.join(TRASH);
    fs::create_dir_all(&trash)?;
    fs::rename(path, trash.join(uuid::Uuid::new_v4().to_string()))
}

fn empty_trash(root: &Path) -> anyhow::Result<()> {
    let trash = root.join(TRASH);
    if !real_folder(root) || !real_folder(&trash) {
        return Ok(());
    }
    let mut failure = None;
    for item in fs::read_dir(&trash)? {
        let path = item?.path();
        let removed = if real_folder(&path) {
            fs::remove_dir_all(&path)
        } else {
            // Windows removes a link to a folder as a folder.
            fs::remove_file(&path).or_else(|error| fs::remove_dir(&path).map_err(|_| error))
        };
        if let Err(error) = removed {
            failure = Some(anyhow::Error::from(error).context(path.display().to_string()));
        }
    }
    failure.map_or(Ok(()), Err)
}

/// Sets the uv cache aside to be deleted, unless uv is using it. uv holds
/// this lock for as long as a program it started runs.
fn retire_uv(root: &Path) -> anyhow::Result<bool> {
    let cache = root.join(Kind::UvCache.name());
    if !real_folder(root) || !real_folder(&cache) {
        return Ok(true);
    }
    // Without the lock file nothing says whether the cache is in use.
    let file = match File::options()
        .read(true)
        .write(true)
        .open(cache.join(".lock"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(false),
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    // Elsewhere the lock is held through the rename. Windows refuses to move
    // a folder with an open file, ours included, so a uv that starts in
    // between makes the rename fail instead.
    #[cfg(windows)]
    drop(file);
    match discard(root, &cache) {
        Err(error) if cfg!(windows) && error.kind() == ErrorKind::PermissionDenied => Ok(false),
        result => result.map(|()| true).map_err(Into::into),
    }
}

/// `host/agent-data.json`
#[derive(Default, Serialize, Deserialize)]
struct Cleanup {
    ran: u64,
    /// The items in scratch folders, by path. A file moved in on Windows
    /// keeps all its old times.
    seen: BTreeMap<String, Seen>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    /// When this item was first there, in Unix seconds.
    first: u64,
    /// Its own times then, in nanoseconds. Others mean that something else
    /// was moved to the same path since, whose week starts over.
    times: [Option<u64>; 2],
}

impl Seen {
    fn new(path: &Path, now: u64) -> std::io::Result<Self> {
        let data = path.symlink_metadata()?;
        let times = [data.modified(), data.created()].map(|time| {
            let since = time.ok()?.duration_since(UNIX_EPOCH).ok()?;
            u64::try_from(since.as_nanos()).ok()
        });
        Ok(Self { first: now, times })
    }
}

fn sweep_scratch(
    root: &Path,
    seen: &BTreeMap<String, Seen>,
    kept: &mut BTreeMap<String, Seen>,
    now: u64,
) -> anyhow::Result<()> {
    let scratch = root.join(Kind::Scratch.name());
    if !real_folder(root) || !real_folder(&scratch) {
        return Ok(());
    }
    for item in fs::read_dir(&scratch)? {
        let path = item?.path();
        let key = path.display().to_string();
        let mut current = match Seen::new(&path, now) {
            Ok(current) => current,
            // Usually just deleted by the program that made it.
            Err(error) => {
                tracing::warn!(%error, path = %key, "checking scratch");
                continue;
            }
        };
        if let Some(before) = seen.get(&key)
            && before.times == current.times
        {
            current.first = before.first;
        }
        if now.saturating_sub(current.first) >= UNTOUCHED {
            let size = measure(&path, Instant::now() + Duration::from_mins(5), true);
            let old = size
                .newest
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .is_some_and(|time| now.saturating_sub(time.as_secs()) >= UNTOUCHED);
            if size.complete && old {
                match discard(root, &path) {
                    Ok(()) => {
                        tracing::info!(path = %key, "deleting scratch untouched for 7 days");
                        continue;
                    }
                    // Windows refuses while a program has it open.
                    Err(error) => tracing::warn!(%error, path = %key, "deleting old scratch"),
                }
            }
        }
        kept.insert(key, current);
    }
    Ok(())
}

/// Returns whether a uv cache that should go was in use.
fn sweep(
    root: &Path,
    archived: bool,
    limit: u64,
    seen: &BTreeMap<String, Seen>,
    kept: &mut BTreeMap<String, Seen>,
    now: u64,
) -> anyhow::Result<bool> {
    sweep_scratch(root, seen, kept, now)?;
    let cache = root.join(Kind::UvCache.name());
    let excess = real_folder(&cache)
        && (archived
            || measure(&cache, Instant::now() + Duration::from_mins(5), false).bytes > limit);
    let busy = excess && !retire_uv(root)?;
    empty_trash(root)?;
    Ok(busy)
}

fn clean(folder: &Path, registry: &Registry, now: u64) -> anyhow::Result<()> {
    let state = folder.join("agent-data.json");
    let mut cleanup: Cleanup = read(&state)?;
    // A clock set back must not stop the cleanup until it catches up.
    if cleanup.ran <= now && now - cleanup.ran < DAY {
        return Ok(());
    }
    let mut kept = BTreeMap::new();
    let mut busy = false;
    let roots = registry
        .projects
        .iter()
        .map(|item| (in_checkout(&item.path), false))
        .chain(
            registry
                .archived
                .iter()
                .map(|item| (in_checkout(&item.path), true)),
        )
        .chain([(shared(folder)?.join(GENERAL), false)]);
    for (root, archived) in roots {
        match sweep(&root, archived, UV_LIMIT, &cleanup.seen, &mut kept, now) {
            Ok(waits) => busy |= waits,
            Err(error) => {
                tracing::warn!("cleaning {}: {error:#}", root.display());
                // What was not reached keeps its age.
                let prefix = root.display().to_string();
                for (path, first) in &cleanup.seen {
                    if Path::new(path).starts_with(&prefix) && Path::new(path).exists() {
                        kept.entry(path.clone()).or_insert_with(|| first.clone());
                    }
                }
            }
        }
    }
    cleanup.seen = kept;
    // Try a cache in use again in an hour.
    cleanup.ran = if busy {
        (now + 60 * 60).saturating_sub(DAY)
    } else {
        now
    };
    save(&state, &cleanup)
}

pub(super) fn start(host: &std::sync::Arc<Host>) -> anyhow::Result<()> {
    // A dev instance can have the everyday host's checkouts registered.
    if super::archive::isolated() {
        return Ok(());
    }
    let host = std::sync::Arc::downgrade(host);
    std::thread::Builder::new()
        .name("agent-data".into())
        .spawn(move || {
            let mut last = None;
            loop {
                std::thread::sleep(CHECK);
                let Some(host) = host.upgrade() else { return };
                let registry = lock(&host.work.registry).clone();
                let folder = host.folder.clone();
                drop(host);
                let failure = clean(&folder, &registry, crate::agents::now())
                    .err()
                    .map(|error| format!("{error:#}"));
                if failure != last {
                    if let Some(error) = &failure {
                        tracing::warn!("cleaning agent data: {error}");
                    }
                    last = failure;
                }
            }
        })?;
    Ok(())
}

/// The folder for what outlives a checkout. Only the everyday host uses the
/// one in the home folder.
fn shared(host: &Path) -> anyhow::Result<PathBuf> {
    let state = host.parent().context("missing state folder")?;
    if paths::default_state_dir().is_ok_and(|default| default == state) {
        let home = std::env::home_dir().context("missing home folder")?;
        return Ok(home.join("agent-data"));
    }
    Ok(state.join("agent-data"))
}

/// What to do with an archived worktree's task folders.
pub(super) struct Decisions {
    root: PathBuf,
    keep: Vec<(PathBuf, PathBuf)>,
    delete: Vec<PathBuf>,
}

/// Refuses until every task folder has a decision.
pub(super) fn decide(
    host: &Path,
    checkout: &Checkout,
    keep: &[String],
    delete: &[String],
) -> anyhow::Result<Decisions> {
    let root = in_checkout(&checkout.path);
    let tasks = root.join(Kind::Task.name());
    let found = names(&tasks)?;
    let mut decided = BTreeSet::new();
    for name in keep.iter().chain(delete) {
        ensure!(decided.insert(name), "{name} has two decisions");
        ensure!(found.contains(name), "no task folder named {name}");
    }
    let undecided: Vec<_> = found
        .iter()
        .filter(|name| !decided.contains(name))
        .collect();
    if !undecided.is_empty() {
        let mut text =
            "nothing was archived. Its task folders need a decision: add --delete NAME, \
            or --keep NAME to move one to the project's keep folder. Read its ABOUT.md first, and \
            check with deck data list that nothing needs it"
                .to_owned();
        for name in undecided {
            let about = About::read(&tasks.join(name)).ok().flatten();
            let what = about.as_ref().and_then(|about| about.get("what"));
            write!(text, "\n  {name}  {}", what.unwrap_or("(no ABOUT.md)"))?;
        }
        bail!(text);
    }
    let shelf = shared(host)?
        .join(base(&checkout.project.name))
        .join(Kind::Keep.name());
    let keep = keep
        .iter()
        .map(|name| {
            let (from, to) = (tasks.join(name), shelf.join(name));
            fs::read_to_string(from.join(ABOUT)).with_context(|| {
                format!(
                    "nothing was archived. Write an {ABOUT} as UTF-8 in {} before keeping it",
                    from.display()
                )
            })?;
            ensure!(!to.try_exists()?, "{} already exists", to.display());
            Ok((from, to))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    if !keep.is_empty() {
        check_move(&root, &shelf).with_context(|| {
            format!(
                "nothing was archived. A folder cannot move to {}. If that is on another drive, \
                copy it there yourself, check the copy, then use --delete",
                shelf.display()
            )
        })?;
    }
    Ok(Decisions {
        root,
        keep,
        delete: delete.iter().map(|name| tasks.join(name)).collect(),
    })
}

/// The real move comes after the checkout is archived, too late to refuse.
fn check_move(root: &Path, shelf: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(shelf)?;
    let probe = tempfile::Builder::new().prefix("move-").tempdir_in(root)?;
    let moved = shelf.join(probe.path().file_name().context("missing folder name")?);
    fs::rename(probe.path(), &moved)?;
    fs::remove_dir(&moved)?;
    Ok(())
}

impl Decisions {
    pub(super) fn carry_out(self) -> anyhow::Result<()> {
        for (from, to) in &self.keep {
            fs::create_dir_all(to.parent().context("missing keep folder")?)?;
            fs::rename(from, to).with_context(|| {
                format!("could not move {} to {}", from.display(), to.display())
            })?;
            relabel(&to.join(ABOUT))?;
        }
        for path in &self.delete {
            discard(&self.root, path).with_context(|| format!("deleting {}", path.display()))?;
        }
        // The daily cleanup tries again.
        if let Err(error) = retire_uv(&self.root) {
            tracing::warn!("deleting the uv cache of an archived worktree: {error:#}");
        }
        let root = self.root;
        std::thread::Builder::new()
            .name("agent-data-trash".into())
            .spawn(move || {
                if let Err(error) = empty_trash(&root) {
                    tracing::warn!("deleting agent data: {error:#}");
                }
            })?;
        Ok(())
    }
}

/// A kept task folder no longer goes when its task is finished.
fn relabel(about: &Path) -> anyhow::Result<()> {
    let text = fs::read_to_string(about)?;
    let mut lines: Vec<_> = text.lines().collect();
    let rule = format!("Delete:     {}", delete_rule(Kind::Keep));
    let header = About::header(&lines);
    let start = header.start;
    let mut found = false;
    for line in &mut lines[header] {
        if field(line).is_some_and(|(name, _)| name == "delete") {
            *line = &rule;
            found = true;
        }
    }
    if !found {
        lines.insert(start, &rule);
    }
    paths::write_atomically(about, (lines.join("\n") + "\n").as_bytes())
}

/// Lists one folder's contents. Sizes come later, so that the links between
/// folders are complete even if there is no time to count.
fn entries(project: &str, folder: Kind, path: &Path) -> anyhow::Result<Vec<Entry>> {
    names(path)?
        .into_iter()
        .map(|name| {
            let path = path.join(&name);
            let mut problems = Vec::new();
            let mut about = None;
            if path.is_dir() {
                match About::read(&path) {
                    Ok(Some(read)) => about = Some(read),
                    Ok(None) => problems.push("no ABOUT.md".to_owned()),
                    Err(error) => problems.push(format!("reading ABOUT.md: {error:#}")),
                }
            } else {
                problems.push("loose file, it belongs in a folder".to_owned());
            }
            let get = |name| about.as_ref().and_then(|about| about.get(name));
            if about.is_some() && get("what").is_none() {
                problems.push("ABOUT.md does not say What".to_owned());
            }
            if folder == Kind::Keep && get("backed up").is_none() {
                problems.push("no recorded backup".to_owned());
            }
            Ok(Entry {
                project: project.to_owned(),
                folder,
                name: Some(name),
                path: path.display().to_string(),
                bytes: 0,
                complete: false,
                needs: about
                    .iter()
                    .flat_map(About::needs)
                    .map(str::to_owned)
                    .collect(),
                about: get("what").map(str::to_owned),
                needed_by: Vec::new(),
                problems,
            })
        })
        .collect()
}

/// Fills in `needed_by` from the other side, which nobody has to maintain.
fn link(entries: &mut [Entry]) {
    for index in 0..entries.len() {
        let from = entries[index].clone();
        let project = base(&from.project);
        let label = format!(
            "{}:{}/{}",
            from.project,
            from.folder.name(),
            from.name.as_deref().unwrap_or_default()
        );
        for need in &from.needs {
            let target = match need.parse::<Reference>() {
                Ok(target) => target,
                Err(error) => {
                    entries[index].problems.push(format!("Needs: {error}"));
                    continue;
                }
            };
            let matches = |entry: &Entry| {
                entry.folder == target.folder
                    && entry.name.as_ref() == Some(&target.name)
                    && base(&entry.project) == target.project.as_deref().unwrap_or(project)
            };
            // Two tasks can use the same name. Prefer the one beside it.
            let beside = entries
                .iter()
                .any(|entry| matches(entry) && entry.project == from.project);
            let mut found = false;
            for entry in entries.iter_mut().filter(|entry| matches(entry)) {
                if !beside || entry.project == from.project {
                    entry.needed_by.push(label.clone());
                    found = true;
                }
            }
            if !found {
                entries[index]
                    .problems
                    .push(format!("needs {need}, which is gone"));
            }
        }
    }
}

impl Host {
    pub(super) fn agent_data(&self, request: Request) -> anyhow::Result<Reply> {
        Ok(match request {
            Request::List { project } => Reply::Data(self.list_data(project.as_deref())?),
            Request::Create {
                project,
                session,
                folder,
                name,
                about,
                remake,
                needs,
            } => {
                let checkout = project.map(|id| self.work.checkout(&id)).transpose()?;
                ensure!(
                    Kind::NAMED.contains(&folder),
                    "{} has no named folders",
                    folder.name()
                );
                ensure!(
                    valid_name(&name),
                    "use up to 80 letters, digits, dots, dashes or underscores for the name"
                );
                for text in std::iter::once(&about).chain(&remake) {
                    ensure!(
                        !text.trim().is_empty() && !text.contains(char::is_control),
                        "describe it in one line, and put more below the header"
                    );
                }
                for need in &needs {
                    need.parse::<Reference>()?;
                }
                let remake = match (remake, folder) {
                    (Some(remake), _) => remake,
                    (None, Kind::Cache) => {
                        bail!("say with --remake how to make it again. If you can't, use keep")
                    }
                    (None, Kind::Keep) => "Can't".to_owned(),
                    (None, _) => "Not needed after the task".to_owned(),
                };
                let root = match &checkout {
                    Some(item) if !folder.shared() => {
                        prepare(item);
                        in_checkout(&item.path)
                    }
                    Some(item) => shared(&self.folder)?.join(base(&item.project.name)),
                    None => shared(&self.folder)?.join(GENERAL),
                };
                let parent = root.join(folder.name());
                fs::create_dir_all(&parent)?;
                let path = parent.join(name);
                fs::create_dir(&path).with_context(|| format!("creating {}", path.display()))?;
                let text = header(folder, &about, &self.author(session), &remake, &needs);
                fs::write(path.join(ABOUT), text)?;
                Reply::Text(path.display().to_string())
            }
        })
    }

    /// Names the session so that its conversation can still be found once
    /// the tab is gone.
    fn author(&self, session: Option<SurfaceId>) -> String {
        let mut text = paths::machine_name();
        if let Some(id) = session {
            let title = self
                .surface(id)
                .map_or_else(|_| String::new(), |surface| surface.program.info().title);
            let conversation = self
                .lock_saved()
                .surfaces
                .iter()
                .find(|record| record.id == id && record.agent_session.is_some())
                .and_then(super::archive::native);
            text = format!("{text}/{}", id.0);
            if !title.is_empty() {
                text = format!("{text} \"{}\"", title.replace(char::is_control, " "));
            }
            if let Some((_, key)) = conversation {
                text = format!("{text}, {key}");
            }
        }
        let zone = jiff::tz::TimeZone::system();
        format!(
            "{text}, {}",
            zone.to_datetime(jiff::Timestamp::now()).date()
        )
    }

    fn list_data(&self, project: Option<&str>) -> anyhow::Result<Vec<Entry>> {
        let registry = lock(&self.work.registry).clone();
        let shared = shared(&self.folder)?;
        let mut found = Vec::new();
        let mut unnamed = Vec::new();
        for item in registry.projects.iter().chain(&registry.archived) {
            let root = in_checkout(&item.path);
            let name = &item.project.name;
            found.extend(entries(name, Kind::Task, &root.join(Kind::Task.name()))?);
            unnamed.push((name.clone(), Kind::Scratch, root.clone()));
            unnamed.push((name.clone(), Kind::UvCache, root));
        }
        // Includes projects no longer registered here.
        for name in names(&shared)? {
            let root = shared.join(&name);
            for kind in Kind::NAMED {
                found.extend(entries(&name, kind, &root.join(kind.name()))?);
            }
            unnamed.push((name, Kind::Scratch, root));
        }
        link(&mut found);
        for (name, folder, root) in unnamed {
            let path = root.join(folder.name());
            if !names(&path)?.is_empty() {
                found.push(Entry {
                    project: name,
                    folder,
                    name: None,
                    path: path.display().to_string(),
                    bytes: 0,
                    complete: false,
                    about: None,
                    needs: Vec::new(),
                    needed_by: Vec::new(),
                    problems: Vec::new(),
                });
            }
        }
        found.retain(|entry| project.is_none_or(|name| name == base(&entry.project)));
        let until = Instant::now() + COUNTING;
        for entry in &mut found {
            let size = measure(Path::new(&entry.path), until, false);
            (entry.bytes, entry.complete) = (size.bytes, size.complete);
        }
        found.sort_by(|a, b| (&a.project, a.folder, &a.name).cmp(&(&b.project, b.folder, &b.name)));
        Ok(found)
    }
}

#[cfg(test)]
mod tests;

use super::*;
use deck_protocol::control::{Command, Project};

const NONE: [&str; 0] = [];

fn checkout(root: &Path, name: &str) -> Checkout {
    let path = root.join(name.replace('/', "-"));
    fs::create_dir_all(&path).unwrap();
    Checkout {
        project: Project {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
            worktree: "x".into(),
            remote: None,
        },
        path: path.display().to_string(),
    }
}

/// A host in its own state folder, with a project and a task of it.
fn host(root: &Path) -> (Host, Checkout, Checkout) {
    let state = root.join("state/host");
    fs::create_dir_all(&state).unwrap();
    let (host, _events) = crate::tests::test_host(&state, crate::starter::ProgramStarter);
    let (main, task) = (checkout(root, "synth"), checkout(root, "synth/wind"));
    lock(&host.work.registry).projects = vec![main.clone(), task.clone()];
    (host, main, task)
}

fn list(host: &Host) -> Vec<Entry> {
    let request = Request::List {
        project: Some("synth".into()),
    };
    // A paired machine may list, and only list.
    let Reply::Data(entries) = host.command(Some("peer"), Command::Data(request)).unwrap() else {
        panic!("expected folders")
    };
    entries
}

fn folder(root: &Path, path: &str, about: &str) -> PathBuf {
    let path = root.join(path);
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join(ABOUT), about).unwrap();
    path
}

#[cfg(windows)]
#[test]
fn a_file_still_being_written_is_not_untouched() {
    use std::{io::Write as _, os::windows::fs::FileTimesExt as _};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("log");
    let old = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let times = fs::FileTimes::new().set_modified(old).set_created(old);
    File::create(&path).unwrap().set_times(times).unwrap();
    let mut file = File::options().append(true).open(&path).unwrap();
    file.write_all(b"line").unwrap();
    let size = measure(root.path(), Instant::now() + Duration::from_secs(10), true);
    assert_eq!(size.bytes, 4);
    let size = measure(&path, Instant::now() + Duration::from_secs(10), true);
    assert!(size.newest.unwrap() > old + Duration::from_secs(DAY));
}

/// A symlink needs special rights on Windows, a junction does not.
fn link_folder(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    super::super::jobs::capture(
        std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([link, target]),
        10,
    )
    .unwrap();
}

#[test]
fn preparing_leaves_an_empty_or_missing_checkout_alone() {
    let root = tempfile::tempdir().unwrap();
    let item = checkout(root.path(), "synth");
    let ignore = in_checkout(&item.path).join(".gitignore");
    prepare(&item);
    assert_eq!(names(Path::new(&item.path)).unwrap(), NONE);
    fs::write(Path::new(&item.path).join("source"), "").unwrap();
    prepare(&item);
    prepare(&item);
    assert!(in_checkout(&item.path).join("scratch").is_dir());
    assert_eq!(fs::read_to_string(ignore).unwrap(), "*\n");
    fs::remove_dir_all(&item.path).unwrap();
    prepare(&item);
    assert!(!Path::new(&item.path).exists());
}

#[test]
fn a_header_survives_what_editors_and_agents_do_to_it() {
    let root = tempfile::tempdir().unwrap();
    let text =
        "\u{feff}\nWhat: Wind\nrecorded at sea\n Delete : later\nNeeds: keep/a\n\nDelete: x\n";
    let path = folder(root.path(), "wind", text);
    let check = |rule| {
        let about = About::read(&path).unwrap().unwrap();
        assert_eq!(about.get("what"), Some("Wind"));
        assert_eq!(about.needs().collect::<Vec<_>>(), ["keep/a"]);
        assert_eq!(about.get("delete"), Some(rule));
    };
    check("later");
    relabel(&path.join(ABOUT)).unwrap();
    check(delete_rule(Kind::Keep));
    fs::write(path.join(ABOUT), "\nWhat: Wind\nNeeds: keep/a\n").unwrap();
    relabel(&path.join(ABOUT)).unwrap();
    check(delete_rule(Kind::Keep));
    let first = About::parse("\u{feff}What: Wind");
    assert_eq!(first.get("what"), Some("Wind"));
}

#[test]
fn a_new_folder_records_who_made_it_and_when_it_can_go() {
    let root = tempfile::tempdir().unwrap();
    let (host, ..) = host(root.path());
    let create = |folder, name: &str, remake: Option<&str>| Request::Create {
        project: None,
        session: None,
        folder,
        name: name.into(),
        about: "Wind recordings".into(),
        remake: remake.map(str::to_owned),
        needs: vec!["cache/models".into(), "other:keep/a".into()],
    };
    let Reply::Text(path) = host.agent_data(create(Kind::Keep, "wind", None)).unwrap() else {
        panic!("expected a path")
    };
    // Never the real home folder from a test's host.
    assert_eq!(
        Path::new(&path),
        root.path().join("state/agent-data/general/keep/wind")
    );
    let about = About::read(Path::new(&path)).unwrap().unwrap();
    assert_eq!(about.get("what"), Some("Wind recordings"));
    assert_eq!(about.get("delete"), Some("Only when the Captain says so"));
    assert_eq!(about.get("backed up"), None);
    assert!(
        about
            .get("made by")
            .unwrap()
            .contains(&paths::machine_name())
    );
    assert_eq!(
        about.needs().collect::<Vec<_>>(),
        ["cache/models", "other:keep/a"]
    );
    for refused in [
        create(Kind::Keep, "wind", None),
        create(Kind::Keep, "../wind", None),
        create(Kind::Cache, "models", None),
        create(Kind::Cache, "models", Some("two\nlines")),
        create(Kind::Scratch, "wind", None),
    ] {
        assert!(host.agent_data(refused).is_err());
    }
    let remote = Command::Data(create(Kind::Keep, "remote", None));
    assert!(host.command(Some("peer"), remote).is_err());
}

#[test]
fn the_list_links_folders_and_reports_what_is_wrong() {
    let root = tempfile::tempdir().unwrap();
    let (host, main, task) = host(root.path());
    let shelf = root.path().join("state/agent-data/synth");
    let (main, task) = (in_checkout(&main.path), in_checkout(&task.path));
    folder(
        &shelf,
        "keep/wind",
        "What: Wind\nBacked up: T9, 2026-12-28\n",
    );
    folder(
        &shelf,
        "keep/rain",
        "\nwhat: Rain\n\nNeeds: ignored below it\n",
    );
    folder(
        &task,
        "task/presets",
        "What: P\nNeeds: keep/wind, keep/gone, x\n",
    );
    // The same name in two checkouts: each uses the one beside it.
    folder(&task, "task/shared", "What: S\n");
    folder(&main, "task/shared", "What: S\n");
    folder(&task, "task/user", "What: U\nNeeds: task/shared\n");
    fs::create_dir_all(shelf.join("cache/bare")).unwrap();
    // One that cannot be read must not hide the others.
    fs::create_dir_all(shelf.join("cache/broken").join(ABOUT)).unwrap();
    fs::write(shelf.join("cache/loose.bin"), [0; 5]).unwrap();
    fs::create_dir_all(task.join("scratch")).unwrap();
    fs::write(task.join("scratch/note"), [0; 7]).unwrap();
    let entries = list(&host);
    let find = |project: &str, folder, name: &str| {
        entries
            .iter()
            .find(|entry| {
                entry.project == project
                    && entry.folder == folder
                    && entry.name.as_deref().unwrap_or_default() == name
            })
            .unwrap()
    };
    let wind = find("synth", Kind::Keep, "wind");
    assert_eq!(wind.needed_by, ["synth/wind:task/presets"]);
    assert!(wind.problems.is_empty() && wind.complete);
    let rain = find("synth", Kind::Keep, "rain");
    assert_eq!(rain.about.as_deref(), Some("Rain"));
    assert_eq!(rain.problems, ["no recorded backup"]);
    let problems = &find("synth/wind", Kind::Task, "presets").problems;
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert_eq!(problems[0], "needs keep/gone, which is gone");
    assert_eq!(
        find("synth/wind", Kind::Task, "shared").needed_by,
        ["synth/wind:task/user"]
    );
    assert_eq!(find("synth", Kind::Task, "shared").needed_by, NONE);
    assert_eq!(find("synth", Kind::Cache, "bare").problems, ["no ABOUT.md"]);
    let broken = &find("synth", Kind::Cache, "broken").problems;
    assert!(broken[0].starts_with("reading ABOUT.md"), "{broken:?}");
    let loose = find("synth", Kind::Cache, "loose.bin");
    assert!(loose.problems[0].starts_with("loose file"));
    assert_eq!(loose.bytes, 5);
    assert_eq!(find("synth/wind", Kind::Scratch, "").bytes, 7);
}

#[test]
fn archiving_waits_for_a_decision_on_every_task_folder() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state/host");
    let task = checkout(root.path(), "synth/wind");
    let data = in_checkout(&task.path);
    folder(
        &data,
        "task/results",
        "What: Results\nDelete: later\n\nMore: x\n",
    );
    folder(&data, "task/old", "What: Old\n");
    fs::create_dir_all(data.join("task/bare")).unwrap();
    let decide = |keep: &[&str], delete: &[&str]| {
        let own = |names: &[&str]| names.iter().map(|&n| n.to_owned()).collect::<Vec<_>>();
        decide(&state, &task, &own(keep), &own(delete))
    };
    let error = decide(&[], &["old"]).err().unwrap().to_string();
    assert!(error.contains("results  Results") && error.contains("bare  (no ABOUT.md)"));
    assert!(!error.contains("old  Old"));
    assert!(decide(&["results", "bare"], &["old"]).is_err());
    assert!(decide(&["results"], &["old", "bare", "results"]).is_err());
    assert!(decide(&["results"], &["old", "bare", "../task"]).is_err());
    assert!(data.join("task/old").exists());

    let shelf = root.path().join("state/agent-data/synth/keep");
    // It cannot move there, which is found out before anything is archived.
    fs::create_dir_all(shelf.parent().unwrap()).unwrap();
    fs::write(&shelf, "").unwrap();
    assert!(decide(&["results"], &["old", "bare"]).is_err());
    fs::remove_file(&shelf).unwrap();
    folder(&shelf, "results", "What: Another\n");
    assert!(decide(&["results"], &["old", "bare"]).is_err());
    fs::remove_dir_all(shelf.join("results")).unwrap();
    let about = data.join("task/results").join(ABOUT);
    let text = fs::read(&about).unwrap();
    fs::write(&about, b"\xff\xfeW\0").unwrap();
    assert!(decide(&["results"], &["old", "bare"]).is_err());
    fs::write(&about, text).unwrap();
    decide(&["results"], &["old", "bare"])
        .unwrap()
        .carry_out()
        .unwrap();
    assert_eq!(names(&data.join("task")).unwrap(), NONE);
    assert_eq!(names(&shelf).unwrap(), ["results"]);
    assert_eq!(
        fs::read_to_string(shelf.join("results").join(ABOUT)).unwrap(),
        "What: Results\nDelete:     Only when the Captain says so\n\nMore: x\n"
    );
}

#[test]
fn only_scratch_untouched_for_a_week_is_deleted() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join(FOLDER);
    let scratch = data.join("scratch");
    fs::create_dir_all(scratch.join("old/inner")).unwrap();
    fs::create_dir_all(scratch.join("used/inner")).unwrap();
    for file in ["old/inner/a", "used/inner/a", "moved", "loose", "swapped"] {
        fs::write(scratch.join(file), "x").unwrap();
    }
    folder(&data, "task/a", "What: A\n");
    // Creation times cannot be set everywhere, so the check runs later.
    let now = crate::agents::now() + 8 * DAY;
    let changed = UNIX_EPOCH + Duration::from_secs(now - DAY);
    File::options()
        .write(true)
        .open(scratch.join("used/inner/a"))
        .unwrap()
        .set_modified(changed)
        .unwrap();
    let key = |name: &str| scratch.join(name).display().to_string();
    let item = |name: &str, first| (key(name), Seen::new(&scratch.join(name), first).unwrap());
    let mut seen =
        BTreeMap::from(["old", "used", "loose", "swapped"].map(|n| item(n, now - 8 * DAY)));
    seen.insert(key("gone"), seen[&key("old")].clone());
    // Replaced since by a file with old times of its own.
    File::options()
        .write(true)
        .open(scratch.join("swapped"))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let mut kept = BTreeMap::new();
    let busy = sweep(&data, false, 1, &seen, &mut kept, now).unwrap();
    assert!(!busy);
    assert_eq!(names(&scratch).unwrap(), ["moved", "swapped", "used"]);
    // One with old times was first seen just now, so its week starts here.
    assert_eq!(
        kept,
        BTreeMap::from([
            item("moved", now),
            item("swapped", now),
            item("used", now - 8 * DAY),
        ])
    );
    assert_eq!(names(&data.join(TRASH)).unwrap(), NONE);
    assert!(data.join("task/a").join(ABOUT).exists());
}

#[test]
fn cleaning_never_follows_a_link() {
    let root = tempfile::tempdir().unwrap();
    let outside = root.path().join("outside");
    fs::create_dir_all(outside.join("scratch")).unwrap();
    let file = outside.join("scratch/file");
    fs::write(&file, "x").unwrap();
    let data = root.path().join(FOLDER);
    let now = crate::agents::now() + 8 * DAY;
    // Its target's times say nothing about the link.
    let used = UNIX_EPOCH + Duration::from_secs(now);
    let handle = File::options().write(true).open(&file).unwrap();
    handle.set_modified(used).unwrap();
    drop(handle);
    let clean = |path: &Path| {
        let item = Seen::new(path, 0).unwrap();
        let seen = BTreeMap::from([(path.display().to_string(), item)]);
        sweep(&data, true, 0, &seen, &mut BTreeMap::new(), now).unwrap();
    };
    link_folder(&outside, &data);
    clean(&data.join("scratch").join("file"));
    fs::remove_dir(&data)
        .or_else(|_| fs::remove_file(&data))
        .unwrap();
    fs::create_dir_all(data.join("scratch")).unwrap();
    link_folder(&outside, &data.join("scratch").join("link"));
    clean(&data.join("scratch").join("link"));
    assert_eq!(names(&data.join("scratch")).unwrap(), NONE);
    assert_eq!(names(&data.join(TRASH)).unwrap(), NONE);
    assert!(file.exists());
}

#[test]
fn a_uv_cache_goes_whole_when_too_large_and_unused() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join(FOLDER);
    let cache = data.join("uv-cache");
    fs::create_dir_all(cache.join("wheels")).unwrap();
    let wheel = cache.join("wheels/file");
    fs::write(&wheel, [0; 100]).unwrap();
    let mut permissions = fs::metadata(&wheel).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&wheel, permissions).unwrap();
    let sweep = |archived, limit| {
        let (seen, mut kept) = (BTreeMap::new(), BTreeMap::new());
        sweep(&data, archived, limit, &seen, &mut kept, 0).unwrap()
    };
    // Without uv's lock file nothing says that it is unused.
    assert!(sweep(false, 10) && wheel.exists());
    let lock = File::create(cache.join(".lock")).unwrap();
    assert!(!sweep(false, 1000) && wheel.exists());
    lock.lock_shared().unwrap();
    assert!(sweep(false, 10) && sweep(true, 1000) && wheel.exists());
    drop(lock);
    assert!(!sweep(true, 1000) && !cache.exists());
    assert_eq!(names(&data.join(TRASH)).unwrap(), NONE);
}

#[test]
fn the_cleanup_runs_once_a_day() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state/host");
    fs::create_dir_all(&state).unwrap();
    let registry = Registry::default();
    let ran = |now| {
        clean(&state, &registry, now).unwrap();
        read::<Cleanup>(&state.join("agent-data.json")).unwrap().ran
    };
    let now = 100 * DAY;
    assert_eq!(ran(now), now);
    assert_eq!(ran(now + DAY - 1), now);
    assert_eq!(ran(now + DAY), now + DAY);
    // A clock that was ahead does not stop it for good.
    assert_eq!(ran(now), now);
}

#[test]
fn the_cleanup_covers_archives_and_returns_to_a_cache_in_use() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state/host");
    fs::create_dir_all(&state).unwrap();
    let (main, task) = (
        checkout(root.path(), "synth"),
        checkout(root.path(), "synth/wind"),
    );
    for item in [&main, &task] {
        fs::create_dir_all(uv_cache(item)).unwrap();
        prepare(item);
        File::create(uv_cache(item).join(".lock")).unwrap();
    }
    let note = in_checkout(&main.path).join("scratch").join("note");
    fs::write(&note, "x").unwrap();
    let registry = Registry {
        projects: vec![main.clone()],
        archived: vec![task.clone()],
        ..Registry::default()
    };
    let run = |now| {
        clean(&state, &registry, now).unwrap();
        read::<Cleanup>(&state.join("agent-data.json")).unwrap()
    };
    let lock = File::open(uv_cache(&task).join(".lock")).unwrap();
    lock.lock_shared().unwrap();
    let now = crate::agents::now();
    let cleanup = run(now);
    assert_eq!(cleanup.ran, now + 60 * 60 - DAY);
    assert_eq!(cleanup.seen[&note.display().to_string()].first, now);
    drop(lock);
    assert_eq!(run(now + 60 * 60 - 1).ran, now + 60 * 60 - DAY);
    assert!(uv_cache(&task).exists());
    assert_eq!(run(now + 60 * 60).ran, now + 60 * 60);
    assert!(!uv_cache(&task).exists() && uv_cache(&main).exists());
    assert!(note.exists());
    run(now + 8 * DAY);
    assert!(!note.exists());
}

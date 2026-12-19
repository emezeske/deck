//! Bound the cost of switching feature sets in the local Cargo cache.
//! The layout and locks below belong to the pinned Cargo toolchain. Ignore
//! unknown layouts. Never search for other target directories or follow links.

use crate::{CommandResult, Outcome, UsageError, repo_root};
use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_hours(24);
const RETENTION: Duration = Duration::from_hours(48);
const CRATES: &[&str] = &[
    "deck",
    "deck-client",
    "deck-host",
    "deck-protocol",
    "deck-crash",
    "xtask",
    "gpui",
    "gpui-kit",
    "gpui-component",
    "gpui-base",
    "gpui-kit-assets",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Daily,
    Preview,
    Manual,
}

pub(crate) fn run(arguments: &[String]) -> CommandResult {
    let mode = match arguments {
        [] => Mode::Manual,
        [arg] if arg == "--dry-run" => Mode::Preview,
        _ => return Err(UsageError("expected prune [--dry-run]".into())),
    };
    prune(repo_root(), mode, SystemTime::now())
        .map_err(|error| UsageError(format!("pruning Cargo cache: {error}")))?;
    Ok(Outcome::Passed)
}

pub(crate) fn daily() {
    if let Err(error) = prune(repo_root(), Mode::Daily, SystemTime::now()) {
        eprintln!("xtask: could not prune Cargo cache: {error}");
    }
}

fn prune(root: &Path, mode: Mode, now: SystemTime) -> io::Result<usize> {
    let target = root.canonicalize()?.join("target");
    let mut count = 0;
    if directory(&target)?
        && regular(&target.join("CACHEDIR.TAG"))?
        && fs::read(target.join("CACHEDIR.TAG"))?
            .starts_with(b"Signature: 8a477f597d28d172789f06886806bc55")
    {
        for profile in ["debug", "release"] {
            count += prune_profile(&target.join(profile), mode, now)?;
        }
    }
    if mode != Mode::Daily || count > 0 {
        let action = if mode == Mode::Preview {
            "would remove"
        } else {
            "removed"
        };
        println!("prune: {action} {count} cache directories");
    }
    Ok(count)
}

fn directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(info.is_dir() && path.canonicalize()? == path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn regular(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(info.is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn prune_profile(profile: &Path, mode: Mode, now: SystemTime) -> io::Result<usize> {
    let lock = profile.join(".cargo-build-lock");
    if !directory(profile)? || !regular(&lock)? {
        return Ok(0);
    }
    // Hold Cargo's own profile lock through the scan and deletion. A busy
    // build wins and the next development command can try again.
    let guard = File::options().read(true).write(true).open(lock)?;
    match guard.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            if mode != Mode::Daily {
                eprintln!("prune: skipping busy {}", profile.display());
            }
            return Ok(0);
        }
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let result = prune_locked(profile, mode, now);
    // A process forked during the scan can briefly hold another descriptor.
    // Dropping ours alone would leave the next prune seeing a busy profile.
    guard.unlock()?;
    result
}

fn prune_locked(profile: &Path, mode: Mode, now: SystemTime) -> io::Result<usize> {
    let stamp = profile.join(".deck-pruned");
    if mode == Mode::Daily
        && regular(&stamp)?
        && now
            .duration_since(stamp.metadata()?.modified()?)
            .is_ok_and(|age| age < DAY)
    {
        return Ok(0);
    }
    let mut groups = Groups::new();
    builds(&profile.join("build"), &mut groups)?;
    incremental(&profile.join("incremental"), &mut groups)?;
    let mut count = 0;
    for mut group in groups.into_values() {
        group.sort_unstable();
        group.pop();
        for (modified, path) in group {
            if now
                .duration_since(modified)
                .is_ok_and(|age| age >= RETENTION)
            {
                if mode == Mode::Preview {
                    println!("{}", path.display());
                } else {
                    fs::remove_dir_all(path)?;
                }
                count += 1;
            }
        }
    }
    if mode != Mode::Preview {
        tempfile::NamedTempFile::new_in(profile)?.persist(stamp)?;
    }
    Ok(count)
}

type Groups = BTreeMap<String, Vec<(SystemTime, PathBuf)>>;

fn builds(root: &Path, groups: &mut Groups) -> io::Result<()> {
    if !directory(root)? {
        return Ok(());
    }
    for package in CRATES {
        let parent = root.join(package);
        if !directory(&parent)? {
            continue;
        }
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            let name = entry.file_name();
            let path = entry.path();
            if name.len() != 16
                || !name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
                || !directory(&path)?
            {
                continue;
            }
            if let Some(key) = variant(&path.join("fingerprint"))?
                && let Some(kind) = output_kind(&path.join("out"))?
                && let Some(modified) = newest(&path)?
            {
                groups
                    .entry(format!("{package}/{kind}/{key}"))
                    .or_default()
                    .push((modified, path));
            }
        }
    }
    Ok(())
}

// A fingerprint and metadata can outlive a removed binary or library.
// Keep metadata-only builds separate so they cannot displace either.
fn output_kind(folder: &Path) -> io::Result<Option<&'static str>> {
    if !directory(folder)? {
        return Ok(None);
    }
    let mut kind = None;
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let info = entry.metadata()?;
        if !info.is_file() {
            continue;
        }
        let path = entry.path();
        let extension = path.extension().unwrap_or_default();
        if extension == "rmeta" {
            kind = Some("metadata");
        } else if (extension == "rlib" || extension == std::env::consts::EXE_EXTENSION)
            && info.len() > 0
        {
            return Ok(Some("compiled"));
        }
    }
    Ok(kind)
}

// Group successful builds by target, profile and features. Differing
// dependency fingerprints within a group account for redundant copies.
fn variant(folder: &Path) -> io::Result<Option<String>> {
    if !directory(folder)? {
        return Ok(None);
    }
    for entry in fs::read_dir(folder)? {
        let file = entry?.path();
        if file.extension().is_none_or(|e| e != "json") || !regular(&file)? {
            continue;
        }
        let Some(role) = file.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if !["lib-", "bin-", "test-", "example-"]
            .iter()
            .any(|prefix| role.starts_with(prefix))
            || !regular(&folder.join(role))?
            || folder.join(role).metadata()?.len() != 16
        {
            continue;
        }
        let Ok(data) = serde_json::from_slice::<serde_json::Value>(&fs::read(&file)?) else {
            continue;
        };
        if let (Some(target), Some(profile), Some(features)) = (
            data["target"].as_u64(),
            data["profile"].as_u64(),
            data["features"].as_str(),
        ) {
            return Ok(Some(format!("{role}/{target}/{profile}/{features}")));
        }
    }
    Ok(None)
}

fn incremental(root: &Path, groups: &mut Groups) -> io::Result<()> {
    if !directory(root)? {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((package, hash)) = name.to_str().and_then(|s| s.split_once('-')) else {
            continue;
        };
        if hash.len() != 13
            || !hash.bytes().all(|b| b.is_ascii_alphanumeric())
            || !CRATES.contains(&package.replace('_', "-").as_str())
        {
            continue;
        }
        let path = entry.path();
        if directory(&path)?
            && has_session(&path)?
            && let Some(modified) = newest(&path)?
        {
            groups
                .entry(package.to_owned())
                .or_default()
                .push((modified, path));
        }
    }
    Ok(())
}

fn has_session(folder: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        let Some((session, _)) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.rsplit_once('-'))
        else {
            continue;
        };
        if session.starts_with("s-")
            && directory(&path)?
            && regular(&path.join("dep-graph.bin"))?
            && regular(&folder.join(format!("{session}.lock")))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

// Directory times alone miss in-place writes. A symlink or special file
// anywhere in the tree disqualifies the entire candidate.
fn newest(path: &Path) -> io::Result<Option<SystemTime>> {
    let mut time = path.metadata()?.modified()?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let info = entry.metadata()?;
        let modified = if info.is_file() {
            info.modified()?
        } else if info.is_dir() && directory(&entry.path())? {
            let Some(time) = newest(&entry.path())? else {
                return Ok(None);
            };
            time
        } else {
            return Ok(None);
        };
        time = time.max(modified);
    }
    Ok(Some(time))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BINARY: &str = if cfg!(windows) {
        "out/deck_client.exe"
    } else {
        "out/deck_client"
    };

    fn cache() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(
            target.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        File::create(target.join("debug/.cargo-build-lock")).unwrap();
        root
    }

    fn build(root: &Path, id: u64, features: &str) -> PathBuf {
        let path = root.join(format!("target/debug/build/deck-client/{id:016x}"));
        fs::create_dir_all(path.join("out")).unwrap();
        let folder = path.join("fingerprint");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("bin-deck-client"), "0123456789abcdef").unwrap();
        fs::write(
            folder.join("bin-deck-client.json"),
            serde_json::json!({
                "features":features, "profile": 3, "target": 7
            })
            .to_string(),
        )
        .unwrap();
        fs::write(path.join(BINARY), b"binary").unwrap();
        path
    }

    fn touch(path: &Path, time: SystemTime) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    #[test]
    fn preview_and_manual_keep_recent_and_last_build_of_each_variant() {
        let root = cache();
        let root = root.path();
        let old = build(root, 1, "[]");
        let rare = build(root, 2, "[test-support]");
        let recent = build(root, 3, "[]");
        let last = build(root, 4, "[]");
        let future = SystemTime::now() + DAY * 5;
        touch(&recent.join(BINARY), future - DAY);
        touch(&last.join(BINARY), future);
        assert_eq!(prune(root, Mode::Preview, future).unwrap(), 1);
        assert!(old.exists());
        assert!(!root.join("target/debug/.deck-pruned").exists());
        assert_eq!(prune(root, Mode::Manual, future).unwrap(), 1);
        assert!(!old.exists());
        assert!(rare.exists() && recent.exists() && last.exists());
        assert_eq!(prune(root, Mode::Manual, future + DAY * 3).unwrap(), 1);
        assert!(!recent.exists() && last.exists());
    }

    #[test]
    fn busy_cargo_is_never_blocked_or_stamped_and_daily_runs_once() {
        let root = cache();
        let root = root.path();
        let profile = root.join("target/debug");
        let lock = File::options()
            .read(true)
            .write(true)
            .open(profile.join(".cargo-build-lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let now = SystemTime::now();
        let stamp = profile.join(".deck-pruned");
        assert_eq!(prune(root, Mode::Daily, now).unwrap(), 0);
        assert!(!stamp.exists());
        // A concurrent test can fork while the lock is held. Release it
        // explicitly even if the child still holds a copy of the descriptor.
        lock.unlock().unwrap();
        drop(lock);
        prune(root, Mode::Daily, now).unwrap();
        let marked = stamp.metadata().unwrap().modified().unwrap();
        let incremental = profile.join("incremental");
        let old = incremental.join("deck_client-abcdef1234567");
        let new = incremental.join("deck_client-fghijk1234567");
        let other = incremental.join("personal-abcdef1234567");
        let unrelated = incremental.join("deck_client-unrelated1234");
        fs::create_dir_all(&unrelated).unwrap();
        File::create(unrelated.join("Cargo.lock")).unwrap();
        for path in [&old, &new, &other] {
            let session = path.join("s-hp8bcizx4p-1sdbdm2-alyq2ajbzzd8chd530d0raoxd");
            fs::create_dir_all(&session).unwrap();
            File::create(session.join("dep-graph.bin")).unwrap();
            File::create(path.join("s-hp8bcizx4p-1sdbdm2.lock")).unwrap();
        }
        touch(&new.join("s-hp8bcizx4p-1sdbdm2.lock"), marked + DAY * 2);
        assert_eq!(prune(root, Mode::Daily, marked + DAY / 2).unwrap(), 0);
        assert_eq!(stamp.metadata().unwrap().modified().unwrap(), marked);
        assert_eq!(prune(root, Mode::Daily, marked + DAY * 3).unwrap(), 1);
        assert!(!old.exists() && new.exists() && other.exists() && unrelated.exists());
    }

    #[test]
    fn keep_the_last_compiled_output_even_if_a_newer_build_lost_its_binary() {
        let root = cache();
        let root = root.path();
        let old = build(root, 1, "[]");
        let broken = build(root, 2, "[]");
        fs::remove_file(broken.join(BINARY)).unwrap();
        File::create(broken.join("out/deck_client.d")).unwrap();
        File::create(broken.join("out/libdeck_client.rmeta")).unwrap();
        let future = SystemTime::now() + DAY * 3;
        assert_eq!(prune(root, Mode::Manual, future).unwrap(), 0);
        assert!(old.exists());
    }

    #[test]
    fn builds_with_distinct_target_fingerprints_are_not_duplicates() {
        let root = cache();
        let root = root.path();
        let old = build(root, 1, "[]");
        let new = build(root, 2, "[]");
        fs::write(
            new.join("fingerprint/bin-deck-client.json"),
            r#"{"features":"[]","profile":3,"target":8}"#,
        )
        .unwrap();
        assert_eq!(
            prune(root, Mode::Manual, SystemTime::now() + DAY * 3).unwrap(),
            0
        );
        assert!(old.exists());
    }

    #[test]
    fn unknown_fingerprints_and_untagged_targets_stay_untouched() {
        let root = cache();
        let root = root.path();
        let old = build(root, 1, "[]");
        build(root, 2, "[]");
        let future = SystemTime::now() + DAY * 3;
        fs::remove_file(root.join("target/CACHEDIR.TAG")).unwrap();
        assert_eq!(prune(root, Mode::Manual, future).unwrap(), 0);
        assert!(old.exists());
        fs::write(
            root.join("target/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(old.join("fingerprint/bin-deck-client.json"), "incomplete").unwrap();
        assert_eq!(prune(root, Mode::Manual, future).unwrap(), 0);
        assert!(old.exists());
    }

    #[cfg(unix)]
    #[test]
    fn links_in_a_candidate_or_in_its_ancestors_are_never_followed() {
        use std::os::unix::fs::symlink;
        let root = cache();
        let root = root.path();
        let old = build(root, 1, "[]");
        build(root, 2, "[]");
        symlink(root, old.join("out/loop")).unwrap();
        let future = SystemTime::now() + DAY * 3;
        assert_eq!(prune(root, Mode::Manual, future).unwrap(), 0);
        assert!(old.exists());
        fs::remove_file(old.join("out/loop")).unwrap();
        let original = root.join("target/debug/build");
        let relocated = root.join("other");
        fs::rename(&original, &relocated).unwrap();
        symlink(&relocated, &original).unwrap();
        assert_eq!(prune(root, Mode::Manual, future).unwrap(), 0);
        assert!(old.exists());
    }
}

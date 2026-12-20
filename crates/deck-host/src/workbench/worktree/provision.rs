//! Machine-local inputs for a private clone. A fork or incoming commit
//! cannot choose its own source paths or supply the files over the wire.
use super::{Checkout, Registry, git_command, jobs, projects, transfer};
use crate::workbench::actions;
use anyhow::{Context as _, ensure};
use cap_fs_ext::DirExt as _;
use cap_std::fs::{Dir, OpenOptions};
use std::{
    collections::BTreeSet,
    io::{ErrorKind, Seek as _, Write as _},
    path::Path,
    sync::atomic::AtomicBool,
};

/// Check the index as well as ignore patterns. In particular, do not use
/// --no-index, which would also accept a tracked file matching a pattern.
fn ignored(root: &Path, paths: &[String], folded: &BTreeSet<String>) -> anyhow::Result<()> {
    let mut input = tempfile::tempfile()?;
    for path in paths {
        input.write_all(path.as_bytes())?;
        input.write_all(&[0])?;
    }
    input.rewind()?;
    let output = jobs::capture_with_input(
        git_command(root).args(["check-ignore", "--stdin", "-z"]),
        10,
        &AtomicBool::new(false),
        input.into(),
    )
    .with_context(|| {
        format!(
            "expected Git-ignored worktree files in {}: {}",
            root.display(),
            paths.join(", ")
        )
    })?;
    let matches = transfer::names(&output)?;
    for path in paths {
        ensure!(
            matches.contains(path),
            "{path} must be Git-ignored in {}",
            root.display()
        );
    }
    // check-ignore compares the index byte for byte, even on a
    // case-insensitive disk. Git's icase pathspecs also miss non-ASCII
    // aliases. Compare the index names before publishing a missing file.
    let index = projects::git(root, &["ls-files", "--cached", "-z"])?;
    for entry in index.split(|byte| *byte == 0) {
        if let Ok(name) = std::str::from_utf8(entry) {
            ensure!(
                !folded.contains(&name.to_lowercase()),
                "worktree file conflicts with tracked {name} in {}",
                root.display()
            );
        }
    }
    Ok(())
}

fn present(root: &Dir, path: &str) -> anyhow::Result<bool> {
    let Some(parent) = transfer::provision_parent(root, path, false)? else {
        return Ok(false);
    };
    match parent.symlink_metadata(transfer::leaf(path)) {
        Ok(meta) => {
            ensure!(meta.is_file(), "expected a regular file at {path}");
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

// Stage in the task's private Git directory so even an interrupted write
// cannot leave a secret under a name visible to git add. Link only this
// new copy into place, never the primary's file. A racing creator wins.
fn publish(staging: &Dir, root: &Dir, path: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = transfer::provision_parent(root, path, true)?.context("missing destination")?;
    let temp = crate::files::staging_name();
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = staging.open_with(&temp, &options)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        staging.hard_link(&temp, &parent, transfer::leaf(path))
    })();
    staging
        .remove_file(&temp)
        .context("removing staged worktree file")?;
    Ok(result?)
}

/// Validate every required input before writing any files. A retry after
/// an I/O failure only fills gaps, preserving a task's local changes.
pub(super) fn install(registry: &Registry, task: &Checkout) -> anyhow::Result<(usize, usize)> {
    let (name, _) = task.project.task().context("select a secondary worktree")?;
    let primary = registry
        .projects
        .iter()
        .find(|c| c.project.name == name)
        .context("primary project is not registered on this machine")?;
    projects::verify(primary)?;
    let paths = actions::worktree_files(Path::new(&primary.path))
        .context("reading the local primary's .deck")?;
    if paths.is_empty() {
        return Ok((0, 0));
    }
    ensure!(paths.len() <= 32, "at most 32 worktree files per machine");
    let source = transfer::root(primary)?;
    let destination = transfer::root(task)?;
    let mut seen = BTreeSet::new();
    let mut missing = Vec::new();
    for path in &paths {
        ensure!(
            !path.contains(['*', '?', '[', ']']) && seen.insert(path.to_lowercase()),
            "expected unique literal worktree paths: {path:?}"
        );
        // A nested ignore file can undo another file's preflight check.
        ensure!(
            !transfer::leaf(path).eq_ignore_ascii_case(".gitignore"),
            "cannot provision Git ignore rules: {path}"
        );
        if !present(&destination, path).with_context(|| format!("checking worktree file {path}"))? {
            missing.push(path);
        }
    }
    ignored(Path::new(&primary.path), &paths, &seen)?;
    ignored(Path::new(&task.path), &paths, &seen)?;
    let mut copies = Vec::new();
    for path in missing {
        let parent = transfer::provision_parent(&source, path, false)?
            .with_context(|| format!("missing primary directory for {path}"))?;
        let (bytes, _) = transfer::read_leaf(&parent, path, 1 << 20)?.with_context(|| {
            format!("missing required worktree file {path} in the local primary")
        })?;
        copies.push((path, bytes));
    }
    let staging = destination.open_dir_nofollow(".git")?;
    for (path, bytes) in &copies {
        publish(&staging, &destination, path, bytes)
            .with_context(|| format!("provisioning {path} without overwriting"))?;
    }
    Ok((copies.len(), paths.len() - copies.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workbench::projects::git;
    use deck_protocol::control::Project;
    use std::fs;

    fn checkout(folder: &Path, name: &str) -> Checkout {
        fs::create_dir(folder).unwrap();
        git(folder, &["init", "-q"]).unwrap();
        fs::write(folder.join(".gitignore"), ".env.local\n*.key\n").unwrap();
        Checkout {
            path: projects::folder(folder).unwrap(),
            project: Project {
                name: name.into(),
                id: uuid::Uuid::new_v4().to_string(),
                remote: None,
                worktree: uuid::Uuid::new_v4().to_string(),
            },
        }
    }

    #[test]
    fn provisioning_preflights_ignored_files_and_preserves_local_edits() {
        let temp = tempfile::tempdir().unwrap();
        let primary = temp.path().join("main");
        let task = temp.path().join("task");
        let registry = Registry {
            projects: vec![checkout(&primary, "demo")],
            ..Registry::default()
        };
        let item = checkout(&task, "demo/experiment");
        let provision = || install(&registry, &item);
        let config = primary.join(".deck");
        fs::write(&config, format!(
            "version=1\n[worktree]\ncopy=['.env.local']\n[worktree.{}]\ncopy=['private/test.key']",
            std::env::consts::OS
        )).unwrap();
        fs::write(primary.join(".env.local"), "primary").unwrap();
        fs::create_dir(primary.join("private")).unwrap();
        let key = primary.join("private/test.key");
        assert!(provision().unwrap_err().to_string().contains("test.key"));
        assert!(!task.join(".env.local").exists());
        fs::write(&key, [0, 255]).unwrap();
        fs::write(task.join(".gitignore"), ".env.local\n").unwrap();
        assert!(provision().is_err());
        assert!(!task.join(".env.local").exists());
        fs::write(task.join(".gitignore"), ".env.local\n*.key\n").unwrap();
        git(&primary, &["add", "-f", "private/test.key"]).unwrap();
        assert!(provision().is_err());
        git(&primary, &["rm", "--cached", "private/test.key"]).unwrap();
        // check-ignore accepts the other spelling even on Windows. Filling
        // this gap would put private bytes in a tracked file there.
        let tracked = task.join(".ENV.LOCAL");
        fs::write(&tracked, "tracked").unwrap();
        git(&task, &["add", "-f", ".ENV.LOCAL"]).unwrap();
        fs::remove_file(&tracked).unwrap();
        assert!(provision().is_err());
        assert!(!task.join(".env.local").exists());
        git(&task, &["rm", "--cached", "-f", ".ENV.LOCAL"]).unwrap();
        assert_eq!(provision().unwrap(), (2, 0));
        let copy = task.join("private/test.key");
        assert_eq!(fs::read(&copy).unwrap(), [0, 255]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(fs::metadata(&copy).unwrap().permissions().mode() & 0o077, 0);
        }
        fs::write(&copy, "custom").unwrap();
        assert_eq!(provision().unwrap(), (0, 2));
        assert_eq!(fs::read(&key).unwrap(), [0, 255]);
        assert_eq!(fs::read(&copy).unwrap(), b"custom");
        let root = transfer::root(&item).unwrap();
        let staging = root.open_dir_nofollow(".git").unwrap();
        assert!(publish(&staging, &root, "private/test.key", b"race").is_err());
        assert_eq!(fs::read(&copy).unwrap(), b"custom");
        for path in [
            "../secret",
            ".git/config",
            "/tmp/x",
            "C:/x",
            "*.key",
            "private/../x",
        ] {
            fs::write(&config, format!("version=1\n[worktree]\ncopy=['{path}']")).unwrap();
            assert!(provision().is_err(), "{path}");
        }
    }

    #[test]
    fn provisioning_cannot_change_what_git_ignores() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("main");
        let target = temp.path().join("task");
        let registry = Registry {
            projects: vec![checkout(&source, "demo")],
            ..Registry::default()
        };
        let task = checkout(&target, "demo/task");
        fs::write(
            source.join(".deck"),
            "version=1\n[worktree]\ncopy=['config/x.key','config/.gitignore']",
        )
        .unwrap();
        fs::write(source.join(".gitignore"), "config/\n").unwrap();
        fs::create_dir(source.join("config")).unwrap();
        fs::write(source.join("config/x.key"), "local").unwrap();
        fs::write(source.join("config/.gitignore"), "!x.key\n").unwrap();
        fs::write(target.join(".gitignore"), "*.key\nconfig/.gitignore\n").unwrap();
        assert!(install(&registry, &task).is_err());
        assert!(!target.join("config").exists());
    }

    #[cfg(unix)]
    #[test]
    fn provisioning_refuses_links_on_either_side() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("main");
        let target = temp.path().join("task");
        let registry = Registry {
            projects: vec![checkout(&source, "demo")],
            ..Registry::default()
        };
        let task = checkout(&target, "demo/task");
        fs::write(
            source.join(".deck"),
            "version=1\n[worktree]\ncopy=['config/x.key']",
        )
        .unwrap();
        fs::create_dir(source.join("config")).unwrap();
        let key = source.join("config/x.key");
        let outside = temp.path().join("x.key");
        fs::write(&outside, "untouched").unwrap();
        symlink(&outside, &key).unwrap();
        assert!(install(&registry, &task).is_err());
        fs::remove_file(&key).unwrap();
        fs::write(&key, "local").unwrap();
        symlink(temp.path(), target.join("config")).unwrap();
        assert!(install(&registry, &task).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"untouched");
    }
}

//! A project's identity travels. Only this host resolves a checkout path.
use std::path::{Path, PathBuf};
use std::process::Command;

use super::jobs::capture;
use anyhow::{Context as _, ensure};
use deck_protocol::control::{Checkout, Project, valid_name};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Registry {
    pub source: Option<String>,
    pub projects: Vec<Checkout>,
    #[serde(default)]
    pub archived: Vec<Checkout>,
    // An ordinary archive must never become a source of build artifacts.
    // Only unpublished spares with a successful preparation can be claimed.
    #[serde(default)]
    pub preparations: std::collections::BTreeMap<String, (String, String)>,
}

// A single .deck file defines actions. The directory form also supports
// an independent dictionary, with actions in .deck/actions.toml.
pub(super) fn deck_directory(root: &cap_std::fs::Dir) -> anyhow::Result<bool> {
    match root.symlink_metadata(".deck") {
        Ok(meta) => {
            ensure!(
                meta.is_file() || meta.is_dir(),
                "invalid .deck file or directory"
            );
            Ok(meta.is_dir())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn folder(path: &Path) -> anyhow::Result<String> {
    ensure!(path.is_absolute(), "provide an absolute directory");
    let real = path
        .canonicalize()
        .with_context(|| format!("locating {}", path.display()))?;
    ensure!(
        real.parent().is_some() && real.is_dir(),
        "expected a directory below the filesystem root"
    );
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    ensure!(
        !home
            .and_then(|home| home.canonicalize().ok())
            .is_some_and(|home| home.starts_with(&real)),
        "a home directory or its parent is too broad"
    );
    Ok(real.to_str().context("directory is not UTF-8")?.to_owned())
}

pub(super) fn git_command(path: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
    ] {
        command.env_remove(key);
    }
    command
}
pub(super) fn git(path: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    capture(git_command(path).args(args), 10)
}
pub(super) fn text(path: &Path, args: &[&str]) -> anyhow::Result<String> {
    Ok(String::from_utf8(git(path, args)?)?.trim().to_owned())
}

pub(super) fn remote(value: &str) -> anyhow::Result<String> {
    let value = value.trim_end_matches('/');
    let value = value.strip_suffix(".git").unwrap_or(value);
    let name = if let Some(ssh) = value.strip_prefix("git@") {
        ssh.replacen(':', "/", 1)
    } else {
        value
            .strip_prefix("https://")
            .or_else(|| value.strip_prefix("ssh://git@"))
            .unwrap_or(value)
            .to_owned()
    };
    ensure!(
        name.split('/').count() >= 2 && name.split('/').all(valid_name),
        "expected a credential-free Git remote (host/owner/project)"
    );
    Ok(name)
}

pub(super) fn verify(checkout: &Checkout) -> anyhow::Result<()> {
    let path = Path::new(&checkout.path);
    ensure!(
        folder(path)? == checkout.path,
        "registered directory moved, register it again"
    );
    if checkout.project.task().is_some() {
        // A gitfile or redirected .git could share the primary's refs.
        let directory = path.join(".git");
        ensure!(
            directory.is_dir()
                && directory.canonicalize()? == directory
                && !directory.join("commondir").try_exists()?
                && text(path, &["config", "--local", "--get", "deck.worktree"])?
                    == checkout.project.id,
            "worktree identity has changed"
        );
    }
    if checkout.project.remote.is_some() || checkout.project.task().is_some() {
        let root = text(path, &["rev-parse", "--show-toplevel"])?;
        ensure!(
            Path::new(&root).canonicalize()? == path,
            "expected a Git working tree root"
        );
    }
    if let Some(expected) = &checkout.project.remote {
        let actual = text(path, &["remote", "get-url", "origin"])?;
        ensure!(
            remote(&actual)? == remote(expected)?,
            "Git origin differs from the registered project"
        );
    }
    Ok(())
}

impl Registry {
    pub(super) fn register(
        &mut self,
        mut project: Project,
        path: Option<String>,
        clone: bool,
        local: bool,
    ) -> anyhow::Result<Checkout> {
        ensure!(
            valid_name(&project.name) && !project.name.eq_ignore_ascii_case("global"),
            "invalid or reserved project name"
        );
        Uuid::parse_str(&project.id).context("invalid project UUID")?;
        Uuid::parse_str(&project.worktree).context("invalid worktree UUID")?;
        let existing = self.projects.iter().find(|p| p.project.id == project.id);
        ensure!(
            !self
                .archived
                .iter()
                .any(|p| p.project.id == project.id || p.project.worktree == project.worktree),
            "worktree is archived"
        );
        ensure!(
            !self.projects.iter().any(|p| p.project.id != project.id
                && (p.project.name.eq_ignore_ascii_case(&project.name)
                    || p.project.worktree == project.worktree)),
            "name or worktree already registered under another UUID"
        );
        if let Some(item) = existing {
            ensure!(
                item.project.task().is_none(),
                "cannot register a worktree as a primary checkout"
            );
            ensure!(
                item.project.worktree == project.worktree,
                "default worktree identity changed"
            );
            ensure!(
                local || item.project == project,
                "only the local machine can change an existing registration"
            );
        }
        let default = path.is_none() && existing.is_none();
        ensure!(local || path.is_none(), "set custom paths locally");
        let directory = if let Some(path) = path {
            PathBuf::from(path)
        } else if let Some(item) = existing {
            PathBuf::from(&item.path)
        } else {
            let source = self
                .source
                .as_deref()
                .context("set this machine's source directory with deck source first")?;
            ensure!(
                folder(Path::new(source))? == source,
                "source directory moved"
            );
            Path::new(source).join(&project.name)
        };
        ensure!(directory.is_absolute(), "provide an absolute checkout path");
        if let Some(url) = &project.remote {
            remote(url)?;
        }
        if clone && !directory.try_exists()? {
            ensure!(default, "clone into the default source directory only");
            let url = project
                .remote
                .as_ref()
                .context("cloning needs a Git remote")?;
            let url = if url.starts_with("git@")
                || url.starts_with("ssh://git@")
                || url.starts_with("https://")
            {
                url.clone()
            } else {
                format!("https://{url}")
            };
            capture(
                git_command(directory.parent().context("no source folder")?).args([
                    "clone",
                    "--",
                    &url,
                    &project.name,
                ]),
                300,
            )?;
        }
        let path = folder(&directory)?;
        if default {
            ensure!(
                Path::new(&path) == directory,
                "default directory cannot be a link"
            );
        }
        ensure!(
            self.source.as_ref() != Some(&path),
            "cannot register the entire source directory"
        );
        ensure!(
            self.projects.iter().all(|p| p.project.id == project.id
                || (!Path::new(&p.path).starts_with(&path)
                    && !Path::new(&path).starts_with(&p.path))),
            "overlapping projects are unsafe"
        );
        if project.remote.is_none() && directory.join(".git").try_exists()? {
            let remotes = text(&directory, &["remote"])?;
            if remotes.lines().any(|s| s == "origin") {
                let url = text(&directory, &["remote", "get-url", "origin"])?;
                remote(&url)?;
                project.remote = Some(url);
            }
        }
        let item = Checkout { project, path };
        if let Some(old) = existing {
            ensure!(
                old == &item
                    || !self.projects.iter().chain(&self.archived).any(|c| c
                        .project
                        .task()
                        .is_some_and(|(base, _)| base == old.project.name)),
                "cannot move or rename a project that owns worktrees"
            );
        }
        ensure!(
            self.archived
                .iter()
                .all(|p| !Path::new(&p.path).starts_with(&item.path)
                    && !Path::new(&item.path).starts_with(&p.path)),
            "overlaps an archived worktree"
        );
        verify(&item)?;
        self.projects.retain(|p| p.project.id != item.project.id);
        self.projects.push(item.clone());
        Ok(item)
    }
}

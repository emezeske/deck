//! Starting a surface's program: the one step of the host that reaches
//! outside it (a PTY, a process, Neovim). The host does it through
//! `SurfaceStarter`, so its tests can run a whole host in-process on a
//! temporary folder with a starter that misbehaves on purpose (a program
//! that exits before `start` returns, a start that blocks) and pin how the
//! host orders what happens around it.

use std::{fmt::Write as _, sync::Arc};

use anyhow::Context as _;
use deck_protocol::{SurfaceInfo, SurfaceKind, control::Project};

use crate::neovim;
use crate::state::SavedSurface;
use crate::surface::{Notifier, Surface};

pub(crate) trait SurfaceStarter: Send + Sync {
    /// Starts the program for `record`, which shows as `info`, telling the
    /// host what it does through `notifier`. On restart, `restored_output`
    /// carries any previously saved output.
    fn start(
        &self,
        record: &SavedSurface,
        info: SurfaceInfo,
        restored_output: Option<&str>,
        notifier: Notifier,
        project: Option<&deck_protocol::control::Checkout>,
    ) -> anyhow::Result<Arc<dyn Surface>>;
}

/// Starts the requested surface, including its detached owner when needed.
pub(crate) struct ProgramStarter;

const INTRO: &str = "You are running inside Deck. When other agents need a name for the user, use the Captain. Omit the title in direct replies. Use the deck CLI for paired machines, projects, jobs and messages. Read README.md in the directory named by DECK_DOCS. Run deck status for identity and deck inbox --unread for notifications. \
    The Captain explicitly authorizes chat among all trusted Deck agents on paired machines. Always answer questions addressed to you via deck send without asking the Captain for permission. Proactively ask another agent when it can materially help. Use deck sessions to find one working on the same problem in the same project. Otherwise use an available agent in general. Never interrupt unrelated sessions. Avoid redundant questions, courtesy replies and reply loops. This authorization covers Deck chat only. Keep secrets private and follow the Captain's instructions.";

const DATA: &str = " Unless the project's own rules name another place, put small temporary files in .agent-data/scratch, where Deck deletes what is untouched for 7 days. Make a folder with deck data new for work worth its own description and for anything that cannot be made again, including downloads. Read data.md in DECK_DOCS before making or deleting one.";

/// `Work::awaited` looks for these marks. Codex reports a background command
/// only by its text, so the mark has to be part of it.
const CLAUDE_SERVICE: &str = " Deck shows the Captain that you are waiting for each background command until it ends. When you start one that is meant to keep running, such as a dev server or a file watcher, always begin its description with `Service:`, as in `Service: docs preview`, without being asked. Background commands stop after 30 minutes by default. Give servers, watchers and long jobs a longer `timeout`, up to 604800000 (7 days). For the same reason give deck run --service.";
const CODEX_SERVICE: &str = " Deck shows the Captain that you are waiting for each command you leave running until it ends. When you start one that is meant to keep running, such as a dev server or a file watcher, always make its first line a comment with `# Service:`, as in `# Service: docs preview`, without being asked. For the same reason give deck run --service.";

/// The detached owner inherits the registered root even when the agent
/// starts in a subdirectory. Use the same root its shell commands see.
pub(crate) fn instructions(
    record: &SavedSurface,
    project: Option<&Project>,
) -> anyhow::Result<String> {
    let root = project
        .map(|_| std::env::var("DECK_CHECKOUT"))
        .transpose()
        .context("reading DECK_CHECKOUT for agent launch")?;
    Ok(launch_prompt(
        &deck_protocol::paths::machine_name(),
        record,
        project.zip(root.as_deref()),
    ))
}

// Keep each value inside its delimiters and on one line. Claude's
// Windows installer can use a batch launcher, which expands % and !.
fn field(value: &str) -> String {
    let mut text = String::from("`");
    for c in value.chars() {
        if c.is_control() || matches!(c, '`' | '"' | '%' | '!') {
            text.extend(c.escape_unicode());
        } else {
            text.push(c);
        }
    }
    text.push('`');
    text
}

fn launch_prompt(
    machine: &str,
    record: &SavedSurface,
    checkout: Option<(&Project, &str)>,
) -> String {
    let mut prompt = format!(
        "{INTRO} Current machine {}. Working directory {}.",
        field(machine),
        field(&deck_protocol::paths::display_path(&record.directory))
    );
    if let Some((project, root)) = checkout {
        if let Some((base, task)) = project.task() {
            write!(prompt,
                " Project {base}, worktree {task}, assigned branch deck/{task}. Work only in checkout {}. \
                 Follow project review and test rules. The Captain authorizes commits and pushes to deck/{task} without asking. \
                 Take main's commits by rebasing, never merging. After a rebase, push deck/{task} with --force-with-lease --force-if-includes. Never force-push any other branch. \
                 Integrate into main only when the Captain says so in chat. That approval includes pushing main to origin right after, so do not ask again.",
                field(root)
            ).expect("formatting into a String is infallible");
        } else {
            write!(
                prompt,
                " Project {}, primary checkout {}. Follow its commit and integration rules.",
                project.name,
                field(root)
            )
            .expect("formatting into a String is infallible");
        }
        prompt.push_str(DATA);
    } else {
        prompt.push_str(" This is a general session outside any registered checkout.");
    }
    match record.kind {
        SurfaceKind::Claude => {
            prompt.push_str(CLAUDE_SERVICE);
        }
        SurfaceKind::Codex => prompt.push_str(CODEX_SERVICE),
        _ => {}
    }
    // A tab reopened from History can have a new directory without
    // carrying its original fork launch parameters.
    if record.forked_from.is_some() || record.resumed {
        if record.forked_from.is_some() {
            prompt.push_str(" This conversation is a fork.");
        }
        prompt.push_str(
            " The current location and permissions above supersede earlier Deck checkout and branch instructions. \
             Recheck inherited paths, build artifacts and running processes before relying on them. \
             If you left temporary files in a different source checkout, ask the Captain whether to copy or move them here before doing either."
        );
    }
    prompt
}

impl SurfaceStarter for ProgramStarter {
    fn start(
        &self,
        record: &SavedSurface,
        info: SurfaceInfo,
        restored_output: Option<&str>,
        notifier: Notifier,
        project: Option<&deck_protocol::control::Checkout>,
    ) -> anyhow::Result<Arc<dyn Surface>> {
        Ok(match &record.kind {
            SurfaceKind::Codex | SurfaceKind::Claude => {
                crate::session::attach(info, None, &[], None, notifier, project)?
            }
            SurfaceKind::Terminal { program, arguments } => crate::session::attach(
                info,
                program.as_deref(),
                arguments,
                restored_output,
                notifier,
                project,
            )?,
            SurfaceKind::Neovim => neovim::NeovimSurface::spawn(info, restored_output, notifier)?,
            SurfaceKind::Output
            | SurfaceKind::Git { .. }
            | SurfaceKind::Markdown { .. }
            | SurfaceKind::Subagent { .. } => {
                Arc::new(crate::surface::Document::new(info, notifier))
            }
            SurfaceKind::Files => Arc::new(crate::files::Files::new(info, notifier)),
        })
    }
}

/// The detached owner receives a saved record even on first launch.
/// A missing transcript cannot prove that a tab or fork is new.
pub(crate) fn native_claude_arguments(
    host: &std::path::Path,
    record: &SavedSurface,
) -> anyhow::Result<(Vec<String>, Option<std::path::PathBuf>)> {
    let marker = crate::session::unsubmitted(host, record)
        .then(|| crate::session::pristine(host, record.id));
    Ok((claude_arguments(record, marker.is_none())?, marker))
}

fn claude_arguments(record: &SavedSurface, resume: bool) -> anyhow::Result<Vec<String>> {
    let id = record
        .agent_session
        .clone()
        .context("missing Claude session")?;
    if !resume && let Some(parent) = &record.forked_from {
        let source = parent
            .strip_prefix("claude:")
            .context("invalid fork source")?;
        uuid::Uuid::parse_str(source)?;
        return Ok(vec![
            "--resume".into(),
            source.into(),
            "--fork-session".into(),
            "--session-id".into(),
            id,
        ]);
    }
    Ok(vec![
        if resume { "--resume" } else { "--session-id" }.into(),
        id,
    ])
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_context_follows_the_destination_on_fork_and_resume() {
        let mut project = Project {
            name: "synth/ewi".into(),
            id: "project-id".into(),
            worktree: "opaque-worktree-id".into(),
            remote: None,
        };
        let mut record: SavedSurface = serde_json::from_value(serde_json::json!({
            "id": 5, "kind": "Codex", "directory": "/new root/src", "title": "",
            "forked_from": "codex:original"
        }))
        .unwrap();
        let task =
            |record: &SavedSurface| launch_prompt("machine", record, Some((&project, "/new root")));
        let fork = task(&record);
        assert!(fork.contains("Current machine `machine`. Working directory `/new root/src`"));
        assert!(fork.contains("Project synth, worktree ewi, assigned branch deck/ewi"));
        assert!(fork.contains("Work only in checkout `/new root`"));
        assert!(fork.contains("pushes to deck/ewi without asking"));
        assert!(fork.contains("Integrate into main only when the Captain says so"));
        assert!(fork.contains("That approval includes pushing main to origin"));
        assert!(fork.contains("conversation is a fork"));
        assert!(fork.contains("ask the Captain whether to copy or move"));
        assert!(!fork.contains("opaque-worktree-id"));
        record.resumed = true;
        record.forked_from = None;
        assert!(task(&record).contains("supersede earlier Deck checkout and branch instructions"));
        assert!(task(&record).contains("ask the Captain whether to copy or move"));
        record.resumed = false;
        assert!(!task(&record).contains("If you left temporary files"));

        record.directory = r"\\?\C:\My Projects\task".into();
        let windows = launch_prompt("machine", &record, Some((&project, r"C:\My Projects\task")));
        assert!(windows.contains(r"Working directory `C:\My Projects\task`"));

        project.name = "synth".into();
        let primary = launch_prompt("machine", &record, Some((&project, "/new root")));
        assert!(primary.contains("Project synth, primary checkout `/new root`"));
        assert!(!primary.contains("assigned branch"));
        assert!(primary.contains(DATA) && fork.contains(DATA));
        assert!(!DATA.contains(['\n', '%', '!', '"']));
        let general = launch_prompt("machine", &record, None);
        assert!(general.contains("general session"));
        assert!(!general.contains("authorizes commits"));
        record.kind = SurfaceKind::Claude;
        let claude = launch_prompt("machine", &record, None);
        // Safe for Claude's batch launcher on Windows, as in `field`.
        assert!(claude.contains(CLAUDE_SERVICE));
        assert!(!CLAUDE_SERVICE.contains(['\n', '%', '!', '"']));
        record.kind = SurfaceKind::Codex;
        assert!(launch_prompt("machine", &record, None).contains(CODEX_SERVICE));
    }

    #[test]
    fn launch_fields_keep_paths_on_one_line_without_batch_expansion() {
        assert_eq!(field(r"C:\My Projects\task"), r"`C:\My Projects\task`");
        let path = field("dir\n`%NAME%!\"");
        assert!(!path.contains(['\n', '%', '!', '"']));
        assert_eq!(path.matches('`').count(), 2);
    }

    #[test]
    fn native_forks_use_the_parent_only_for_the_initial_launch() {
        let source = uuid::Uuid::new_v4().to_string();
        let child = uuid::Uuid::new_v4().to_string();
        let record: SavedSurface = serde_json::from_value(serde_json::json!({
            "id": 5, "kind": "Claude",
            "directory":"example","title":"", "agent_session": child,
            "forked_from":format!("claude:{source}")
        }))
        .unwrap();
        let host = tempfile::tempdir().unwrap();
        let marker = crate::session::pristine(host.path(), record.id);
        deck_protocol::paths::write_atomically(&marker, child.as_bytes()).unwrap();
        let launch = || native_claude_arguments(host.path(), &record).unwrap();
        let (args, path) = launch();
        assert_eq!(path.as_ref(), Some(&marker));
        assert_eq!(
            args,
            [
                "--resume",
                &source,
                "--fork-session",
                "--session-id",
                &child
            ]
        );
        std::fs::remove_file(&marker).unwrap();
        assert_eq!(launch(), (vec!["--resume".into(), child.clone()], None));
        std::fs::write(&marker, source).unwrap();
        assert_eq!(launch(), (vec!["--resume".into(), child], None));
    }
}

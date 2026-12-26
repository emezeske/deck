//! Private stdio only. Keep blocking pipe I/O off both the session socket
//! and the driver lock. Bound the JSON record, queued bytes and RPC waits.
use super::runtime::{Input, Threads};
use anyhow::{Context as _, ensure};
use deck_protocol::{SurfaceInfo, control::Project, paths};
use serde_json::Value;
use std::{
    io::{BufRead as _, BufReader, Read as _, Write as _},
    process::{Command, Stdio},
    sync::mpsc::{self, SyncSender},
    time::{Duration, Instant},
};

#[cfg(windows)]
use crate::platform::Job as Process;
#[cfg(unix)]
use command_group::{CommandGroup as _, GroupChild as Process};

pub(super) struct Child(Process);

impl Drop for Child {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            tracing::error!(%error,"stopping agent");
        }
    }
}

impl Child {
    fn stop(&mut self) -> anyhow::Result<()> {
        let until = Instant::now() + Duration::from_secs(2);
        if self.0.try_wait()?.is_none() {
            self.0.kill()?;
            while self.0.try_wait()?.is_none() {
                ensure!(Instant::now() < until, "agent process failed to exit");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(())
    }
}

pub(super) fn spawn(
    info: &SurfaceInfo,
    project: Option<&Project>,
    executable: &str,
    flags: &[String],
    events: SyncSender<Input>,
    threads: &mut Threads,
) -> anyhow::Result<(Child, SyncSender<Value>)> {
    let mut command = command(executable)?;
    command
        .args(flags)
        .current_dir(&info.directory)
        .env("DECK_SESSION_ID", info.id.0.to_string());
    if let Some(project) = project {
        command
            .env("DECK_PROJECT", &project.id)
            .env("DECK_WORKTREE", &project.worktree);
    }
    start(command, events, threads)
}

pub(super) fn command(executable: &str) -> anyhow::Result<Command> {
    let (program, arguments) = crate::terminal::resolve_program(executable);
    let (path, state) = crate::workbench::environment()?;
    let mut command = Command::new(program);
    command
        .args(arguments)
        .env("PATH", path)
        .env("DECK_DOCS", state.join("docs"))
        .env("DECK_STATE_DIR", state)
        .env("DECK_MACHINE", paths::machine_name())
        .env_remove("DECK_SESSION_ID")
        .env_remove("DECK_PROJECT")
        .env_remove("DECK_WORKTREE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if executable == "claude" {
        prepare_claude(&mut command);
    }
    Ok(command)
}

/// Undoes what running without a terminal changes for a session that a
/// person is using.
fn prepare_claude(command: &mut Command) {
    command
        // Bare mode is to become a default (see `claude::open`). There is no
        // flag against it, so at least decline it where one asks for it.
        .env("CLAUDE_CODE_SIMPLE", "0")
        // Artifacts are off without this.
        .env("CLAUDE_CODE_ARTIFACT", "1")
        // The browser would open on this machine, not the viewer's. The
        // reply links the page.
        .env("CLAUDE_CODE_ARTIFACT_AUTO_OPEN", "0")
        // A terminal puts no limit on background commands. Without one they
        // stop after 30 minutes unless Claude asks for more, up to this: a
        // week. The default stays, since it also ends commands that hang.
        .env("BASH_MAX_TIMEOUT_MS", "604800000")
        // A terminal asks before using a key found in the environment.
        // Without one Claude just uses it, billing the API, not the plan.
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN");
}

pub(super) fn start(
    mut command: Command,
    events: SyncSender<Input>,
    threads: &mut Threads,
) -> anyhow::Result<(Child, SyncSender<Value>)> {
    #[cfg(windows)]
    let mut child = Child(Process::spawn(&mut command).context("starting agent")?);
    #[cfg(unix)]
    let mut child = Child(command.group_spawn().context("starting agent")?);
    #[cfg(windows)]
    let (input, output) = child.0.pipes();
    #[cfg(unix)]
    let (input, output) = {
        let process = child.0.inner();
        (&mut process.stdin, &mut process.stdout)
    };
    let mut input = input.take().context("agent stdin")?;
    let mut output = BufReader::new(output.take().context("agent stdout")?);
    let (send, receive) = mpsc::sync_channel::<Value>(16);
    let errors = events.clone();
    let writer = std::thread::Builder::new()
        .name("agent-write".into())
        .spawn(move || {
            for message in receive {
                if let Err(error) = writeln!(input, "{message}").and_then(|()| input.flush()) {
                    let _closed = errors.send(Input::Failure(error.to_string())).is_err();
                    break;
                }
            }
        })?;
    threads.0.push(writer);
    let reader = std::thread::Builder::new()
        .name("agent-read".into())
        .spawn(move || {
            loop {
                let next = read(&mut output);
                let failed = next.is_err();
                let input = match next {
                    Ok(value) => Input::Record(value),
                    Err(error) => Input::Failure(error.to_string()),
                };
                if events.send(input).is_err() || failed {
                    break;
                }
            }
        })?;
    threads.0.push(reader);
    Ok((child, send))
}

fn read(reader: &mut impl std::io::BufRead) -> anyhow::Result<Value> {
    let mut line = Vec::new();
    reader.take(16 * 1024 * 1024).read_until(b'\n', &mut line)?;
    ensure!(!line.is_empty(), "agent disconnected");
    ensure!(
        line.last() == Some(&b'\n'),
        "agent record incomplete or above 16 MiB"
    );
    Ok(serde_json::from_slice(&line)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_partial_records_even_if_valid_json() {
        assert!(read(&mut &b"{}"[..]).is_err());
        assert!(read(&mut &b"{}\n"[..]).is_ok());
    }

    #[test]
    fn claude_runs_as_attended_and_never_bills_a_stray_key() {
        let mut command = Command::new("claude");
        command.env("ANTHROPIC_API_KEY", "stray");
        prepare_claude(&mut command);
        let set = |name: &str| {
            let mut variables = command.get_envs();
            variables.find(|(key, _)| *key == name).unwrap().1
        };
        assert_eq!(set("CLAUDE_CODE_SIMPLE").unwrap(), "0");
        assert_eq!(set("CLAUDE_CODE_ARTIFACT").unwrap(), "1");
        assert_eq!(set("CLAUDE_CODE_ARTIFACT_AUTO_OPEN").unwrap(), "0");
        assert_eq!(set("BASH_MAX_TIMEOUT_MS").unwrap(), "604800000");
        // Present without a value: removed even if the host has it.
        assert!(set("ANTHROPIC_API_KEY").is_none());
        assert!(set("ANTHROPIC_AUTH_TOKEN").is_none());
    }
}

//! Private stdio only. Keep blocking pipe I/O off both the session socket
//! and the driver lock. Bound the JSON record, queued bytes and RPC waits.
use super::Input;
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
            tracing::error!(%error,"stopping Codex app-server");
        }
    }
}

impl Child {
    fn stop(&mut self) -> anyhow::Result<()> {
        let until = Instant::now() + Duration::from_secs(2);
        if self.0.try_wait()?.is_none() {
            self.0.kill()?;
            while self.0.try_wait()?.is_none() {
                ensure!(Instant::now() < until, "Codex process failed to exit");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(())
    }
}

pub(super) fn spawn(
    info: &SurfaceInfo,
    project: Option<&Project>,
    events: SyncSender<Input>,
    threads: &mut super::Threads,
) -> anyhow::Result<(Child, SyncSender<Value>)> {
    let (program, arguments) = crate::terminal::resolve_program("codex");
    let (path, state) = crate::workbench::environment()?;
    let mut command = Command::new(program);
    command
        .args(arguments)
        .arg("app-server")
        .current_dir(&info.directory)
        .env("PATH", path)
        .env("DECK_DOCS", state.join("docs"))
        .env("DECK_STATE_DIR", state)
        .env("DECK_MACHINE", paths::machine_name())
        .env("DECK_SESSION_ID", info.id.0.to_string())
        .env_remove("DECK_PROJECT")
        .env_remove("DECK_WORKTREE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(project) = project {
        command
            .env("DECK_PROJECT", &project.id)
            .env("DECK_WORKTREE", &project.worktree);
    }
    #[cfg(windows)]
    let mut child = Child(Process::spawn(&mut command).context("starting Codex")?);
    #[cfg(unix)]
    let mut child = Child(command.group_spawn().context("starting Codex")?);
    #[cfg(windows)]
    let (input, output) = child.0.pipes();
    #[cfg(unix)]
    let (input, output) = {
        let process = child.0.inner();
        (&mut process.stdin, &mut process.stdout)
    };
    let mut input = input.take().context("Codex stdin")?;
    let mut output = BufReader::new(output.take().context("Codex stdout")?);
    let (send, receive) = mpsc::sync_channel::<Value>(16);
    let errors = events.clone();
    let writer = std::thread::Builder::new()
        .name("codex-write".into())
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
        .name("codex-read".into())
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
    ensure!(!line.is_empty(), "Codex app-server disconnected");
    ensure!(
        line.last() == Some(&b'\n'),
        "Codex record incomplete or above 16 MiB"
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
}

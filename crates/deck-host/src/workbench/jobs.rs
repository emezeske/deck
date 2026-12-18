//! Jobs are independent of the connection that submitted them. Polling
//! reads bounded slices of one log, including after the host restarts.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
#[cfg(unix)]
use command_group::CommandGroup as _;
use deck_protocol::control::{Checkout, Job, Reply};

use super::{lock, save};
use crate::agents;

pub(super) struct Jobs {
    folder: PathBuf,
    records: Mutex<BTreeMap<String, (Job, Arc<AtomicBool>)>>,
}

impl Jobs {
    pub(super) fn load(folder: &Path) -> anyhow::Result<Arc<Self>> {
        let folder = folder.join("jobs");
        fs::create_dir_all(&folder)?;
        let mut records = BTreeMap::new();
        for item in fs::read_dir(&folder)? {
            let path = item?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let mut job: Job = serde_json::from_slice(&fs::read(&path)?)?;
            ensure!(
                uuid::Uuid::parse_str(&job.id).is_ok()
                    && path == folder.join(format!("{}.json", job.id)),
                "invalid job file"
            );
            if job.state == "running" {
                "interrupted".clone_into(&mut job.state);
                save(&path, &job)?;
            }
            records.insert(job.id.clone(), (job, Arc::default()));
        }
        Ok(Arc::new(Self {
            folder,
            records: Mutex::new(records),
        }))
    }
    pub(super) fn list(&self) -> Vec<Job> {
        let mut jobs: Vec<_> = lock(&self.records)
            .values()
            .map(|(job, _)| job.clone())
            .collect();
        jobs.sort_by_key(|j| j.started);
        jobs
    }
    pub(super) fn cancel(&self, id: &str) -> anyhow::Result<()> {
        let records = lock(&self.records);
        let (job, stop) = records.get(id).context("unknown job")?;
        ensure!(job.state == "running", "job already finished");
        stop.store(true, Ordering::Release);
        Ok(())
    }
    pub(super) fn log(&self, id: &str, offset: u64) -> anyhow::Result<Reply> {
        let job = lock(&self.records)
            .get(id)
            .context("unknown job")?
            .0
            .clone();
        let mut file = File::open(self.folder.join(format!("{id}.log")))?;
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        let count = (&mut file).take(256 * 1024).read_to_end(&mut bytes)?;
        Ok(Reply::Log {
            job,
            bytes,
            more: file.metadata()?.len() > offset.saturating_add(count as u64),
        })
    }
    pub(super) fn start(
        self: &Arc<Self>,
        checkout: &Checkout,
        arguments: &[String],
        seconds: u64,
        execution: Option<super::actions::Execution>,
    ) -> anyhow::Result<Job> {
        let (program, args) = arguments.split_first().context("expected a program")?;
        ensure!(
            (1..=86400).contains(&seconds),
            "timeout must be 1 to 86400 seconds"
        );
        let id = uuid::Uuid::new_v4().to_string();
        let path = self.folder.join(format!("{id}.json"));
        let job = Job {
            invocation: execution.as_ref().map(|e| e.invocation.clone()),
            launched: false,
            finished: None,
            id: id.clone(),
            program: program.clone(),
            project: checkout.project.name.clone(),
            started: agents::now(),
            exit: None,
            state: "running".to_owned(),
        };
        let root = PathBuf::from(&checkout.path);
        let checkout = checkout.clone();
        let prepare_command = move |program: &str, args: &[String]| -> anyhow::Result<Command> {
            let mut command = Command::new(program);
            command
                .args(args)
                .current_dir(dunce::simplified(Path::new(&checkout.path)));
            prepare(&mut command)?;
            command
                .env("DECK_PROJECT", &checkout.project.id)
                .env("DECK_WORKTREE", &checkout.project.worktree);
            Ok(command)
        };
        let mut command = prepare_command(program, args)?;
        let stop = Arc::new(AtomicBool::new(false));
        {
            let mut records = lock(&self.records);
            ensure!(
                records
                    .values()
                    .filter(|(j, _)| j.state == "running")
                    .count()
                    < 32,
                "too many active jobs"
            );
            if let Some(run) = &job.invocation {
                ensure!(
                    !records.values().any(|(j, _)| j.state == "running"
                        && !j.launched
                        && j.invocation
                            .as_ref()
                            .is_some_and(|active| active.project == run.project)),
                    "a project action is already running"
                );
            }
            if let Some(execution) = &execution {
                execution.starting()?;
            }
            let output = File::create_new(self.folder.join(format!("{id}.log")))?;
            command.stdout(output.try_clone()?).stderr(output);
            save(&path, &job)?;
            records.insert(id.clone(), (job.clone(), stop.clone()));
        }
        let jobs = self.clone();
        let mut result = job.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("job-{id}"))
            .spawn(move || {
                let execute = || -> anyhow::Result<ExitStatus> {
                    let timeout = Duration::from_secs(seconds);
                    let status = run(&mut command, timeout, &stop, || {})?;
                    let Some(execution) = execution.filter(|_| status.success()) else {
                        return Ok(status);
                    };
                    let action = &execution.invocation.action;
                    if action.configure {
                        execution.configured(&root, &stop)?;
                    }
                    let Some((program, args)) = action.launch.split_first() else {
                        return Ok(status);
                    };
                    execution.check(&root)?;
                    ensure!(!stop.load(Ordering::Acquire), "cancelled");
                    let mut app = prepare_command(program, args)?;
                    let output = fs::OpenOptions::new()
                        .append(true)
                        .open(jobs.folder.join(format!("{}.log", result.id)))?;
                    app.stdout(output.try_clone()?).stderr(output);
                    run(&mut app, timeout, &stop, || {
                        result.launched = true;
                        lock(&jobs.records)
                            .insert(result.id.clone(), (result.clone(), stop.clone()));
                    })
                };
                match execute() {
                    Ok(status) => {
                        result.exit = status.code();
                        if status.success() {
                            "succeeded"
                        } else {
                            "failed"
                        }
                        .clone_into(&mut result.state);
                    }
                    Err(error) => {
                        if stop.load(Ordering::Acquire) {
                            "cancelled"
                        } else if error.is::<TimedOut>() {
                            "timeout"
                        } else {
                            "failed"
                        }
                        .clone_into(&mut result.state);
                        use std::io::Write as _;
                        let log = jobs.folder.join(format!("{}.log", result.id));
                        if let Err(failure) = fs::OpenOptions::new()
                            .append(true)
                            .open(log)
                            .and_then(|mut file| writeln!(file, "Deck: {error:#}"))
                        {
                            tracing::warn!(%failure,"writing job failure");
                        }
                    }
                }
                result.finished = Some(agents::now());
                if let Err(error) = save(&path, &result) {
                    tracing::error!(%error,"saving job result");
                }
                lock(&jobs.records).insert(result.id.clone(), (result, stop));
            });
        if let Err(error) = spawned {
            lock(&self.records).remove(&id);
            fs::remove_file(self.folder.join(format!("{id}.json")))?;
            fs::remove_file(self.folder.join(format!("{id}.log")))?;
            return Err(error).context("starting job worker");
        }
        Ok(job)
    }
}

fn prepare(command: &mut Command) -> anyhow::Result<()> {
    command.stdin(Stdio::null());
    let (path, state) = super::environment()?;
    command
        .env("PATH", path)
        .env("DECK_DOCS", state.join("docs"))
        .env("DECK_STATE_DIR", state)
        .env_remove("DECK_SESSION_ID");
    Ok(())
}

#[derive(Debug)]
struct TimedOut;
impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("process exceeded its time limit")
    }
}
impl std::error::Error for TimedOut {}

fn run(
    command: &mut Command,
    timeout: Duration,
    stop: &AtomicBool,
    started: impl FnOnce(),
) -> anyhow::Result<ExitStatus> {
    ensure!(!stop.load(Ordering::Acquire), "cancelled");
    #[cfg(windows)]
    let mut child = crate::platform::Job::spawn(command).context("starting job")?;
    #[cfg(unix)]
    let mut child = command.group_spawn().context("starting process group")?;
    started();
    let deadline = Instant::now() + timeout;
    // Most Git commands finish well before the normal cancellation interval.
    #[cfg(unix)]
    let mut poll = Duration::from_millis(2);
    let failure = loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Err(error) => break anyhow::Error::new(error),
            Ok(None) => {}
        }
        if stop.load(Ordering::Acquire) {
            break anyhow::anyhow!("cancelled");
        }
        if Instant::now() >= deadline {
            break anyhow::Error::new(TimedOut);
        }
        #[cfg(windows)]
        if let Err(error) = child.wait_interval() {
            break anyhow::Error::new(error).context("waiting for the job process");
        }
        #[cfg(unix)]
        {
            std::thread::sleep(poll);
            poll = (poll * 2).min(Duration::from_millis(20));
        }
    };
    if let Err(error) = child.kill() {
        tracing::warn!(%error,"stopping process group");
    }
    let until = Instant::now() + Duration::from_secs(3);
    while child.try_wait()?.is_none() {
        ensure!(Instant::now() < until, "process group failed to stop");
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(failure)
}

/// File-backed pipes avoid deadlocking when a tool produces a large diff.
pub(super) fn capture(command: &mut Command, seconds: u64) -> anyhow::Result<Vec<u8>> {
    capture_until_stopped(command, seconds, &AtomicBool::new(false))
}

pub(super) fn capture_until_stopped(
    command: &mut Command,
    seconds: u64,
    stop: &AtomicBool,
) -> anyhow::Result<Vec<u8>> {
    capture_with_input(command, seconds, stop, Stdio::null())
}

pub(super) fn capture_with_input(
    command: &mut Command,
    seconds: u64,
    stop: &AtomicBool,
    input: Stdio,
) -> anyhow::Result<Vec<u8>> {
    let start = Instant::now();
    let mut out = tempfile::tempfile()?;
    let mut errors = tempfile::tempfile()?;
    prepare(command)?;
    command
        .stdin(input)
        .stdout(out.try_clone()?)
        .stderr(errors.try_clone()?);
    let status = run(command, Duration::from_secs(seconds), stop, || {
        if deck_protocol::profiling() {
            tracing::info!(elapsed = ?start.elapsed(), "tool launched");
        }
    })?;
    if deck_protocol::profiling() {
        tracing::info!(elapsed = ?start.elapsed(), "tool finished");
    }
    if !status.success() {
        errors.rewind()?;
        let mut text = Vec::new();
        errors.take(4096).read_to_end(&mut text)?;
        bail!(
            "{} failed ({status}): {}",
            command.get_program().to_string_lossy(),
            String::from_utf8_lossy(&text).trim()
        )
    }
    ensure!(
        out.metadata()?.len() <= 32 * 1024 * 1024,
        "tool output exceeds 32 MiB"
    );
    out.rewind()?;
    let mut bytes = Vec::new();
    out.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn background_jobs_have_no_console() {
        if std::env::var_os("DECK_TEST_CHILD_CONSOLE").is_some() {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetConsoleWindow() -> *mut std::ffi::c_void;
            }
            // SAFETY: GetConsoleWindow takes no arguments and returns a borrowed handle.
            assert!(unsafe { GetConsoleWindow() }.is_null());
            return;
        }
        let output = capture(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "workbench::jobs::tests::background_jobs_have_no_console",
                    "--nocapture",
                ])
                .env("DECK_TEST_CHILD_CONSOLE", "1"),
            10,
        )
        .unwrap();
        assert!(String::from_utf8(output).unwrap().contains("1 passed"));
    }
}

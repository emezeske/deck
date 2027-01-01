//! Jobs are independent of the connection that submitted them. Polling
//! reads bounded slices of one log, including after the host restarts.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{
    Mutex, TryLockError,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
#[cfg(unix)]
use command_group::CommandGroup as _;
use deck_protocol::control::{Checkout, Job, JobOrigin, Reply};
use deck_protocol::unit;

use super::{lock, save};
use crate::agents;

type Records = BTreeMap<String, Job>;

/// How long the overview keeps a finished job, and how many.
pub(super) const RECENT: Duration = Duration::from_mins(15);
const RECENT_JOBS: usize = 20;
const ARGUMENTS: usize = 200;
/// The state of a job the system ended to free memory.
pub(super) const OUT_OF_MEMORY: &str = "out of memory";
/// How many of each session's finished jobs `attributed` lists beside the
/// running ones.
const FINISHED_ORIGIN_JOBS: usize = 20;

/// Who asked for a job and what for, which a session's job lists show.
#[derive(Default)]
pub(super) struct Purpose {
    pub(super) origin: Option<JobOrigin>,
    pub(super) description: Option<String>,
    pub(super) service: bool,
}

pub(super) struct Jobs {
    folder: PathBuf,
    records: Mutex<Records>,
    /// Locked after `records`, and only briefly.
    awaited: Mutex<Awaited>,
}

/// The last answer of `Jobs::awaited_by`.
#[derive(Default)]
struct Awaited {
    origins: BTreeSet<JobOrigin>,
    /// Logged once, not at every request.
    failure: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Launch {
    checkout: Checkout,
    arguments: Vec<String>,
    seconds: u64,
    execution: Option<super::actions::Execution>,
}

fn read_job(path: &Path) -> anyhow::Result<Job> {
    let job: Job = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(
        uuid::Uuid::parse_str(&job.id)?.to_string() == job.id
            && path.file_stem() == Some(job.id.as_ref()),
        "invalid job file"
    );
    Ok(job)
}

// The owner holds the lock through the atomic publication of the final
// result. Read under the lock before declaring a crashed owner lost.
fn refresh(path: &Path, job: &mut Job) -> anyhow::Result<()> {
    if job.state == "running" {
        let guard = crate::session::try_acquire(&path.with_extension("lock"))?;
        let mut current = read_job(path)?;
        ensure!(
            current.started == job.started
                && current.program == job.program
                && current.project == job.project
                && current.invocation == job.invocation,
            "job {} changed identity",
            job.id
        );
        if guard.is_some() && current.state == "running" {
            "interrupted".clone_into(&mut current.state);
            current.finished = Some(agents::now());
            save(path, &current)?;
        }
        *job = current;
    }
    Ok(())
}

impl Jobs {
    pub(super) fn load(folder: &Path) -> anyhow::Result<Self> {
        let folder = folder.join("jobs");
        fs::create_dir_all(&folder)?;
        let mut records = BTreeMap::new();
        for item in fs::read_dir(&folder)? {
            let path = item?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                let mut job = read_job(&path)?;
                refresh(&path, &mut job)?;
                records.insert(job.id.clone(), job);
            }
        }
        let jobs = Self {
            folder,
            records: Mutex::new(records),
            awaited: Mutex::default(),
        };
        // The first request may already find a job starting.
        jobs.awaited_by();
        Ok(jobs)
    }

    fn current(&self) -> anyhow::Result<std::sync::MutexGuard<'_, Records>> {
        let mut records = lock(&self.records);
        for job in records.values_mut().filter(|job| job.state == "running") {
            refresh(&self.folder.join(format!("{}.json", job.id)), job)?;
        }
        Ok(records)
    }

    pub(super) fn list(&self) -> anyhow::Result<Vec<Job>> {
        let mut jobs: Vec<_> = self.current()?.values().cloned().collect();
        jobs.sort_by_key(|j| j.started);
        Ok(jobs)
    }

    /// Every session's jobs: the running ones and each session's most recent
    /// finished ones, newest first. A client polls this every few seconds
    /// for all its views at once, so it reads only the records, never a log.
    pub(super) fn attributed(&self) -> anyhow::Result<Vec<Job>> {
        let mut jobs: Vec<_> = self
            .current()?
            .values()
            .filter(|job| job.origin.is_some())
            .cloned()
            .collect();
        jobs.sort_by_key(|job| std::cmp::Reverse(job.started));
        let mut finished = std::collections::BTreeMap::<(String, u64), usize>::new();
        jobs.retain(|job| {
            let Some(origin) = &job.origin else {
                return false;
            };
            if job.state == "running" {
                return true;
            }
            let count = finished
                .entry((origin.machine.clone(), origin.session.0))
                .or_default();
            *count += 1;
            *count <= FINISHED_ORIGIN_JOBS
        });
        Ok(jobs)
    }

    /// The sessions that wait for a job running here, each once. Never waits
    /// for the records: starting a job holds them until its owner is up, for
    /// up to 5 s, and every directory request needs this answer.
    pub(super) fn awaited_by(&self) -> Vec<JobOrigin> {
        let mut records = match self.records.try_lock() {
            Ok(records) => records,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return lock(&self.awaited).origins.iter().cloned().collect();
            }
        };
        let mut awaited = Awaited::default();
        for job in records.values_mut().filter(|job| job.awaited()) {
            let Some(origin) = job.origin.clone() else {
                continue;
            };
            // One that cannot be read still counts as running. Its agent
            // must not look finished, nor should any other.
            if let Err(error) = refresh(&self.folder.join(format!("{}.json", job.id)), job) {
                awaited.failure = Some(format!("job {}: {error:#}", job.id));
            }
            if job.awaited() {
                awaited.origins.insert(origin);
            }
        }
        let mut last = lock(&self.awaited);
        if let Some(failure) = &awaited.failure
            && last.failure != awaited.failure
        {
            tracing::warn!("checking whether a job still runs: {failure}");
        }
        *last = awaited;
        last.origins.iter().cloned().collect()
    }

    /// Every running job and the last ones to finish, newest first.
    pub(super) fn recent(&self) -> anyhow::Result<Vec<Job>> {
        let oldest = agents::now().saturating_sub(RECENT.as_secs());
        let (mut jobs, mut finished): (Vec<_>, Vec<_>) = self
            .current()?
            .values()
            .filter(|job| job.state == "running" || job.finished.is_some_and(|time| time >= oldest))
            .cloned()
            .partition(|job| job.state == "running");
        finished.sort_by_key(|job| std::cmp::Reverse(job.finished));
        finished.truncate(RECENT_JOBS);
        jobs.sort_by_key(|job| std::cmp::Reverse(job.started));
        jobs.extend(finished);
        Ok(jobs)
    }

    /// Where a running job's owner records its process id. The lock file has
    /// it too, but Windows lets nobody else read a locked file.
    pub(super) fn pid_file(&self, id: &str) -> PathBuf {
        self.folder.join(format!("{id}.pid"))
    }

    pub(super) fn cancel(&self, id: &str) -> anyhow::Result<()> {
        let records = self.current()?;
        let job = records.get(id).context("unknown job")?;
        ensure!(job.state == "running", "job already finished");
        fs::write(self.folder.join(format!("{id}.cancel")), [])?;
        Ok(())
    }

    pub(super) fn log(&self, id: &str, offset: u64) -> anyhow::Result<Reply> {
        let job = {
            let mut records = lock(&self.records);
            let job = records.get_mut(id).context("unknown job")?;
            refresh(&self.folder.join(format!("{id}.json")), job)?;
            job.clone()
        };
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
        &self,
        checkout: &Checkout,
        arguments: &[String],
        seconds: u64,
        action: Option<(super::actions::Execution, File)>,
        purpose: Purpose,
    ) -> anyhow::Result<Job> {
        let Purpose {
            origin,
            description,
            service,
        } = purpose;
        let (execution, controls) = action.unzip();
        let program = arguments.first().context("expected a program")?;
        ensure!(
            (1..=86400).contains(&seconds),
            "timeout must be 1 to 86400 seconds"
        );
        if let Some(origin) = &origin {
            origin.validate()?;
        }
        if let Some(description) = &description {
            Job::check_description(description)?;
        }
        let id = uuid::Uuid::new_v4().to_string();
        let path = self.folder.join(format!("{id}.json"));
        let job = Job {
            invocation: execution.as_ref().map(|e| e.invocation.clone()),
            launched: false,
            finished: None,
            origin,
            description,
            service,
            id: id.clone(),
            program: program.clone(),
            arguments: shortened(&arguments[1..]),
            project: checkout.project.name.clone(),
            started: agents::now(),
            exit: None,
            state: "running".to_owned(),
        };
        let launch = Launch {
            checkout: checkout.clone(),
            arguments: arguments.to_owned(),
            seconds,
            execution,
        };
        // The transient launch request must not be replayable by a new host.
        let mut input = tempfile::tempfile()?;
        serde_json::to_writer(&input, &launch)?;
        input.rewind()?;
        let mut records = self.current()?;
        let mut active = records.values().filter(|j| j.state == "running");
        ensure!(active.clone().count() < 32, "too many active jobs");
        if let Some(execution) = &launch.execution {
            ensure!(
                !active.any(|j| !j.launched
                    && j.invocation
                        .as_ref()
                        .is_some_and(|other| other.project == execution.invocation.project)),
                "a project action is already running"
            );
            execution.starting()?;
        }
        // Keep the controls locked through admission and starting(), then
        // let even a very short configure reacquire them before we return.
        drop(controls);
        let output = File::options()
            .create_new(true)
            .append(true)
            .open(path.with_extension("log"))?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--job", &id])
            .stdin(input)
            .stdout(Stdio::null())
            .stderr(output);
        crate::session::detach(&mut command);
        save(&path, &job)?;
        let result = records.entry(id).or_insert(job);
        if let Err(error) = start_owner(command, &path) {
            refresh(&path, result)?;
            // The handoff may have won the race with the startup timeout.
            ensure!(
                result.state != "interrupted",
                "starting job {}: {error:#}",
                result.id
            );
        }
        let job = result.clone();
        // Before the records are free, so that `awaited_by` never misses it.
        if job.awaited()
            && let Some(origin) = &job.origin
        {
            lock(&self.awaited).origins.insert(origin.clone());
        }
        Ok(job)
    }
}

fn shortened(arguments: &[String]) -> String {
    let text = arguments.join(" ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= ARGUMENTS {
        return text;
    }
    text.chars().take(ARGUMENTS).chain(['…']).collect()
}

// Do not acknowledge the handoff until even an immediate host replacement
// would recognize the owner. An early crash leaves no request to replay.
fn start_owner(mut command: Command, path: &Path) -> anyhow::Result<()> {
    // Poll the PID written under the lock. Probing the lock itself could
    // steal it from the owner between opening the file and locking it.
    let ready = File::create_new(path.with_extension("lock"))?;
    #[cfg(windows)]
    let mut child = command.spawn()?;
    #[cfg(unix)]
    let exit = {
        let (send, receive) = std::sync::mpsc::channel();
        // Spawn in the reaper so even a failed thread start or a handoff
        // timeout cannot leak a zombie. Only this reaper waits for exit.
        std::thread::Builder::new()
            .name("job-reaper".into())
            .spawn(move || {
                let status = command.spawn().and_then(|mut child| {
                    drop(command);
                    child.wait()
                });
                if let Err(std::sync::mpsc::SendError(Err(error))) = send.send(status) {
                    tracing::warn!(%error, "reaping job owner");
                }
            })?;
        receive
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        #[cfg(windows)]
        let status = child.try_wait()?;
        #[cfg(unix)]
        let status = match exit.try_recv() {
            Ok(status) => Some(status?),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(status) = status {
            ensure!(
                status.success() && ready.metadata()?.len() > 0,
                "job owner exited {status} before handoff"
            );
            return Ok(());
        }
        if ready.metadata()?.len() > 0 {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "job owner startup timeout");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn own_job(id: &str) -> anyhow::Result<()> {
    ensure!(
        uuid::Uuid::parse_str(id)?.to_string() == id,
        "invalid job id"
    );
    let path = deck_protocol::paths::host_dir()?
        .join("jobs")
        .join(format!("{id}.json"));
    let mut guard =
        crate::session::try_acquire(&path.with_extension("lock"))?.context("job already owned")?;
    let mut job = read_job(&path)?;
    ensure!(
        job.state == "running" && !job.launched && guard.metadata()?.len() == 0,
        "job no longer awaiting handoff"
    );
    writeln!(guard, "{}", std::process::id())?;
    let pid = path.with_extension("pid");
    if let Some((folder, name)) = path.parent().zip(pid.file_name().and_then(|n| n.to_str()))
        && let Err(error) = deck_protocol::paths::write_pid_file(folder, name)
    {
        // Only the overview's load by session needs it.
        tracing::warn!(%error, "recording the job's process id");
    }
    let stop = path.with_extension("cancel");
    // The owner stays in the host's unit. It is small, and outlives a program
    // that used up the memory to report why it ended.
    let mut unit_name = format!("deck-job-{id}");
    let mut execute = || -> anyhow::Result<ExitStatus> {
        let Launch {
            checkout,
            arguments,
            seconds,
            execution,
        } = serde_json::from_reader(std::io::stdin().lock())?;
        let (program, args) = arguments.split_first().context("missing program")?;
        ensure!(
            (1..=86400).contains(&seconds)
                && program == &job.program
                && checkout.project.name == job.project
                && execution.as_ref().map(|e| &e.invocation) == job.invocation.as_ref(),
            "invalid launch for job {id}"
        );
        let root = Path::new(&checkout.path);
        let timeout = Duration::from_secs(seconds);
        let started = Instant::now();
        let ticket = if let Some(action) = &execution
            && !action.resources.is_empty()
        {
            let mut log = File::options()
                .append(true)
                .open(path.with_extension("log"))?;
            writeln!(
                log,
                "Waiting for machine resources. Run deck locks to inspect the queue."
            )?;
            let file = deck_protocol::resources::acquire(
                &deck_protocol::paths::host_dir()?.join("resources"),
                &action.resources,
                &format!("{}/{}", job.project, action.invocation.key),
                timeout,
                || stop.check(),
            )
            .map_err(|error| {
                if started.elapsed() >= timeout {
                    error.context(TimedOut)
                } else {
                    error
                }
            })?;
            deck_protocol::resources::protect(&file)?;
            action.check(root)?;
            writeln!(log, "Resources acquired.")?;
            Some(file)
        } else {
            None
        };
        let prepare_command =
            |program: &str, args: &[String], unit: &str| -> anyhow::Result<Command> {
                if ticket.is_some() {
                    super::ports::verify_after_wait(&checkout)?;
                }
                super::data::prepare(&checkout);
                let environment = super::ports::environment(&checkout)?;
                let output = program_output(&path.with_extension("log"))?;
                let (search, _) = super::environment()?;
                let mut command = unit::command(
                    program,
                    Some(&search),
                    Some(root),
                    unit,
                    unit::Kind::Inspected,
                );
                command
                    .args(args)
                    .current_dir(dunce::simplified(root))
                    .stdout(output.try_clone()?)
                    .stderr(output);
                prepare(&mut command)?;
                command
                    .envs(&environment)
                    .env("DECK_PROJECT", &checkout.project.id)
                    .env("DECK_WORKTREE", &checkout.project.worktree);
                if ticket.is_some() {
                    command.env("DECK_LOCKED", "1");
                }
                Ok(command)
            };
        let remaining = timeout.checked_sub(started.elapsed()).context(TimedOut)?;
        let status = run(
            &mut prepare_command(program, args, &unit_name)?,
            remaining,
            &stop,
            || Ok(()),
        )?;
        let Some(execution) = execution.filter(|_| status.success()) else {
            return Ok(status);
        };
        if execution.invocation.action.configure {
            execution.configured(root, &stop)?;
        }
        let Some((program, args)) = execution.invocation.action.launch.split_first() else {
            return Ok(status);
        };
        execution.check(root)?;
        // What the first program left running can still hold the first unit.
        unit_name.push_str("-launch");
        let mut command = prepare_command(program, args, &unit_name)?;
        run(&mut command, timeout, &stop, || {
            job.launched = true;
            save(&path, &job)
        })
    };
    match execute() {
        Ok(status) => {
            job.exit = status.code();
            if status.success() {
                "succeeded"
            } else if ran_out_of_memory(&unit_name) {
                let note = "Deck: memory ran out, and the system ended this job to free it";
                if let Err(failure) = writeln!(std::io::stderr(), "{note}") {
                    tracing::warn!(%failure, "writing job failure");
                }
                OUT_OF_MEMORY
            } else {
                "failed"
            }
            .clone_into(&mut job.state);
        }
        Err(error) => {
            if stop.try_exists()? {
                "cancelled"
            } else if error.is::<TimedOut>() {
                "timeout"
            } else {
                "failed"
            }
            .clone_into(&mut job.state);
            // The host opened stderr in append mode on the same log. Keep
            // that handle even when the path disappears during execution.
            if let Err(failure) = writeln!(std::io::stderr(), "Deck: {error:#}") {
                tracing::warn!(%failure, "writing job failure");
            }
        }
    }
    if let Err(error) = fs::remove_file(&pid)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%error, "removing the job's process id");
    }
    job.finished = Some(agents::now());
    save(&path, &job)
}

/// Whether the system ended a job's unit to free memory. Everything in it
/// dies together, so the program's own exit status does not tell.
#[cfg(target_os = "linux")]
fn ran_out_of_memory(unit: &str) -> bool {
    // systemd notices the end of a unit's last process a moment after the
    // owner does. A failed job can also leave programs running in it.
    const SETTLE: Duration = Duration::from_secs(2);
    let unit = format!("{unit}.scope");
    let control = |arguments: &[&str]| {
        capture(
            Command::new("systemctl")
                .arg("--user")
                .args(arguments)
                .arg(&unit),
            5,
        )
    };
    let deadline = Instant::now() + SETTLE;
    loop {
        let state = match control(&["show", "--property=ActiveState,Result"]) {
            Ok(state) => String::from_utf8_lossy(&state).into_owned(),
            Err(error) => {
                tracing::warn!(%error, unit, "asking why a job ended");
                return false;
            }
        };
        let ended = !state.contains("ActiveState=active") && !state.contains("ActiveState=deact");
        if !ended && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        // A unit that failed in any way stays loaded until it is reset.
        if state.contains("ActiveState=failed")
            && let Err(error) = control(&["reset-failed"])
        {
            tracing::warn!(%error, unit, "forgetting an ended job's unit");
        }
        return state.lines().any(|line| line == "Result=oom-kill");
    }
}

#[cfg(not(target_os = "linux"))]
fn ran_out_of_memory(_unit: &str) -> bool {
    false
}

/// The end of the log, for a program to write to. Git for Windows' shell and
/// tools lose all their output if they may only append.
fn program_output(log: &Path) -> anyhow::Result<File> {
    let mut file = File::options()
        .append(!cfg!(windows))
        .write(true)
        .open(log)?;
    file.seek(SeekFrom::End(0))?;
    Ok(file)
}

pub(super) trait Stop {
    fn check(&self) -> anyhow::Result<()>;
}
impl Stop for AtomicBool {
    fn check(&self) -> anyhow::Result<()> {
        ensure!(!self.load(Ordering::Acquire), "cancelled");
        Ok(())
    }
}
impl Stop for PathBuf {
    fn check(&self) -> anyhow::Result<()> {
        ensure!(!self.try_exists()?, "cancelled");
        Ok(())
    }
}

fn prepare(command: &mut Command) -> anyhow::Result<()> {
    for key in deck_protocol::resources::inherited_keys() {
        command.env_remove(key);
    }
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
    stop: &dyn Stop,
    started: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<ExitStatus> {
    stop.check()?;
    #[cfg(windows)]
    let mut child = crate::platform::Job::spawn(command).context("starting job")?;
    #[cfg(unix)]
    let mut child = command.group_spawn().context("starting process group")?;
    let startup = started();
    let deadline = Instant::now() + timeout;
    // Most Git commands finish well before the normal cancellation interval.
    #[cfg(unix)]
    let mut poll = Duration::from_millis(2);
    let failure = if let Err(error) = startup {
        error
    } else {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status),
                Err(error) => break anyhow::Error::new(error),
                Ok(None) => {}
            }
            if let Err(error) = stop.check() {
                break error;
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
    stop: &dyn Stop,
) -> anyhow::Result<Vec<u8>> {
    capture_with_input(command, seconds, stop, Stdio::null())
}

pub(super) fn capture_with_input(
    command: &mut Command,
    seconds: u64,
    stop: &dyn Stop,
    input: Stdio,
) -> anyhow::Result<Vec<u8>> {
    capture_up_to(command, seconds, stop, input, OUTPUT)
}

/// What a tool may print into memory unless its caller expects more.
const OUTPUT: usize = 32 << 20;

pub(super) fn capture_up_to(
    command: &mut Command,
    seconds: u64,
    stop: &dyn Stop,
    input: Stdio,
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut out = capture_file(command, seconds, stop, input)?;
    let size = out.metadata()?.len();
    if size > limit as u64 {
        let line = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|word| word.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        bail!(
            "the output of `{}` is {} MiB, more than the {} MiB Deck reads",
            line.chars().take(200).collect::<String>(),
            size.div_ceil(1 << 20),
            limit >> 20
        );
    }
    let mut bytes = Vec::new();
    out.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The output of any size, from its start.
pub(super) fn capture_file(
    command: &mut Command,
    seconds: u64,
    stop: &dyn Stop,
    input: Stdio,
) -> anyhow::Result<std::fs::File> {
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
        Ok(())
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
    out.rewind()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_early_exit_is_not_a_job_handoff() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("job.json");
        let mut command = Command::new("git");
        command.arg("--version").stdout(Stdio::null());
        crate::session::detach(&mut command);
        assert!(start_owner(command, &path).is_err());
    }

    #[test]
    fn a_job_keeps_its_identity_until_the_owner_publishes_the_result() {
        let folder = tempfile::tempdir().unwrap();
        let directory = folder.path().join("jobs");
        let id = uuid::Uuid::new_v4().to_string();
        let path = directory.join(format!("{id}.json"));
        let lock_path = path.with_extension("lock");
        let owner = crate::session::try_acquire(&lock_path).unwrap().unwrap();
        let mut job = Job {
            service: false,
            id,
            state: "running".into(),
            launched: false,
            invocation: None,
            finished: None,
            origin: None,
            description: None,
            program: "git".into(),
            arguments: String::new(),
            project: "example".into(),
            started: 12,
            exit: None,
        };
        save(&path, &job).unwrap();
        let jobs = Jobs::load(folder.path()).unwrap();
        assert_eq!(jobs.list().unwrap(), [job.clone()]);
        job.program = "another program".into();
        save(&path, &job).unwrap();
        assert!(jobs.list().is_err());
        job.program = "git".into();
        save(&path, &job).unwrap();
        // Release explicitly. A concurrent fork in another test may keep
        // the file description open until the child calls exec on Unix.
        owner.unlock().unwrap();
        let interrupted = jobs.list().unwrap().pop().unwrap();
        assert_eq!(interrupted.state, "interrupted");
        assert!(interrupted.finished.is_some());
        assert_eq!(read_job(&path).unwrap(), interrupted);
    }

    #[test]
    fn the_overview_lists_running_jobs_then_the_latest_to_finish() {
        let folder = tempfile::tempdir().unwrap();
        let now = agents::now();
        let mut locks = Vec::new();
        for (program, state, started, finished) in [
            ("server", "running", now - 90_000, None),
            ("build", "running", now - 5, None),
            ("test", "failed", now - 4000, Some(now - 10)),
            ("lint", "succeeded", now - 30, Some(now - 20)),
            ("old", "succeeded", now - 4000, Some(now - 3000)),
        ] {
            let job = Job {
                service: false,
                id: uuid::Uuid::new_v4().to_string(),
                state: state.into(),
                launched: false,
                invocation: None,
                finished,
                origin: None,
                description: None,
                program: program.into(),
                arguments: String::new(),
                project: "example".into(),
                started,
                exit: None,
            };
            let path = folder.path().join("jobs").join(format!("{}.json", job.id));
            save(&path, &job).unwrap();
            // A running job has a live owner that holds its lock.
            if state == "running" {
                let lock = path.with_extension("lock");
                locks.push(crate::session::try_acquire(&lock).unwrap().unwrap());
            }
        }
        let jobs = Jobs::load(folder.path()).unwrap().recent().unwrap();
        let programs: Vec<_> = jobs.iter().map(|job| job.program.as_str()).collect();
        assert_eq!(programs, ["build", "server", "test", "lint"]);
    }

    #[test]
    fn arguments_are_kept_on_one_short_line() {
        let arguments = |text: &str| shortened(&["-c".to_owned(), text.to_owned()]);
        assert_eq!(arguments("one\n  two"), "-c one two");
        assert_eq!(arguments(&"é".repeat(500)).chars().count(), ARGUMENTS + 1);
    }

    #[test]
    fn job_files_from_before_origins_still_load() {
        let folder = tempfile::tempdir().unwrap();
        let directory = folder.path().join("jobs");
        fs::create_dir(&directory).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        fs::write(
            directory.join(format!("{id}.json")),
            format!(
                r#"{{"launched":false,"invocation":null,"finished":13,"id":"{id}",
                "program":"git","project":"example","started":12,
                "state":"succeeded","exit":0}}"#
            ),
        )
        .unwrap();
        let jobs = Jobs::load(folder.path()).unwrap();
        let listed = jobs.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].origin, None);
        assert_eq!(listed[0].description, None);
        assert!(!listed[0].service);
    }

    #[test]
    fn attributed_jobs_keep_running_and_each_sessions_recent_finished_newest_first() {
        let folder = tempfile::tempdir().unwrap();
        let directory = folder.path().join("jobs");
        let origin = |machine: &str, session| JobOrigin {
            machine: machine.into(),
            session: deck_protocol::SurfaceId(session),
        };
        let mine = origin("laptop", 3);
        let job = |started, state: &str, origin: Option<JobOrigin>| {
            let job = Job {
                service: started == 2,
                id: uuid::Uuid::new_v4().to_string(),
                state: state.into(),
                launched: false,
                invocation: None,
                finished: (state != "running").then_some(started + 1),
                origin,
                description: None,
                program: "git".into(),
                arguments: String::new(),
                project: "example".into(),
                started,
                exit: None,
            };
            save(&directory.join(format!("{}.json", job.id)), &job).unwrap();
            job
        };
        // The oldest job still runs: running jobs never count against the
        // finished limit, whatever their age.
        let running = job(1, "running", Some(mine.clone()));
        let server = job(2, "running", Some(origin("laptop", 5)));
        let owners = [&running, &server].map(|job| {
            let lock = directory.join(format!("{}.lock", job.id));
            crate::session::try_acquire(&lock).unwrap().unwrap()
        });
        let finished: Vec<_> = (10..35)
            .map(|started| job(started, "succeeded", Some(mine.clone())))
            .collect();
        // Other sessions keep their own finished limit; unattributed jobs,
        // such as project actions, are not listed.
        let other = job(100, "succeeded", Some(origin("laptop", 4)));
        let remote = job(101, "succeeded", Some(origin("desktop", 3)));
        job(102, "succeeded", None);
        let jobs = Jobs::load(folder.path()).unwrap();
        let listed = jobs.attributed().unwrap();
        let expected: Vec<_> = [&remote, &other]
            .into_iter()
            .chain(finished.iter().rev().take(FINISHED_ORIGIN_JOBS))
            .chain([&server, &running])
            .map(|job| job.id.as_str())
            .collect();
        assert_eq!(
            listed.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(),
            expected
        );
        // Nobody waits for a server. Another job that is starting holds the
        // records, for seconds on a busy machine.
        let awaited = || jobs.awaited_by();
        let starting = lock(&jobs.records);
        std::thread::scope(|scope| {
            let (sender, answer) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("directory".into())
                .spawn_scoped(scope, move || sender.send(awaited()).unwrap())
                .unwrap();
            let answer = answer.recv_timeout(Duration::from_secs(5));
            drop(starting);
            assert_eq!(answer, Ok(vec![mine.clone()]));
        });
        // One damaged file does not pass for a job that ended.
        fs::write(directory.join(format!("{}.json", running.id)), "{").unwrap();
        assert_eq!(jobs.awaited_by(), [mine]);
        // Release explicitly, as above: a concurrent fork may hold it.
        for owner in owners {
            owner.unlock().unwrap();
        }
    }

    #[cfg(windows)]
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

    #[cfg(windows)]
    #[test]
    fn the_shell_of_git_for_windows_writes_to_the_log() {
        let git = capture(Command::new("git").arg("--exec-path"), 10).unwrap();
        let git = String::from_utf8(git).unwrap();
        let bash = Path::new(git.trim())
            .ancestors()
            .map(|folder| folder.join("usr/bin/bash.exe"))
            .find(|path| path.exists())
            .unwrap();
        let folder = tempfile::tempdir().unwrap();
        let log = folder.path().join("log");
        fs::write(&log, "before\n").unwrap();
        let output = program_output(&log).unwrap();
        let mut command = Command::new(bash);
        command
            .args(["-c", "echo one; echo two >&2"])
            .stdout(output.try_clone().unwrap())
            .stderr(output);
        let status = run(
            &mut command,
            Duration::from_secs(20),
            &AtomicBool::new(false),
            || Ok(()),
        )
        .unwrap();
        assert!(status.success());
        assert_eq!(fs::read_to_string(&log).unwrap(), "before\none\ntwo\n");
    }
}

//! How busy this machine is, and which sessions make it so. Readings are
//! taken only while a client keeps asking for them.
#[cfg(not(windows))]
use super::jobs;
use super::lock;
use crate::Host;
#[cfg(windows)]
use crate::platform::GpuMeter;
use anyhow::Context as _;
use deck_protocol::{
    control::{Job, Session},
    overview::{Agent, Amount, Load, Overview, Owner, Usage},
};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use sysinfo::{
    DiskRefreshKind, Disks, MemoryRefreshKind, Pid, ProcessRefreshKind, ProcessesToUpdate, System,
};

const PERIOD: Duration = Duration::from_secs(Load::PERIOD);
/// Clients ask every few seconds, so this long without a request means that
/// nobody is looking.
const UNWATCHED: Duration = Duration::from_secs(15);

/// The process at the top of each session's and job's tree.
type Roots = HashMap<Pid, Owner>;

struct Shared {
    load: Option<Load>,
    roots: Roots,
    asked: Instant,
}

struct Worker {
    shared: Arc<Mutex<Shared>>,
    /// Dropping it ends the thread's wait between readings.
    stop: mpsc::Sender<()>,
    done: mpsc::Receiver<()>,
}

#[derive(Default)]
pub(super) struct Sampler(Mutex<Option<Worker>>);

impl Sampler {
    /// The latest readings. Starts taking them if nobody was watching.
    fn read(&self, roots: Roots) -> anyhow::Result<Option<Load>> {
        let mut worker = lock(&self.0);
        if let Some(worker) = worker.as_ref() {
            let mut shared = lock(&worker.shared);
            // One that failed would otherwise show its last readings for as
            // long as somebody watches. Leaving `asked` alone replaces it,
            // but not at every request, since that would log each failure.
            if shared.asked.elapsed() < UNWATCHED
                && worker.done.try_recv() == Err(mpsc::TryRecvError::Disconnected)
            {
                return Ok(None);
            }
            // The thread decides to end while holding this lock, so one that
            // has not ended yet sees this request.
            if shared.asked.elapsed() < UNWATCHED {
                shared.asked = Instant::now();
                shared.roots = roots;
                return Ok(shared.load.clone());
            }
        }
        let shared = Arc::new(Mutex::new(Shared {
            load: None,
            roots,
            asked: Instant::now(),
        }));
        let (stop, stopped) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let readings = shared.clone();
        std::thread::Builder::new()
            .name("machine-load".into())
            .spawn(move || {
                if let Err(error) = watch(&readings, &stopped) {
                    tracing::warn!("reading this machine's load: {error:#}");
                }
                drop(finished);
            })
            .context("starting the load reader")?;
        *worker = Some(Worker { shared, stop, done });
        Ok(None)
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        let Some(worker) = lock(&self.0).take() else {
            return;
        };
        let Worker { stop, done, .. } = worker;
        drop(stop);
        // Longer than a GPU query may take.
        if done.recv_timeout(Duration::from_secs(5)) == Err(mpsc::RecvTimeoutError::Timeout) {
            tracing::warn!("the load reader did not stop");
        }
    }
}

fn watch(shared: &Mutex<Shared>, stopped: &mpsc::Receiver<()>) -> anyhow::Result<()> {
    let mut system = System::new()?;
    let mut history = Load::default();
    let mut gpu = Gpu::Untried;
    let meter = match GpuMeter::open() {
        Ok(meter) => Some(meter),
        Err(error) => {
            gpu = gpu.record(&mut history.gpu, Err(error));
            None
        }
    };
    let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    // CPU use is a difference between two readings, so the first shows none.
    refresh(&mut system);
    while stopped.recv_timeout(if history.cpu.is_empty() {
        sysinfo::MINIMUM_CPU_UPDATE_INTERVAL
    } else {
        PERIOD
    }) == Err(mpsc::RecvTimeoutError::Timeout)
    {
        let roots = {
            let shared = lock(shared);
            if shared.asked.elapsed() >= UNWATCHED {
                return Ok(());
            }
            shared.roots.clone()
        };
        refresh(&mut system);
        push(&mut history.cpu, percent(system.global_cpu_usage()));
        if let Some(meter) = &meter
            && gpu != Gpu::Unsupported
        {
            gpu = gpu.record(&mut history.gpu, gpu_load(meter));
        }
        history.memory = Amount {
            used: system.used_memory(),
            total: system.total_memory(),
        };
        history.disk = disk(&home)?;
        history.usage = attribute(&processes(&system), &roots);
        lock(shared).load = Some(history.clone());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Gpu {
    Untried,
    Reporting,
    /// It reported before, so a busy machine may only have been slow.
    Failing,
    /// A machine without a supported GPU never gains one while someone
    /// watches.
    Unsupported,
}

impl Gpu {
    fn record(self, readings: &mut Vec<u8>, reading: anyhow::Result<u8>) -> Self {
        match reading {
            Ok(busy) => {
                push(readings, busy);
                Self::Reporting
            }
            Err(error) => {
                readings.clear();
                if self != Self::Failing {
                    tracing::info!("GPU load is unavailable: {error:#}");
                }
                if self == Self::Untried {
                    Self::Unsupported
                } else {
                    Self::Failing
                }
            }
        }
    }
}

fn refresh(system: &mut System) {
    system.refresh_cpu_usage();
    system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        // On Linux every thread would otherwise count as a process.
        ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .without_tasks(),
    );
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is clamped to 0..=100 first"
)]
fn percent(value: f32) -> u8 {
    value.round().clamp(0., 100.) as u8
}

fn push(readings: &mut Vec<u8>, value: u8) {
    if readings.len() == Load::READINGS {
        readings.remove(0);
    }
    readings.push(value);
}

/// The disk mounted deepest above `folder`.
fn disk(folder: &Path) -> anyhow::Result<Amount> {
    let disks =
        Disks::new_with_refreshed_list_specifics(DiskRefreshKind::nothing().with_storage())?;
    Ok(disks
        .iter()
        .filter(|disk| folder.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
        .map_or_else(Amount::default, |disk| Amount {
            used: disk.total_space().saturating_sub(disk.available_space()),
            total: disk.total_space(),
        }))
}

struct Process {
    parent: Option<Pid>,
    started: u64,
    /// Percent of all cores.
    cpu: f32,
    memory: u64,
}

fn processes(system: &System) -> HashMap<Pid, Process> {
    #[expect(clippy::cast_precision_loss, reason = "a machine has few cores")]
    let cores = system.cpus().len().max(1) as f32;
    system
        .processes()
        .iter()
        .map(|(pid, process)| {
            (
                *pid,
                Process {
                    parent: process.parent(),
                    started: process.start_time(),
                    cpu: process.cpu_usage() / cores,
                    memory: process.memory(),
                },
            )
        })
        .collect()
}

/// Adds each process to the nearest session or job above it.
fn attribute(processes: &HashMap<Pid, Process>, roots: &Roots) -> Vec<Usage> {
    let mut totals = BTreeMap::<&Owner, (f32, u64)>::new();
    for (pid, process) in processes {
        let mut current = (*pid, process);
        // Process ids can be reused into a cycle on Windows.
        for _ in 0..64 {
            if let Some(owner) = roots.get(&current.0) {
                let total = totals.entry(owner).or_default();
                total.0 += process.cpu;
                total.1 = total.1.saturating_add(process.memory);
                break;
            }
            let Some(parent) = current.1.parent else {
                break;
            };
            let Some(found) = processes.get(&parent) else {
                break;
            };
            // Windows keeps the id of a parent that exited, which another
            // program can then receive. A real parent is never younger.
            if found.started > current.1.started {
                break;
            }
            current = (parent, found);
        }
    }
    totals
        .into_iter()
        .map(|(owner, (cpu, memory))| Usage {
            owner: owner.clone(),
            cpu: percent(cpu),
            memory,
        })
        .collect()
}

#[cfg(windows)]
fn gpu_load(meter: &GpuMeter) -> anyhow::Result<u8> {
    #[expect(clippy::cast_possible_truncation, reason = "a percentage fits an f32")]
    let load = meter.read()? as f32;
    Ok(percent(load))
}

/// The tools here measure on their own, so there is nothing to keep open.
#[cfg(not(windows))]
struct GpuMeter;

#[cfg(not(windows))]
impl GpuMeter {
    #[expect(clippy::unnecessary_wraps, reason = "opening it can fail on Windows")]
    fn open() -> anyhow::Result<Self> {
        Ok(Self)
    }
}

/// Read from the tool that comes with macOS or with the NVIDIA driver.
#[cfg(not(windows))]
fn gpu_load(_: &GpuMeter) -> anyhow::Result<u8> {
    #[cfg(target_os = "macos")]
    let (mut command, marker) = {
        let mut command = Command::new("/usr/sbin/ioreg");
        command.args(["-r", "-d", "1", "-c", "IOAccelerator"]);
        (command, "\"Device Utilization %\"=")
    };
    #[cfg(not(target_os = "macos"))]
    let (mut command, marker) = {
        let mut command = Command::new("nvidia-smi");
        command.args([
            "--query-gpu=utilization.gpu",
            "--format=csv,noheader,nounits",
        ]);
        (command, "")
    };
    let output = jobs::capture(&mut command, 3)?;
    busiest(&String::from_utf8_lossy(&output), marker).context("no GPU reported its load")
}

/// The highest number that follows `marker`, or starts a line without one.
#[cfg(not(windows))]
fn busiest(output: &str, marker: &str) -> Option<u8> {
    let values: Vec<&str> = if marker.is_empty() {
        output.lines().collect()
    } else {
        output.split(marker).skip(1).collect()
    };
    values
        .into_iter()
        .filter_map(|text| {
            let text = text.trim_start();
            let end = text
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(text.len());
            text[..end].parse::<u8>().ok()
        })
        .max()
        .map(|value| value.min(100))
}

fn read_pid(path: &Path) -> Option<Pid> {
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse().ok().map(Pid::from_u32)
}

impl Host {
    fn roots(&self, sessions: &[Session], jobs: &[Job]) -> Roots {
        let mut roots = Roots::new();
        // An ended session's file stays behind, and its id may now belong to
        // an unrelated program.
        for session in sessions.iter().filter(|session| session.state != "ended") {
            let folder = self.folder.join("sessions").join(session.id.0.to_string());
            // A session without its own process has no file.
            if let Some(pid) = read_pid(&folder.join("owner.pid")) {
                roots.insert(pid, Owner::Session(session.id));
            }
        }
        for job in jobs.iter().filter(|job| job.state == "running") {
            if let Some(pid) = read_pid(&self.work.jobs.pid_file(&job.id)) {
                roots.insert(pid, Owner::Job(job.id.clone()));
            }
        }
        roots
    }

    pub(super) fn overview(&self) -> anyhow::Result<Overview> {
        let machine = self.machine();
        let jobs = self.work.jobs.recent()?;
        let roots = self.roots(&machine.sessions, &jobs);
        // Before taking a lock: an owner may be slow to answer.
        let mut commands = self.agent_commands(&machine.sessions);
        let since = lock(&self.work.since);
        Ok(Overview {
            now: super::now(),
            agents: machine
                .sessions
                .into_iter()
                .filter(|session| {
                    matches!(
                        session.icon,
                        deck_protocol::SurfaceIcon::ClaudeCode | deck_protocol::SurfaceIcon::Codex
                    )
                })
                .map(|session| Agent {
                    since: since
                        .get(&session.id)
                        // Waiting for a message happens inside a turn, whose
                        // time still counts.
                        .filter(|(state, _)| {
                            *state == session.state || session.state == "waiting"
                        })
                        .and_then(|(_, time)| *time),
                    commands: commands.remove(&session.id).unwrap_or_default(),
                    session,
                })
                .collect(),
            jobs,
            load: self.work.load.read(roots)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{ExitsWhenTold, test_host};
    use deck_protocol::SurfaceId;

    #[test]
    fn processes_count_toward_the_nearest_session_or_job_above_them() {
        let process = |parent: Option<u32>, started, cpu, memory| Process {
            parent: parent.map(Pid::from_u32),
            started,
            cpu,
            memory,
        };
        let processes = HashMap::from([
            (Pid::from_u32(1), process(None, 0, 50., 1000)),
            // The host, then a session with a compiler two levels down.
            (Pid::from_u32(10), process(Some(1), 1, 1., 10)),
            (Pid::from_u32(20), process(Some(10), 2, 1., 20)),
            (Pid::from_u32(21), process(Some(20), 3, 2., 30)),
            (Pid::from_u32(22), process(Some(21), 4, 40., 40)),
            // A job that the session started.
            (Pid::from_u32(30), process(Some(21), 5, 3., 5)),
            // Its recorded parent exited, and the id now belongs to the
            // younger session process.
            (Pid::from_u32(40), process(Some(20), 1, 9., 9)),
            // Two processes that name each other.
            (Pid::from_u32(50), process(Some(51), 1, 9., 9)),
            (Pid::from_u32(51), process(Some(50), 1, 9., 9)),
        ]);
        let roots = Roots::from([
            (Pid::from_u32(20), Owner::Session(SurfaceId(3))),
            (Pid::from_u32(30), Owner::Job("build".into())),
        ]);
        let usage = |owner, cpu, memory| Usage { owner, cpu, memory };
        assert_eq!(
            attribute(&processes, &roots),
            [
                usage(Owner::Session(SurfaceId(3)), 43, 90),
                usage(Owner::Job("build".into()), 3, 5)
            ]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn the_busiest_gpu_is_read_from_each_tools_output() {
        assert_eq!(busiest("5\r\n56\r\n", ""), Some(56));
        assert_eq!(busiest("[N/A]\n", ""), None);
        let marker = "\"Device Utilization %\"=";
        let output = r#"{"Tiler Utilization %"=90,"Device Utilization %"=41,"x"=1}"#;
        assert_eq!(busiest(output, marker), Some(41));
        assert_eq!(busiest("", marker), None);
    }

    #[test]
    fn a_gpu_that_reported_once_is_asked_again_after_a_failure() {
        let mut readings = vec![];
        let failure = || Err(anyhow::anyhow!("timed out"));
        let gpu = Gpu::Untried.record(&mut readings, failure());
        assert_eq!(gpu, Gpu::Unsupported);
        let gpu = Gpu::Untried.record(&mut readings, Ok(40));
        assert_eq!(gpu, Gpu::Reporting);
        let gpu = gpu.record(&mut readings, failure());
        let gpu = gpu.record(&mut readings, failure());
        assert_eq!((gpu, readings.len()), (Gpu::Failing, 0));
        assert_eq!(gpu.record(&mut readings, Ok(50)), Gpu::Reporting);
        assert_eq!(readings, [50]);
    }

    #[test]
    fn only_running_sessions_and_jobs_have_a_trusted_process_id() {
        let folder = tempfile::tempdir().unwrap();
        let (sender, _receiver) = mpsc::channel();
        let (host, _events) = test_host(folder.path(), ExitsWhenTold(sender));
        let session = |id, state: &str| {
            let owner = folder.path().join("sessions").join(format!("{id}"));
            std::fs::create_dir_all(&owner).unwrap();
            std::fs::write(owner.join("owner.pid"), format!("{id}")).unwrap();
            Session {
                awaits: Some(false),
                seen: false,
                id: SurfaceId(id),
                icon: deck_protocol::SurfaceIcon::Terminal,
                title: String::new(),
                directory: String::new(),
                project: None,
                state: state.into(),
            }
        };
        let sessions = [session(8, "running"), session(9, "ended")];
        let job = |id: &str, pid: &str, state: &str| {
            std::fs::write(host.work.jobs.pid_file(id), pid).unwrap();
            Job {
                service: false,
                launched: true,
                invocation: None,
                finished: None,
                // Started outside any session.
                origin: None,
                description: None,
                id: id.into(),
                program: String::new(),
                arguments: String::new(),
                project: String::new(),
                started: 0,
                state: state.into(),
                exit: None,
            }
        };
        let jobs = [job("build", "10", "running"), job("old", "11", "succeeded")];
        assert_eq!(
            host.roots(&sessions, &jobs),
            Roots::from([
                (Pid::from_u32(8), Owner::Session(SurfaceId(8))),
                (Pid::from_u32(10), Owner::Job("build".into())),
            ])
        );
    }

    #[test]
    fn a_reader_that_failed_shows_nothing_and_is_replaced_later() {
        let (stop, _) = mpsc::channel();
        let (_, done) = mpsc::channel();
        let shared = Arc::new(Mutex::new(Shared {
            load: Some(Load::default()),
            roots: Roots::new(),
            asked: Instant::now(),
        }));
        let sampler = Sampler(Mutex::new(Some(Worker {
            shared: shared.clone(),
            stop,
            done,
        })));
        let asked = Instant::now().checked_sub(UNWATCHED * 2 / 3).unwrap();
        lock(&shared).asked = asked;
        assert_eq!(sampler.read(Roots::new()).unwrap(), None);
        assert_eq!(lock(&shared).asked, asked);
        lock(&shared).asked = asked.checked_sub(Duration::from_secs(5)).unwrap();
        assert_eq!(sampler.read(Roots::new()).unwrap(), None);
        let worker = lock(&sampler.0);
        assert!(!Arc::ptr_eq(&worker.as_ref().unwrap().shared, &shared));
    }

    #[test]
    fn readings_start_when_asked_and_find_this_process() {
        let sampler = Sampler::default();
        let me = sysinfo::get_current_pid().unwrap();
        let roots = || Roots::from([(me, Owner::Session(SurfaceId(1)))]);
        assert_eq!(sampler.read(roots()).unwrap(), None);
        let deadline = Instant::now() + Duration::from_secs(20);
        let load = loop {
            if let Some(load) = sampler.read(roots()).unwrap() {
                break load;
            }
            assert!(Instant::now() < deadline, "no readings");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(load.cpu.len(), 1);
        assert!(load.memory.used > 0 && load.memory.used <= load.memory.total);
        assert!(load.disk.used > 0 && load.disk.used <= load.disk.total);
        assert_eq!(load.usage[0].owner, Owner::Session(SurfaceId(1)));
        assert!(load.usage[0].memory > 0);
    }
}

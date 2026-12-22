//! `cargo xtask dev` and `cargo xtask install`: running Deck while
//! developing Deck.
//!
//! The everyday Deck runs from an installed copy in its state folder, so
//! building in `target/` never touches the binaries it runs (Windows will not
//! replace a running executable at all). A dev instance runs from
//! `target/debug` beside it, with its own state folder, port and window
//! title, so a change can be built, run and looked at without disturbing the
//! Deck it is being developed in.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use deck_protocol::paths;

use crate::{CommandResult, Outcome, UsageError, cargo, repo_root};

/// The dev instance's address: the everyday one's port plus one.
const DEV_ADDRESS: &str = "127.0.0.1:7712";

/// How long a stopped instance may take to exit. The supervisor gives its
/// host and windows 12 s before it ends them, so this must be longer.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

struct Instance {
    /// The folder `deck-client` and `deck-host` are started from.
    binaries: PathBuf,
    /// `DECK_STATE_DIR` for the instance, or `None` for the default.
    state_dir: Option<PathBuf>,
    /// `DECK_INSTANCE`, which names its window.
    name: Option<&'static str>,
    address: &'static str,
    /// Whether the client opens on the private display (`x11.rs`) rather
    /// than the owner's desktop.
    #[cfg(target_os = "linux")]
    private_display: bool,
}

impl Instance {
    fn dev() -> Self {
        Self {
            binaries: repo_root().join("target").join("debug"),
            state_dir: Some(repo_root().join("tmp").join("dev-state")),
            name: Some("dev"),
            address: DEV_ADDRESS,
            #[cfg(target_os = "linux")]
            private_display: true,
        }
    }

    fn network() -> Self {
        let mut instance = Self::dev();
        instance.state_dir = Some(repo_root().join("tmp/dev-state/network"));
        instance
    }

    fn installed() -> Result<Self, UsageError> {
        #[cfg(target_os = "macos")]
        let binaries = crate::macos_bundle::executables()?;
        #[cfg(not(target_os = "macos"))]
        let binaries = install_dir()?;
        Ok(Self {
            binaries,
            state_dir: None,
            name: None,
            address: deck_protocol::DEFAULT_ADDRESS,
            #[cfg(target_os = "linux")]
            private_display: false,
        })
    }

    fn state_dir(&self) -> Result<PathBuf, UsageError> {
        match &self.state_dir {
            Some(directory) => Ok(directory.clone()),
            None => paths::state_dir().map_err(|error| UsageError(format!("{error:#}"))),
        }
    }
}

fn install_dir() -> Result<PathBuf, UsageError> {
    Ok(paths::state_dir()
        .map_err(|error| UsageError(format!("{error:#}")))?
        .join("bin"))
}

fn executable(folder: &Path, name: &str) -> PathBuf {
    folder.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

pub(crate) fn test_ui(arguments: &[String]) -> CommandResult {
    if !arguments.is_empty() {
        return Err(UsageError("test-ui takes no arguments".to_owned()));
    }
    run_ui(None)
}

pub(crate) fn fuzz(arguments: &[String]) -> CommandResult {
    let [seed, rounds] = arguments else {
        return Err(UsageError("fuzz takes a seed and round count".to_owned()));
    };
    let seed = seed
        .parse::<u64>()
        .map_err(|_| UsageError("expected a numeric seed".to_owned()))?;
    let rounds = rounds
        .parse::<std::num::NonZeroU32>()
        .map_err(|_| UsageError("expected a positive round count".to_owned()))?
        .get();
    let status = cargo_for_build()
        .current_dir(repo_root())
        .env(
            "DECK_TEST_REPORTS",
            repo_root().join("tmp/ui-state/crashes"),
        )
        .env("DECK_INSTANCE", "fuzz")
        .args([
            "test",
            "-p",
            "deck-host",
            "--features",
            "test-support",
            "--test",
            "end_to_end",
            "--",
            "fuzz_",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("DECK_FUZZ_SEED", seed.to_string())
        .env("DECK_FUZZ_ROUNDS", rounds.to_string())
        .status()
        .map_err(|error| UsageError(format!("running host fuzz tests: {error}")))?;
    if !status.success() {
        eprintln!("Host crash reports are in tmp/ui-state/crashes");
        return Ok(Outcome::Failed);
    }
    run_ui(Some((seed, rounds)))
}

fn run_ui(fuzz: Option<(u64, u32)>) -> CommandResult {
    let mut command = cargo_for_build();
    if let Some((seed, rounds)) = fuzz {
        command
            .env("DECK_FUZZ_SEED", seed.to_string())
            .env("DECK_FUZZ_ROUNDS", rounds.to_string());
    }
    command
        .env("DECK_STATE_DIR", repo_root().join("tmp/ui-state"))
        .env(
            "DECK_INSTANCE",
            if fuzz.is_some() { "fuzz" } else { "test" },
        )
        .current_dir(repo_root())
        .args([
            "run",
            "-p",
            "deck-client",
            "--features",
            "test-support",
            "--",
            "--test-ui",
        ]);
    #[cfg(target_os = "linux")]
    use_private_display(&Instance::dev(), &mut command)?;
    let status = command
        .status()
        .map_err(|error| UsageError(format!("running the UI test: {error}")))?;
    Ok(if status.success() {
        Outcome::Passed
    } else {
        eprintln!("UI crash reports are in tmp/ui-state/crashes");
        Outcome::Failed
    })
}

pub(crate) fn dev(arguments: &[String]) -> CommandResult {
    let instance = match arguments {
        [] => Instance::dev(),
        [flag] if flag == "--network" => Instance::network(),
        [flag] if flag == "--stop" => {
            let instance = Instance::dev();
            stop(&instance)?;
            stop(&Instance::network())?;
            // Only here: a restart keeps the display, which costs nothing
            // while idle and is ready at once.
            #[cfg(target_os = "linux")]
            stop_private_display(&instance)?;
            println!("dev: stopped");
            return Ok(Outcome::Passed);
        }
        _ => return Err(UsageError("dev takes --network or --stop".to_owned())),
    };
    // Stopped before building: on Windows a running dev host holds its
    // executable, and the build could not replace it.
    stop(&Instance::dev())?;
    stop(&Instance::network())?;
    if build(false)? == Outcome::Failed {
        return Ok(Outcome::Failed);
    }
    install_docs(&instance)?;
    start(&instance)?;
    println!(
        "dev: started from {}, state in {}; `cargo xtask screenshot --dev` shows it",
        instance.binaries.display(),
        instance.state_dir()?.display()
    );
    Ok(Outcome::Passed)
}

fn release_dir() -> PathBuf {
    // The nested Cargo command runs from repo_root, even from a subdirectory.
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .or_else(|| std::env::var_os("CARGO_BUILD_TARGET_DIR"))
        .unwrap_or_else(|| "target".into());
    repo_root().join(target).join("release")
}

pub(crate) fn install(arguments: &[String]) -> CommandResult {
    let restart = match arguments {
        [] => false,
        [flag] if flag == "--restart" => true,
        _ => return Err(UsageError("install takes nothing, or --restart".to_owned())),
    };
    if build(true)? == Outcome::Failed {
        return Ok(Outcome::Failed);
    }
    let built = release_dir();
    let folder = install_dir()?;
    std::fs::create_dir_all(&folder)
        .map_err(|error| UsageError(format!("could not create {}: {error}", folder.display())))?;
    #[cfg(target_os = "macos")]
    crate::macos_bundle::install(&built, &folder)?;
    #[cfg(not(target_os = "macos"))]
    {
        for name in ["deck-client", "deck-host", "deck"] {
            replace_executable(&executable(&built, name), &executable(&folder, name))?;
        }
        if let Err(error) = prune_executables(&folder) {
            eprintln!("install: cleaning up old Deck executables: {error}");
        }
        #[cfg(windows)]
        for name in ["deck_client.pdb", "deck_host.pdb"] {
            std::fs::copy(built.join(name), folder.join(name))
                .map_err(|error| UsageError(format!("installing {name}: {error}")))?;
        }
        println!("install: Deck is in {}", folder.display());
    }
    #[cfg(target_os = "linux")]
    crate::linux_desktop::install(&executable(&folder, "deck-client"))?;
    let instance = Instance::installed()?;
    install_docs(&instance)?;
    let root = instance.state_dir()?;
    let config = serde_json::json!({"bin":instance.binaries,"source":repo_root(),"cargo":cargo()});
    paths::write_atomically(&root.join("install.json"), config.to_string().as_bytes())
        .map_err(|e| UsageError(e.to_string()))?;
    #[cfg(target_os = "macos")]
    let login = paths::macos_supervisor(&root).join("Contents/MacOS/deck-client");
    #[cfg(not(target_os = "macos"))]
    let login = executable(&instance.binaries, "deck-client");
    crate::login::install(&login)?;
    if restart {
        if supervised(&root)? {
            request_stop(&instance, false)?;
        } else {
            stop(&instance)?;
            start(&instance)?;
        }
        println!("install: restarted Deck");
    } else {
        println!("install: a running Deck keeps its old version until it restarts (--restart)");
    }
    Ok(Outcome::Passed)
}

/// Builds a release in the update worker's private directory. Never
/// touches the running installation or registers a login entry.
pub(crate) fn stage(arguments: &[String]) -> CommandResult {
    let [path] = arguments else {
        return Err(UsageError("stage requires an empty destination".into()));
    };
    #[cfg(target_os = "macos")]
    crate::macos_bundle::check_update()?;
    let folder = Path::new(path);
    std::fs::create_dir(folder).map_err(|e| UsageError(e.to_string()))?;
    if build(true)? == Outcome::Failed {
        return Ok(Outcome::Failed);
    }
    let built = release_dir();
    #[cfg(target_os = "macos")]
    crate::macos_bundle::assemble(&built, folder, &folder.join("Deck.app"))?;
    #[cfg(not(target_os = "macos"))]
    {
        for name in ["deck", "deck-host", "deck-client"] {
            replace_executable(&executable(&built, name), &executable(folder, name))?;
        }
        #[cfg(windows)]
        for name in ["deck_client.pdb", "deck_host.pdb"] {
            std::fs::copy(built.join(name), folder.join(name))
                .map_err(|e| UsageError(e.to_string()))?;
        }
    }
    copy_docs(&folder.join("docs"))?;
    Ok(Outcome::Passed)
}

fn install_docs(instance: &Instance) -> Result<(), UsageError> {
    copy_docs(&instance.state_dir()?.join("docs"))
}

fn copy_docs(target: &Path) -> Result<(), UsageError> {
    let copy = || -> std::io::Result<()> {
        std::fs::create_dir_all(target)?;
        for entry in std::fs::read_dir(repo_root().join("docs/agents"))? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                std::fs::copy(entry.path(), target.join(entry.file_name()))?;
            }
        }
        Ok(())
    };
    copy().map_err(|error| {
        UsageError(format!(
            "installing agent docs in {}: {error}",
            target.display()
        ))
    })
}

fn cargo_for_build() -> Command {
    let mut command = Command::new(cargo());
    if let Ok(output) = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(repo_root())
        .output()
        && output.status.success()
    {
        command.env(
            "DECK_REVISION",
            String::from_utf8_lossy(&output.stdout).trim(),
        );
    }
    // Tree and blob hashes of the code a session process runs. An update
    // that leaves them alone leaves running sessions current.
    if let Ok(output) = Command::new("git")
        .args([
            "rev-parse",
            "HEAD:crates/deck-host/src/session",
            "HEAD:crates/deck-host/src/session.rs",
            "HEAD:crates/deck-host/src/agents.rs",
            "HEAD:crates/deck-host/src/starter.rs",
            "HEAD:crates/deck-protocol/src/live",
            "HEAD:crates/deck-protocol/src/live.rs",
        ])
        .current_dir(repo_root())
        .output()
        && output.status.success()
    {
        let source = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|hash| hash.get(..12).unwrap_or(hash))
            .collect::<Vec<_>>()
            .join("-");
        command.env("DECK_SESSION_SOURCE", source);
    }
    command
}

fn build(release: bool) -> Result<Outcome, UsageError> {
    let mut command = cargo_for_build();
    command.arg("build");
    if release {
        // Both install and update build on the machine that runs these binaries.
        command.args([
            "--release",
            "--config",
            "build.rustflags=['-Ctarget-cpu=native']",
            "-p",
            "deck-client",
            "-p",
            "deck-host",
            "-p",
            "deck",
        ]);
    } else {
        // Match cargo build. Omitting xtask changes shared Windows and Linux
        // features, rebuilding the UI stack even with no source changes.
        command.arg("--workspace");
    }
    let status = command
        .current_dir(repo_root())
        .status()
        .map_err(|error| UsageError(format!("could not run cargo build: {error}")))?;
    Ok(if status.success() {
        Outcome::Passed
    } else {
        Outcome::Failed
    })
}

/// Puts a new executable in place of one that may be running. A running
/// executable cannot be overwritten on Windows, but it can be renamed: the
/// old one moves aside, keeps running, and is deleted by a later install.
/// macOS replaces the whole bundle instead (`macos_bundle.rs`).
#[cfg(not(target_os = "macos"))]
fn replace_executable(source: &Path, target: &Path) -> Result<(), UsageError> {
    let aside = target.with_added_extension(format!("{}.old", std::process::id()));
    if target.exists() {
        std::fs::rename(target, &aside).map_err(|error| {
            UsageError(format!(
                "could not move {} aside: {error}",
                target.display()
            ))
        })?;
    }
    std::fs::copy(source, target).map_err(|error| {
        UsageError(format!(
            "could not copy {} to {}: {error}",
            source.display(),
            target.display()
        ))
    })?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn prune_executables(folder: &Path) -> std::io::Result<()> {
    if !folder.symlink_metadata()?.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        let Some((_, pid)) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".old"))
            .and_then(|name| name.rsplit_once('.'))
        else {
            continue;
        };
        let Ok(pid) = pid.parse::<std::num::NonZeroU32>() else {
            continue;
        };
        if ["deck", "deck-client", "deck-host"]
            .iter()
            .any(|name| executable(folder, name).with_added_extension(format!("{pid}.old")) == path)
            && entry.file_type()?.is_file()
            && let Err(error) = std::fs::remove_file(&path)
        {
            eprintln!("install: keeping {}: {error}", path.display());
        }
    }
    Ok(())
}

/// Starts the instance's client, detached so that it outlives this command.
/// The client starts its host.
fn start(instance: &Instance) -> Result<(), UsageError> {
    let client = executable(&instance.binaries, "deck-client");
    let mut command = Command::new(&client);
    command
        .arg("--service")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in [
        "DECK_SESSION_ID",
        "DECK_PROJECT",
        "DECK_WORKTREE",
        "DECK_MACHINE",
        "DECK_DOCS",
        "DECK_NETWORK_DEV",
    ] {
        command.env_remove(name);
    }
    for key in deck_protocol::resources::inherited_keys() {
        command.env_remove(key);
    }
    command.env("DECK_ADDRESS", instance.address);
    if instance.state_dir == Instance::network().state_dir {
        command.env("DECK_NETWORK_DEV", "1");
    }
    match &instance.state_dir {
        Some(directory) => command.env("DECK_STATE_DIR", directory),
        None => command.env_remove("DECK_STATE_DIR"),
    };
    match instance.name {
        Some(name) => command.env("DECK_INSTANCE", name),
        None => command.env_remove("DECK_INSTANCE"),
    };
    #[cfg(target_os = "linux")]
    if instance.private_display {
        use_private_display(&Instance::dev(), &mut command)?;
    }
    // Leaving this command's job keeps Deck alive when whatever ran the
    // command ends its whole job; a job that forbids leaving refuses the
    // start, and Deck then starts inside it.
    detach(&mut command, true);
    if command.spawn().is_ok() {
        return Ok(());
    }
    detach(&mut command, false);
    command
        .spawn()
        .map_err(|error| UsageError(format!("could not start {}: {error}", client.display())))?;
    Ok(())
}

/// Points the client at the instance's private Xvfb, starting it if it is
/// not running. The host the client starts, and every terminal in it,
/// inherit that display too, so a GUI program run in a dev terminal opens
/// there and not on the owner's desktop.
#[cfg(target_os = "linux")]
fn use_private_display(instance: &Instance, command: &mut Command) -> Result<(), UsageError> {
    use crate::x11::{DEV_DISPLAY, LAVAPIPE_ICD, start_xvfb};
    if !Path::new(LAVAPIPE_ICD).is_file() {
        return Err(UsageError(format!(
            "{LAVAPIPE_ICD} is missing: the dev instance renders with lavapipe \
             (install mesa-vulkan-drivers)"
        )));
    }
    let state = instance.state_dir()?;
    if running_xvfb(&state).is_none() {
        // Something else on the display would get Deck's window and every
        // click meant for it.
        if x11rb::connect(Some(DEV_DISPLAY)).is_ok() {
            return Err(UsageError(format!(
                "X display {DEV_DISPLAY} is served by something other than the dev Xvfb"
            )));
        }
        std::fs::create_dir_all(&state).map_err(|error| {
            UsageError(format!("could not create {}: {error}", state.display()))
        })?;
        let pid = start_xvfb(DEV_DISPLAY, &state.join("xvfb.log"))?;
        paths::write_atomically(&state.join("xvfb.pid"), pid.to_string().as_bytes())
            .map_err(|error| UsageError(format!("{error:#}")))?;
    }
    command
        .env("DISPLAY", DEV_DISPLAY)
        // GPUI prefers Wayland whenever it can reach a compositor.
        .env_remove("WAYLAND_DISPLAY")
        .env("VK_DRIVER_FILES", LAVAPIPE_ICD);
    Ok(())
}

/// The process id of the instance's private Xvfb, if it is running.
#[cfg(target_os = "linux")]
fn running_xvfb(state: &Path) -> Option<u32> {
    let pid = std::fs::read_to_string(state.join("xvfb.pid"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    process_is(pid, "Xvfb").then_some(pid)
}

#[cfg(target_os = "linux")]
fn stop_private_display(instance: &Instance) -> Result<(), UsageError> {
    let Some(pid) = running_xvfb(&instance.state_dir()?) else {
        return Ok(());
    };
    let status = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .map_err(|error| UsageError(format!("could not stop Xvfb: {error}")))?;
    if !status.success() {
        return Err(UsageError(format!(
            "could not stop Xvfb (process {pid}): {status}"
        )));
    }
    Ok(())
}

/// Workspace titles can also belong to an unrelated application. Verify
/// ownership before capturing the window or sending it any input.
#[cfg(windows)]
pub(crate) fn client_window(
    title: &str,
) -> Result<windows_sys::Win32::Foundation::HWND, UsageError> {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId};

    let wide_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: a lookup by a NUL-terminated title; the result is checked.
    let window = unsafe {
        // Window sizes in physical pixels for both capture and input. A
        // failure means the process already chose its DPI awareness.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        FindWindowW(std::ptr::null(), wide_title.as_ptr())
    };
    if window.is_null() {
        return Err(UsageError(format!(
            "no window titled {title:?}: is the Deck client running?"
        )));
    }
    let mut pid = 0;
    // SAFETY: the handle was just looked up; the call writes only to pid.
    if unsafe { GetWindowThreadProcessId(window, &raw mut pid) } == 0
        || !process_is(pid, "deck-client")
    {
        return Err(UsageError(format!(
            "could not verify that {title:?} belongs to a Deck client"
        )));
    }
    Ok(window)
}

/// The display the dev tools act on for a window title. On Linux only the
/// dev instance is reachable: `x11.rs` says why.
#[cfg(target_os = "linux")]
pub(crate) fn dev_display(title: &str) -> Result<&'static str, UsageError> {
    if !crate::is_dev_window(title) {
        return Err(UsageError(
            "on Linux only the dev instance can be seen and driven (pass --dev): a Wayland \
             desktop lets no program capture another's window or send it input"
                .to_owned(),
        ));
    }
    if running_xvfb(&Instance::dev().state_dir()?).is_none() {
        return Err(UsageError(
            "the dev instance's display is not running: start it with `cargo xtask dev`".to_owned(),
        ));
    }
    Ok(crate::x11::DEV_DISPLAY)
}

#[cfg(windows)]
fn detach(command: &mut Command, leave_job: bool) {
    use std::os::windows::process::CommandExt as _;
    // No console, and its own process group.
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let job = if leave_job {
        CREATE_BREAKAWAY_FROM_JOB
    } else {
        0
    };
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | job);
}

#[cfg(not(windows))]
fn detach(command: &mut Command, _leave_job: bool) {
    use std::os::unix::process::CommandExt as _;
    command.process_group(0);
}

fn supervised(root: &Path) -> Result<bool, UsageError> {
    let lock = root.join("host/service.lock");
    if !lock.exists() {
        return Ok(false);
    }
    let file = std::fs::File::options()
        .write(true)
        .open(lock)
        .map_err(|e| UsageError(e.to_string()))?;
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(e) => Err(UsageError(e.to_string())),
    }
}

fn request_stop(instance: &Instance, full: bool) -> Result<(), UsageError> {
    let mut command = Command::new(executable(&instance.binaries, "deck"));
    command
        .env("DECK_STATE_DIR", instance.state_dir()?)
        .env("DECK_ADDRESS", instance.address)
        .env_remove("DECK_NETWORK_DEV")
        .env_remove("DECK_SESSION_ID");
    if instance.state_dir == Instance::network().state_dir {
        command.env("DECK_NETWORK_DEV", "1");
    }
    if full {
        command.args(["shutdown", "--force"]);
    } else {
        command.arg("restart");
    }
    let status = command.status().map_err(|e| UsageError(e.to_string()))?;
    if !status.success() {
        return Err(UsageError("Deck refused the shutdown request".into()));
    }
    Ok(())
}

/// Stops the instance's client and host, found by the process ids they
/// recorded. A recorded id whose process is gone, or now belongs to another
/// program, is ignored: ids are reused, and stopping a stranger would be far
/// worse than leaving a stale file.
fn stop(instance: &Instance) -> Result<(), UsageError> {
    let state = instance.state_dir()?;
    if supervised(&state)? {
        request_stop(instance, true)?;
        let deadline = Instant::now() + STOP_TIMEOUT;
        while supervised(&state)? {
            if Instant::now() >= deadline {
                return Err(UsageError("the development service did not stop".into()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        return Ok(());
    }
    for (pid_file, name) in [
        (state.join("client").join("client.pid"), "deck-client"),
        (state.join("host").join("host.pid"), "deck-host"),
    ] {
        let Ok(text) = std::fs::read_to_string(&pid_file) else {
            continue;
        };
        let Ok(pid) = text.trim().parse::<u32>() else {
            continue;
        };
        if !process_is(pid, name) {
            continue;
        }
        kill_process(pid)?;
        let deadline = Instant::now() + STOP_TIMEOUT;
        while process_is(pid, name) {
            if Instant::now() >= deadline {
                return Err(UsageError(format!(
                    "{name} (process {pid}) did not exit within {} s",
                    STOP_TIMEOUT.as_secs()
                )));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

/// Whether a process id belongs to a running program of this name.
fn process_is(pid: u32, name: &str) -> bool {
    let output = if cfg!(windows) {
        Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
    } else {
        Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
    };
    output.is_ok_and(|output| {
        if !output.status.success() {
            return false;
        }
        let listing = String::from_utf8_lossy(&output.stdout);
        process_matches(listing.trim(), name)
    })
}

fn process_matches(listing: &str, name: &str) -> bool {
    if cfg!(windows) {
        // tasklist /FO CSV puts the quoted image name first.
        let Some((image, _)) = listing
            .strip_prefix('"')
            .and_then(|line| line.split_once("\","))
        else {
            return false;
        };
        image.eq_ignore_ascii_case(&format!("{name}.exe"))
            || image.eq_ignore_ascii_case(&format!("{name}.exe.old"))
    } else {
        // macOS ps can include the full executable path.
        Path::new(listing)
            .file_name()
            .is_some_and(|file| file == name)
    }
}

/// A restart must never kill session owners or unrelated descendants.
fn kill_process(pid: u32) -> Result<(), UsageError> {
    let status = if cfg!(windows) {
        Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdout(Stdio::null())
            .status()
    } else {
        Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
    };
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(UsageError(format!(
            "could not stop process {pid}: {status}"
        ))),
        Err(error) => Err(UsageError(format!("could not stop process {pid}: {error}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn install_prunes_only_deck_executables_with_numeric_backup_suffixes() {
        let root = tempfile::tempdir().unwrap();
        let host = executable(root.path(), "deck-host");
        let old = host.with_added_extension("123.old");
        let other = executable(root.path(), "other").with_added_extension("123.old");
        let manual = host.with_added_extension("manual.old");
        let directory = host.with_added_extension("456.old");
        for file in [&host, &old, &other, &manual] {
            std::fs::write(file, []).unwrap();
        }
        std::fs::create_dir(&directory).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            let _running = std::fs::File::options()
                .read(true)
                .share_mode(0)
                .open(&old)
                .unwrap();
            prune_executables(root.path()).unwrap();
            assert!(old.exists());
        }
        prune_executables(root.path()).unwrap();
        assert!(!old.exists());
        assert!(host.exists() && other.exists() && manual.exists() && directory.exists());
    }

    #[test]
    fn a_substring_of_the_process_name_is_not_a_match() {
        assert!(!process_is(std::process::id(), "xtas"));
        let listing = if cfg!(windows) {
            r#""deck-host.exe","1234","Console""#
        } else {
            "/path with spaces/deck-host"
        };
        assert!(process_matches(listing, "deck-host"));
        assert!(!process_matches(listing, "deck"));
    }
}

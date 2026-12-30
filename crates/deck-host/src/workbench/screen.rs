//! Keep this machine's screen on, and so unlocked, while Deck runs and it
//! has mains power, and dim it while nobody uses it. Agents test programs
//! here, and cannot see or click a window behind a lock screen.
//!
//! A process of its own holds the request and the brightness. It ends when
//! its input closes, which the system does however the host ends, so a
//! crashed host never leaves a dim screen behind.
use super::{Host, read, release, save};
use anyhow::Context as _;
use deck_protocol::paths;
use serde::{Deserialize, Serialize};
use std::{
    io::Read as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

#[cfg_attr(windows, path = "screen/windows.rs")]
#[cfg_attr(target_os = "macos", path = "screen/macos.rs")]
mod platform;

/// How soon plugging in or unplugging takes effect.
const POWER_INTERVAL: Duration = Duration::from_secs(20);
/// How soon a changed setting takes effect.
const SETTING_INTERVAL: Duration = Duration::from_secs(2);
const RESTART_DELAY: Duration = Duration::from_mins(1);
const IDLE: Duration = Duration::from_mins(5);
const IDLE_CHECK: Duration = Duration::from_secs(2);
/// A dim screen must brighten as soon as someone touches the machine.
const WAKE_CHECK: Duration = Duration::from_millis(100);
/// Low enough to spare the backlight. Any lower looks like a broken screen.
const DIM: f32 = 0.25;

#[derive(Serialize, Deserialize)]
struct Setting {
    enabled: bool,
}

impl Default for Setting {
    fn default() -> Self {
        Self { enabled: true }
    }
}

fn setting(folder: &Path) -> PathBuf {
    folder.join("keep-awake.json")
}

impl Host {
    /// Whether the screen is kept awake, after changing it if asked to.
    pub(super) fn keep_awake(&self, change: Option<bool>) -> anyhow::Result<bool> {
        let path = setting(&self.folder);
        if let Some(enabled) = change {
            save(&path, &Setting { enabled })?;
            return Ok(enabled);
        }
        Ok(read::<Setting>(&path)?.enabled)
    }
}

pub(super) fn start(host: &Arc<Host>) -> anyhow::Result<()> {
    // A development or test host must not change the developer's screen.
    if !release::supervised(host.folder.parent().context("missing state folder")?) {
        return Ok(());
    }
    let host = Arc::clone(host);
    std::thread::Builder::new()
        .name("screen-awake".into())
        .spawn(move || {
            let mut child: Option<Child> = None;
            let mut retry = Instant::now();
            let mut failed = false;
            while !host.work.stopping.load(Ordering::Acquire) {
                let result = supervise(&host, &mut child, &mut retry);
                if let Err(error) = &result
                    && !failed
                {
                    tracing::warn!("cannot keep the screen awake: {error:#}");
                }
                failed = result.is_err();
                std::thread::sleep(SETTING_INTERVAL);
            }
        })?;
    Ok(())
}

fn supervise(host: &Host, child: &mut Option<Child>, retry: &mut Instant) -> anyhow::Result<()> {
    if let Some(process) = child
        && let Some(status) = process.try_wait()?
    {
        // One that was asked to end has no input left.
        if process.stdin.is_some() {
            tracing::warn!(%status, "the screen process ended");
            *retry = Instant::now() + RESTART_DELAY;
        }
        *child = None;
    }
    let enabled = host.keep_awake(None)?;
    match child {
        Some(process) if !enabled => drop(process.stdin.take()),
        None if enabled && Instant::now() >= *retry => {
            *retry = Instant::now() + RESTART_DELAY;
            let mut command = Command::new(std::env::current_exe()?);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt as _;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                command.creation_flags(CREATE_NO_WINDOW);
            }
            *child = Some(
                command
                    .arg("--screen")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .context("starting the screen process")?,
            );
        }
        _ => {}
    }
    Ok(())
}

/// The screen process: runs until the host closes its input.
pub(crate) fn run() -> anyhow::Result<()> {
    deck_crash::init_log("screen");
    let (sender, ended) = mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("screen-input".into())
        .spawn(move || {
            // Nothing is ever written. Either outcome means the host is gone.
            if let Err(error) = std::io::stdin().read(&mut [0]) {
                tracing::warn!(%error, "waiting for the host");
            }
            drop(sender);
        })?;
    let mut dimmer = Dimmer::new(platform::Screen, &paths::host_dir()?)?;
    let mut request = platform::Request::default();
    let mut plugged = false;
    let mut power_check = Instant::now();
    let mut failed = false;
    loop {
        let mut step = || -> anyhow::Result<()> {
            if Instant::now() >= power_check {
                power_check = Instant::now() + POWER_INTERVAL;
                plugged = platform::plugged_in()?;
                request.set(plugged)?;
                dimmer.hold()?;
            }
            // Without mains power the system turns the screen off itself.
            dimmer.update(plugged && platform::idle()? >= IDLE)
        };
        let result = step();
        if let Err(error) = &result
            && !failed
        {
            tracing::warn!("cannot look after the screen: {error:#}");
        }
        failed = result.is_err();
        let wait = if dimmer.saved.is_some() {
            WAKE_CHECK
        } else {
            IDLE_CHECK
        };
        if ended.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
            break;
        }
    }
    let restored = dimmer.update(false);
    request.set(false)?;
    restored
}

/// A screen's brightness, from 0 to 1.
trait Brightness {
    /// None when it has no brightness a program can set.
    fn get(&self) -> anyhow::Result<Option<f32>>;
    fn set(&self, level: f32) -> anyhow::Result<()>;
}

struct Dimmer<B> {
    screen: B,
    /// Holds the level to restore while the screen is dim, for the next
    /// start should this process be killed or the machine lose power.
    path: PathBuf,
    saved: Option<f32>,
}

impl<B: Brightness> Dimmer<B> {
    fn new(screen: B, folder: &Path) -> anyhow::Result<Self> {
        let path = folder.join("dimmed.json");
        let saved: Option<f32> = read(&path).unwrap_or_else(|error| {
            tracing::warn!("cannot restore an earlier brightness: {error:#}");
            None
        });
        let mut dimmer = Self {
            screen,
            path,
            saved: saved.filter(|level| (0. ..=1.).contains(level)),
        };
        // A brighter screen was already turned up by hand.
        if dimmer.saved.is_some()
            && let Some(level) = dimmer.screen.get()?
            && level > DIM + 0.01
        {
            dimmer.forget()?;
        }
        Ok(dimmer)
    }

    fn update(&mut self, dim: bool) -> anyhow::Result<()> {
        match self.saved {
            None if dim => {
                let Some(level) = self.screen.get()? else {
                    return Ok(());
                };
                if level <= DIM {
                    return Ok(());
                }
                // Before dimming, so that no moment exists in which a kill
                // would lose the level.
                save(&self.path, &level)?;
                self.saved = Some(level);
                self.screen.set(DIM)
            }
            Some(level) if !dim => {
                self.screen.set(level)?;
                self.forget()
            }
            _ => Ok(()),
        }
    }

    /// Dims the screen again after the system brightened it, as seen on a
    /// Mac whose host had just restarted. Someone who turns it up also makes
    /// input, which ends the dimming.
    fn hold(&self) -> anyhow::Result<()> {
        if self.saved.is_some()
            && let Some(level) = self.screen.get()?
            && level > DIM + 0.01
        {
            self.screen.set(DIM)?;
        }
        Ok(())
    }

    fn forget(&mut self) -> anyhow::Result<()> {
        self.saved = None;
        match std::fs::remove_file(&self.path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).context("forgetting the restored brightness")
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    impl Brightness for &Cell<Option<f32>> {
        fn get(&self) -> anyhow::Result<Option<f32>> {
            Ok(Cell::get(self))
        }
        fn set(&self, level: f32) -> anyhow::Result<()> {
            Cell::set(self, Some(level));
            Ok(())
        }
    }

    #[test]
    fn a_dimmed_screen_gets_its_brightness_back_even_after_a_kill() {
        let folder = tempfile::tempdir().unwrap();
        let screen = Cell::new(Some(0.86));
        let start = || Dimmer::new(&screen, folder.path()).unwrap();
        let mut dimmer = start();
        dimmer.update(true).unwrap();
        dimmer.update(true).unwrap();
        assert_eq!(screen.get(), Some(DIM));
        dimmer.update(false).unwrap();
        assert_eq!(screen.get(), Some(0.86));

        dimmer.update(true).unwrap();
        drop(dimmer);
        assert_eq!(screen.get(), Some(DIM));
        let mut dimmer = start();
        dimmer.update(false).unwrap();
        assert_eq!(screen.get(), Some(0.86));

        // Turned up by hand after a kill.
        dimmer.update(true).unwrap();
        drop(dimmer);
        screen.set(Some(0.6));
        start().update(false).unwrap();
        assert_eq!(screen.get(), Some(0.6));
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_dimmed_screen_the_system_brightened_is_dimmed_again() {
        let folder = tempfile::tempdir().unwrap();
        let screen = Cell::new(Some(0.86));
        let mut dimmer = Dimmer::new(&screen, folder.path()).unwrap();
        dimmer.hold().unwrap();
        assert_eq!(screen.get(), Some(0.86));
        dimmer.update(true).unwrap();
        screen.set(Some(1.));
        dimmer.hold().unwrap();
        assert_eq!(screen.get(), Some(DIM));
        dimmer.update(false).unwrap();
        assert_eq!(screen.get(), Some(0.86));
    }

    #[test]
    fn a_dark_screen_or_one_without_a_brightness_is_left_alone() {
        let folder = tempfile::tempdir().unwrap();
        for level in [None, Some(0.1)] {
            let screen = Cell::new(level);
            let mut dimmer = Dimmer::new(&screen, folder.path()).unwrap();
            dimmer.update(true).unwrap();
            dimmer.update(false).unwrap();
            assert_eq!(screen.get(), level);
        }
    }

    #[test]
    fn the_setting_is_on_until_turned_off_and_a_paired_machine_can_change_it() {
        use deck_protocol::control::{Command, Reply};
        let folder = tempfile::tempdir().unwrap();
        let (host, _events) =
            crate::tests::test_host(folder.path(), crate::starter::ProgramStarter);
        for (change, expected) in [
            (None, true),
            (Some(false), false),
            (None, false),
            (Some(true), true),
        ] {
            let reply = host.command(Some("peer"), Command::KeepAwake(change));
            assert!(matches!(reply, Ok(Reply::KeepAwake(on)) if on == expected));
        }
    }

    #[test]
    fn the_screen_request_can_be_made_repeated_and_withdrawn() {
        platform::plugged_in().unwrap();
        platform::idle().unwrap();
        let mut request = platform::Request::default();
        request.set(true).unwrap();
        request.set(true).unwrap();
        // Windows lists requests only to administrators.
        #[cfg(target_os = "macos")]
        {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let output = Command::new("/usr/bin/pmset")
                    .args(["-g", "assertions"])
                    .output()
                    .unwrap();
                let listed = String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                    line.contains("PreventUserIdleDisplaySleep") && line.contains("caffeinate")
                });
                if listed {
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        request.set(false).unwrap();
        request.set(false).unwrap();
    }
}

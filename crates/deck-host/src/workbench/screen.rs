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
const DIM: f32 = 0.1;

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
    // The host may only be restarting.
    let ended = request.end();
    restored.and(ended)
}

/// A screen's brightness, from 0 to 1.
trait Brightness {
    /// None when it has no brightness a program can set.
    fn get(&self) -> anyhow::Result<Option<f32>>;
    fn set(&self, level: f32) -> anyhow::Result<()>;
    /// Whether the system adjusts the brightness to the light in the room.
    /// False where Deck cannot pause that.
    fn automatic(&self) -> anyhow::Result<bool> {
        Ok(false)
    }
    fn set_automatic(&self, _on: bool) -> anyhow::Result<()> {
        Ok(())
    }
}

/// What to restore when the dimming ends.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(from = "Stored")]
struct Saved {
    level: f32,
    automatic: bool,
}

/// The first releases saved the level alone.
#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Level(f32),
    Both { level: f32, automatic: bool },
}

impl From<Stored> for Saved {
    fn from(stored: Stored) -> Self {
        let (level, automatic) = match stored {
            Stored::Level(level) => (level, false),
            Stored::Both { level, automatic } => (level, automatic),
        };
        Self { level, automatic }
    }
}

struct Dimmer<B> {
    screen: B,
    /// Holds what to restore while the screen is dim, for the next
    /// start should this process be killed or the machine lose power.
    path: PathBuf,
    saved: Option<Saved>,
}

impl<B: Brightness> Dimmer<B> {
    fn new(screen: B, folder: &Path) -> anyhow::Result<Self> {
        let path = folder.join("dimmed.json");
        let saved: Option<Saved> = read(&path).unwrap_or_else(|error| {
            tracing::warn!("cannot restore an earlier brightness: {error:#}");
            None
        });
        let mut dimmer = Self {
            screen,
            path,
            saved: saved.filter(|saved| (0. ..=1.).contains(&saved.level)),
        };
        // A brighter screen was already turned up by hand.
        if let Some(saved) = dimmer.saved
            && let Some(level) = dimmer.screen.get()?
            && level > DIM + 0.01
        {
            if saved.automatic {
                dimmer.screen.set_automatic(true)?;
            }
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
                let saved = Saved {
                    level,
                    automatic: self.screen.automatic()?,
                };
                save(&self.path, &saved)?;
                self.saved = Some(saved);
                // Otherwise macOS brightens the screen again whenever the
                // light in the room changes.
                if saved.automatic {
                    self.screen.set_automatic(false)?;
                }
                self.screen.set(DIM)
            }
            Some(saved) if !dim => {
                self.screen.set(saved.level)?;
                if saved.automatic {
                    self.screen.set_automatic(true)?;
                }
                self.forget()
            }
            _ => Ok(()),
        }
    }

    /// Dims the screen again if the system brightened it all the same.
    /// Someone who turns it up also makes input, which ends the dimming.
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

    #[derive(Default)]
    struct Adaptive {
        level: Cell<f32>,
        automatic: Cell<bool>,
    }

    impl Brightness for &Adaptive {
        fn get(&self) -> anyhow::Result<Option<f32>> {
            Ok(Some(self.level.get()))
        }
        fn set(&self, level: f32) -> anyhow::Result<()> {
            self.level.set(level);
            Ok(())
        }
        fn automatic(&self) -> anyhow::Result<bool> {
            Ok(self.automatic.get())
        }
        fn set_automatic(&self, on: bool) -> anyhow::Result<()> {
            self.automatic.set(on);
            Ok(())
        }
    }

    #[test]
    fn automatic_brightness_pauses_while_dim_and_returns_even_after_a_kill() {
        let folder = tempfile::tempdir().unwrap();
        for before in [true, false] {
            let screen = Adaptive::default();
            screen.level.set(0.9);
            screen.automatic.set(before);
            let start = || Dimmer::new(&screen, folder.path()).unwrap();
            let mut dimmer = start();
            for raised in [false, true] {
                dimmer.update(true).unwrap();
                assert!(!screen.automatic.get());
                drop(dimmer);
                if raised {
                    screen.level.set(0.6);
                }
                dimmer = start();
                dimmer.update(false).unwrap();
                assert_eq!(screen.automatic.get(), before);
            }
        }
    }

    #[test]
    fn a_level_saved_by_an_earlier_release_is_restored() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("dimmed.json"), "0.86").unwrap();
        let screen = Cell::new(Some(DIM));
        let mut dimmer = Dimmer::new(&screen, folder.path()).unwrap();
        dimmer.update(false).unwrap();
        assert_eq!(screen.get(), Some(0.86));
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
        request.end().unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_macs_screen_stays_on_while_the_host_restarts() {
        let mut request = platform::Request::default();
        request.set(true).unwrap();
        let mut bridge = request.bridge().unwrap().unwrap();
        let output = Command::new("/bin/ps")
            .args(["-o", "command=", "-p", &bridge.id().to_string()])
            .output()
            .unwrap();
        let running = bridge.try_wait().unwrap().is_none();
        bridge.kill().unwrap();
        bridge.wait().unwrap();
        request.set(false).unwrap();
        assert!(running);
        assert!(String::from_utf8_lossy(&output.stdout).contains("caffeinate"));
        assert!(request.bridge().unwrap().is_none());
    }
}

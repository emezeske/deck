//! Keep the screen of a machine set up from an installer on, and so
//! unlocked, while Deck runs there and it has mains power. Agents test
//! programs on it, and cannot see or click a window behind a lock screen.
//! The system drops the request with the process, so no setting changes.
use super::Host;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

/// How soon plugging in or unplugging takes effect.
const INTERVAL: Duration = Duration::from_secs(20);

pub(super) fn start(host: &Arc<Host>) -> anyhow::Result<()> {
    if host.work.package.is_none() {
        return Ok(());
    }
    let host = Arc::clone(host);
    std::thread::Builder::new()
        .name("screen-awake".into())
        .spawn(move || {
            let mut request = platform::Request::default();
            let mut failed = false;
            while !host.work.stopping.load(Ordering::Acquire) {
                let result = platform::plugged_in().and_then(|plugged| request.set(plugged));
                if let Err(error) = &result
                    && !failed
                {
                    tracing::warn!("cannot keep the screen on: {error:#}");
                }
                failed = result.is_err();
                std::thread::sleep(INTERVAL);
            }
        })?;
    Ok(())
}

#[cfg(windows)]
mod platform {
    use anyhow::ensure;

    #[repr(C)]
    #[derive(Default)]
    struct PowerStatus {
        mains: u8,
        battery: u8,
        percent: u8,
        saver: u8,
        seconds: u32,
        full_seconds: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemPowerStatus(status: *mut PowerStatus) -> i32;
        fn SetThreadExecutionState(flags: u32) -> u32;
    }

    pub(super) fn plugged_in() -> anyhow::Result<bool> {
        let mut status = PowerStatus::default();
        // SAFETY: The structure has the documented layout and outlives the
        // call, which only writes to it.
        let read = unsafe { GetSystemPowerStatus(&raw mut status) };
        ensure!(read != 0, "reading the power status");
        Ok(status.mains == 1)
    }

    /// Belongs to the thread that makes it, and ends with that thread.
    #[derive(Default)]
    pub(super) struct Request {
        on: bool,
    }

    impl Request {
        pub(super) fn set(&mut self, on: bool) -> anyhow::Result<()> {
            const CONTINUOUS: u32 = 0x8000_0000;
            const SYSTEM_REQUIRED: u32 = 1;
            const DISPLAY_REQUIRED: u32 = 2;
            if self.on == on {
                return Ok(());
            }
            let flags = if on {
                CONTINUOUS | SYSTEM_REQUIRED | DISPLAY_REQUIRED
            } else {
                CONTINUOUS
            };
            // SAFETY: Takes flags by value and affects this thread's request.
            let previous = unsafe { SetThreadExecutionState(flags) };
            ensure!(previous != 0, "requesting the display");
            self.on = on;
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use crate::workbench::jobs;
    use std::process::{Child, Command, Stdio};

    pub(super) fn plugged_in() -> anyhow::Result<bool> {
        let output = jobs::capture(Command::new("/usr/bin/pmset").args(["-g", "batt"]), 10)?;
        Ok(String::from_utf8_lossy(&output).contains("'AC Power'"))
    }

    #[derive(Default)]
    pub(super) struct Request {
        caffeinate: Option<Child>,
    }

    impl Request {
        pub(super) fn set(&mut self, on: bool) -> anyhow::Result<()> {
            if let Some(child) = &mut self.caffeinate
                && child.try_wait()?.is_some()
            {
                self.caffeinate = None;
            }
            if on && self.caffeinate.is_none() {
                self.caffeinate = Some(
                    Command::new("/usr/bin/caffeinate")
                        // It ends with this host, even after a crash.
                        .args(["-d", "-i", "-w", &std::process::id().to_string()])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .spawn()?,
                );
            } else if !on && let Some(mut child) = self.caffeinate.take() {
                child.kill()?;
                child.wait()?;
            }
            Ok(())
        }
    }
}

/// No finished builds exist for Linux, so nothing asks.
#[cfg(target_os = "linux")]
mod platform {
    pub(super) fn plugged_in() -> anyhow::Result<bool> {
        Ok(false)
    }

    #[derive(Default)]
    pub(super) struct Request;

    impl Request {
        #[expect(
            clippy::unused_self,
            clippy::unnecessary_wraps,
            reason = "matches the platforms that can fail"
        )]
        pub(super) fn set(&mut self, _on: bool) -> anyhow::Result<()> {
            Ok(())
        }
    }
}

#[cfg(all(test, not(target_os = "linux")))]
mod tests {
    use super::platform;

    /// Whether the system lists a display request by this process. Windows
    /// shows that only to administrators, so there the calls must succeed.
    #[cfg(target_os = "macos")]
    fn requested() -> bool {
        let output = std::process::Command::new("/usr/bin/pmset")
            .args(["-g", "assertions"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.contains("PreventUserIdleDisplaySleep") && line.contains("caffeinate"))
    }

    #[test]
    fn the_screen_request_can_be_made_repeated_and_withdrawn() {
        platform::plugged_in().unwrap();
        let mut request = platform::Request::default();
        request.set(true).unwrap();
        request.set(true).unwrap();
        #[cfg(target_os = "macos")]
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !requested() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        request.set(false).unwrap();
        request.set(false).unwrap();
    }
}

use crate::workbench::jobs;
use anyhow::{Context as _, ensure};
use std::{
    ffi::{CStr, c_char, c_int, c_void},
    process::{Child, Command, Stdio},
    time::Duration,
};

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event: u32) -> f64;
    fn CGGetActiveDisplayList(size: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayIsBuiltin(display: u32) -> u32;
}

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
}

pub(super) fn plugged_in() -> anyhow::Result<bool> {
    let output = jobs::capture(Command::new("/usr/bin/pmset").args(["-g", "batt"]), 10)?;
    Ok(String::from_utf8_lossy(&output).contains("'AC Power'"))
}

pub(super) fn idle() -> anyhow::Result<Duration> {
    // Input agents post counts too: a program under test is in use.
    const COMBINED_SESSION: i32 = 0;
    const ANY_INPUT: u32 = u32::MAX;
    // SAFETY: Takes both arguments by value and only reads a counter.
    let seconds = unsafe { CGEventSourceSecondsSinceLastEventType(COMBINED_SESSION, ANY_INPUT) };
    Duration::try_from_secs_f64(seconds).context("reading the time of the last input")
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
                    // It ends with this process, even after a crash.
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

    /// A request that outlives this process for as long as a host needs to
    /// restart. A Mac idle for longer than its screen saver's delay starts
    /// that, and locks, the moment no request is left.
    pub(super) fn bridge(&self) -> anyhow::Result<Option<Child>> {
        const SECONDS: &str = "120";
        if self.caffeinate.is_none() {
            return Ok(None);
        }
        Command::new("/usr/bin/caffeinate")
            .args(["-d", "-i", "-t", SECONDS])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("keeping the screen on for the next host")
            .map(Some)
    }

    pub(super) fn end(mut self) -> anyhow::Result<()> {
        let bridge = self.bridge().map(|_| ());
        if bridge.is_ok() {
            // The new one has to make its request before this one goes.
            std::thread::sleep(Duration::from_millis(500));
        }
        self.set(false)?;
        bridge
    }
}

/// The built-in display.
pub(super) struct Screen;

type Get = unsafe extern "C" fn(u32, *mut f32) -> i32;
type Set = unsafe extern "C" fn(u32, f32) -> i32;
type GetAutomatic = unsafe extern "C" fn(u32, *mut u8) -> i32;
type SetAutomatic = unsafe extern "C" fn(u32, bool) -> i32;

/// macOS has no public call for this. The private framework is not in the
/// SDK, and a future release can drop it, so it is looked up at run time.
fn display_services(name: &CStr) -> anyhow::Result<*mut c_void> {
    const LAZY: c_int = 1;
    let path = c"/System/Library/PrivateFrameworks/DisplayServices.framework/DisplayServices";
    // SAFETY: The path ends in a null byte. Opening again returns the same
    // library, which stays loaded.
    let library = unsafe { dlopen(path.as_ptr(), LAZY) };
    ensure!(!library.is_null(), "this macOS has no DisplayServices");
    // SAFETY: The library is open and the name ends in a null byte.
    let symbol = unsafe { dlsym(library, name.as_ptr()) };
    ensure!(!symbol.is_null(), "DisplayServices lacks {name:?}");
    Ok(symbol)
}

/// None with the lid closed, or on a Mac without a display of its own.
fn builtin() -> anyhow::Result<Option<u32>> {
    let mut displays = [0; 16];
    let mut count = 0;
    // SAFETY: The array holds the 16 entries announced, and both pointers
    // outlive the call.
    let error = unsafe { CGGetActiveDisplayList(16, displays.as_mut_ptr(), &raw mut count) };
    ensure!(error == 0, "listing the displays: error {error}");
    Ok(displays
        .into_iter()
        .take(usize::try_from(count)?)
        // SAFETY: Takes a display id by value.
        .find(|&display| unsafe { CGDisplayIsBuiltin(display) } != 0))
}

impl super::Brightness for Screen {
    fn get(&self) -> anyhow::Result<Option<f32>> {
        let Some(display) = builtin()? else {
            return Ok(None);
        };
        // SAFETY: The function has this signature on macOS 12 to 27.
        let get: Get = unsafe {
            std::mem::transmute::<*mut c_void, Get>(display_services(
                c"DisplayServicesGetBrightness",
            )?)
        };
        let mut level = 0.;
        // SAFETY: The pointer outlives the call, which writes one float.
        let error = unsafe { get(display, &raw mut level) };
        ensure!(error == 0, "reading the brightness: error {error}");
        Ok(Some(level))
    }

    fn set(&self, level: f32) -> anyhow::Result<()> {
        let display = builtin()?.context("the built-in display is off")?;
        // SAFETY: The function has this signature on macOS 12 to 27.
        let set: Set = unsafe {
            std::mem::transmute::<*mut c_void, Set>(display_services(
                c"DisplayServicesSetBrightness",
            )?)
        };
        // SAFETY: Takes both arguments by value.
        let error = unsafe { set(display, level.clamp(0., 1.)) };
        ensure!(error == 0, "setting the brightness: error {error}");
        Ok(())
    }

    fn automatic(&self) -> anyhow::Result<bool> {
        let Some(display) = builtin()? else {
            return Ok(false);
        };
        // SAFETY: The function has this signature on macOS 12 to 27.
        let get: GetAutomatic = unsafe {
            std::mem::transmute::<*mut c_void, GetAutomatic>(display_services(
                c"DisplayServicesAmbientLightCompensationEnabled",
            )?)
        };
        let mut on = 0;
        // SAFETY: The pointer outlives the call, which writes one byte.
        let error = unsafe { get(display, &raw mut on) };
        // A display without a light sensor returns an error.
        Ok(error == 0 && on != 0)
    }

    fn set_automatic(&self, on: bool) -> anyhow::Result<()> {
        let display = builtin()?.context("the built-in display is off")?;
        // SAFETY: The function has this signature on macOS 12 to 27.
        let set: SetAutomatic = unsafe {
            std::mem::transmute::<*mut c_void, SetAutomatic>(display_services(
                c"DisplayServicesEnableAmbientLightCompensation",
            )?)
        };
        // SAFETY: Takes both arguments by value.
        let error = unsafe { set(display, on) };
        ensure!(error == 0, "changing automatic brightness: error {error}");
        Ok(())
    }
}

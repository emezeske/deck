use anyhow::{Context as _, ensure};
use std::{
    fs::File,
    os::windows::{fs::OpenOptionsExt as _, io::AsRawHandle as _},
    time::Duration,
};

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

#[repr(C)]
struct LastInput {
    size: u32,
    tick: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemPowerStatus(status: *mut PowerStatus) -> i32;
    fn SetThreadExecutionState(flags: u32) -> u32;
    fn GetTickCount() -> u32;
    fn DeviceIoControl(
        device: *mut std::ffi::c_void,
        code: u32,
        input: *const u8,
        input_size: u32,
        output: *mut u8,
        output_size: u32,
        returned: *mut u32,
        overlapped: *mut std::ffi::c_void,
    ) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetLastInputInfo(info: *mut LastInput) -> i32;
}

pub(super) fn plugged_in() -> anyhow::Result<bool> {
    let mut status = PowerStatus::default();
    // SAFETY: The structure has the documented layout and outlives the
    // call, which only writes to it.
    let read = unsafe { GetSystemPowerStatus(&raw mut status) };
    ensure!(read != 0, "reading the power status");
    Ok(status.mains == 1)
}

pub(super) fn idle() -> anyhow::Result<Duration> {
    let mut last = LastInput { size: 8, tick: 0 };
    // SAFETY: The structure has the documented layout and size and outlives
    // the call, which only writes to it.
    let read = unsafe { GetLastInputInfo(&raw mut last) };
    ensure!(read != 0, "reading the time of the last input");
    // SAFETY: Takes no arguments and only reads a counter.
    let now = unsafe { GetTickCount() };
    // Both count in the same 32 bits, which wrap every 49.7 days.
    Ok(Duration::from_millis(u64::from(
        now.wrapping_sub(last.tick),
    )))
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

    /// Laptops idle for hours stayed unlocked while their hosts restarted, so
    /// this needs no request that outlives the process, as a Mac does.
    pub(super) fn end(mut self) -> anyhow::Result<()> {
        self.set(false)
    }
}

/// The built-in panel. Desktop monitors have no such device.
pub(super) struct Screen;

/// Which power source a `DISPLAY_BRIGHTNESS` applies to, then its level on
/// mains and on battery, both in percent.
const MAINS: u8 = 1;
const QUERY: u32 = 0x0023_0498;
const SET: u32 = 0x0023_049C;

fn panel() -> anyhow::Result<Option<File>> {
    const SHARE_READ_WRITE: u32 = 3;
    let opened = File::options()
        .access_mode(0)
        .share_mode(SHARE_READ_WRITE)
        .open(r"\\.\LCD");
    match opened {
        Ok(panel) => Ok(Some(panel)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("opening the built-in panel"),
    }
}

fn control(panel: &File, code: u32, input: &[u8], output: &mut [u8]) -> std::io::Result<()> {
    let size = |bytes: usize| u32::try_from(bytes).map_err(std::io::Error::other);
    let mut returned = 0;
    // SAFETY: The handle is open, both buffers outlive the call with the
    // sizes given, and without an overlapped structure it is synchronous.
    let done = unsafe {
        DeviceIoControl(
            panel.as_raw_handle(),
            code,
            input.as_ptr(),
            size(input.len())?,
            output.as_mut_ptr(),
            size(output.len())?,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    if done == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

impl super::Brightness for Screen {
    fn get(&self) -> anyhow::Result<Option<f32>> {
        const NOT_SUPPORTED: [i32; 2] = [1, 50];
        let Some(panel) = panel()? else {
            return Ok(None);
        };
        let mut levels = [0; 3];
        match control(&panel, QUERY, &[], &mut levels) {
            Ok(()) => Ok(Some(f32::from(levels[1].min(100)) / 100.)),
            // A desktop can have the device without a panel behind it.
            Err(error)
                if error
                    .raw_os_error()
                    .is_some_and(|code| NOT_SUPPORTED.contains(&code)) =>
            {
                Ok(None)
            }
            Err(error) => Err(error).context("reading the brightness"),
        }
    }

    fn set(&self, level: f32) -> anyhow::Result<()> {
        let panel = panel()?.context("the built-in panel is gone")?;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to a percentage"
        )]
        let percent = (level.clamp(0., 1.) * 100.).round() as u8;
        control(&panel, SET, &[MAINS, percent, percent], &mut []).context("setting the brightness")
    }
}

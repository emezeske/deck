//! `cargo xtask click` and `cargo xtask type`: mouse and keyboard input sent
//! straight to the Deck client's window, for trying changes while
//! developing. The messages go to that window alone, even when it is
//! covered or unfocused, and never move the real mouse or reach another
//! window. Coordinates are a screenshot's pixels (`cargo xtask
//! screenshot`), counted from the window's top-left corner.

use crate::{CommandResult, Outcome, UsageError};

pub(crate) fn click(arguments: &[String]) -> CommandResult {
    let (title, arguments) = crate::window_title_and_rest(arguments);
    let mut numbers = Vec::new();
    let mut double = false;
    let mut right = false;
    for argument in &arguments {
        match argument.as_str() {
            "--double" => double = true,
            "--right" => right = true,
            number => numbers.push(number.parse::<i32>().map_err(|_| {
                UsageError(format!(
                    "not a coordinate: {number} (try `cargo xtask help`)"
                ))
            })?),
        }
    }
    let [x, y] = numbers[..] else {
        return Err(UsageError(
            "click takes x and y, then optionally --double or --right".to_owned(),
        ));
    };
    platform::click(&title, x, y, double, right)?;
    Ok(Outcome::Passed)
}

pub(crate) fn type_text(arguments: &[String]) -> CommandResult {
    let (title, arguments) = crate::window_title_and_rest(arguments);
    let [text] = &arguments[..] else {
        return Err(UsageError(
            "type takes one argument: the text, where {enter} and {escape} press those keys"
                .to_owned(),
        ));
    };
    platform::type_text(&title, text)?;
    Ok(Outcome::Passed)
}

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowRect, PostMessageW, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
        WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP,
    };

    use crate::UsageError;

    const MK_LBUTTON: usize = 0x1;
    const MK_RBUTTON: usize = 0x2;
    const VK_RETURN: usize = 0x0D;
    const VK_ESCAPE: usize = 0x1B;

    /// Time between the messages of one gesture. Long enough for the window
    /// to handle each in order; short enough that two clicks are a double
    /// click.
    const STEP: std::time::Duration = std::time::Duration::from_millis(30);

    fn window(title: &str) -> Result<HWND, UsageError> {
        let wide_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: a lookup by a NUL-terminated title; the result is checked.
        let window = unsafe {
            // Physical pixels, matching the screenshot's.
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            FindWindowW(std::ptr::null(), wide_title.as_ptr())
        };
        if window.is_null() {
            return Err(UsageError(format!(
                "no window titled {title:?}: is that Deck client running?"
            )));
        }
        Ok(window)
    }

    fn post(window: HWND, message: u32, wparam: usize, lparam: isize) -> Result<(), UsageError> {
        // SAFETY: posting a message to a window handle that was just looked
        // up; a stale handle makes the call fail, which is checked.
        let posted = unsafe { PostMessageW(window, message, wparam as WPARAM, lparam as LPARAM) };
        if posted == 0 {
            return Err(UsageError("Windows refused to post the input".to_owned()));
        }
        std::thread::sleep(STEP);
        Ok(())
    }

    pub(super) fn click(
        title: &str,
        x: i32,
        y: i32,
        double: bool,
        right: bool,
    ) -> Result<(), UsageError> {
        let window = window(title)?;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let mut point = POINT { x: 0, y: 0 };
        // SAFETY: reads the window's rectangle and converts a point into its
        // client coordinates; both write only to the locals passed.
        unsafe {
            if GetWindowRect(window, &raw mut rect) == 0 {
                return Err(UsageError(
                    "could not read the window's position".to_owned(),
                ));
            }
            point.x = rect.left + x;
            point.y = rect.top + y;
            ScreenToClient(window, &raw mut point);
        }
        // Client coordinates packed as the mouse messages carry them: two
        // signed 16-bit halves.
        let (Ok(x), Ok(y)) = (i16::try_from(point.x), i16::try_from(point.y)) else {
            return Err(UsageError(format!("({x}, {y}) is far outside the window")));
        };
        let position = (isize::from(y) << 16) | (isize::from(x) & 0xFFFF);
        let (down, up, held) = if right {
            (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON)
        } else {
            (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON)
        };
        post(window, WM_MOUSEMOVE, 0, position)?;
        for _ in 0..if double { 2 } else { 1 } {
            post(window, down, held, position)?;
            post(window, up, 0, position)?;
        }
        Ok(())
    }

    pub(super) fn type_text(title: &str, text: &str) -> Result<(), UsageError> {
        let window = window(title)?;
        let mut rest = text;
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix("{enter}") {
                post(window, WM_KEYDOWN, VK_RETURN, 1)?;
                post(window, WM_CHAR, 0x0D, 1)?;
                post(window, WM_KEYUP, VK_RETURN, 1)?;
                rest = after;
                continue;
            }
            if let Some(after) = rest.strip_prefix("{escape}") {
                post(window, WM_KEYDOWN, VK_ESCAPE, 1)?;
                post(window, WM_KEYUP, VK_ESCAPE, 1)?;
                rest = after;
                continue;
            }
            let mut characters = rest.chars();
            let Some(character) = characters.next() else {
                break;
            };
            let mut units = [0_u16; 2];
            for unit in character.encode_utf16(&mut units) {
                post(window, WM_CHAR, usize::from(*unit), 1)?;
            }
            rest = characters.as_str();
        }
        Ok(())
    }
}

/// `XTest` on the dev instance's private display, which holds nothing but
/// Deck; `x11.rs` says why the owner's own window is out of reach.
#[cfg(target_os = "linux")]
mod platform {
    use crate::UsageError;
    use crate::instance::dev_display;

    pub(super) fn click(
        title: &str,
        x: i32,
        y: i32,
        double: bool,
        right: bool,
    ) -> Result<(), UsageError> {
        crate::x11::click(dev_display(title)?, title, x, y, double, right)
    }

    pub(super) fn type_text(title: &str, text: &str) -> Result<(), UsageError> {
        crate::x11::type_text(dev_display(title)?, title, text)
    }
}

/// Events posted to the client process alone; `macos.rs` says how they
/// reach the Deck window without the real pointer or another app.
#[cfg(target_os = "macos")]
mod platform {
    pub(super) use crate::macos::{click, type_text};
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    use crate::UsageError;

    pub(super) fn click(
        _title: &str,
        _x: i32,
        _y: i32,
        _double: bool,
        _right: bool,
    ) -> Result<(), UsageError> {
        Err(UsageError(
            "click is only built for Windows, Linux and macOS".to_owned(),
        ))
    }

    pub(super) fn type_text(_title: &str, _text: &str) -> Result<(), UsageError> {
        Err(UsageError(
            "type is only built for Windows, Linux and macOS".to_owned(),
        ))
    }
}

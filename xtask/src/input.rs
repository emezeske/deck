//! `cargo xtask click`, `wheel` and `type`: mouse and keyboard input sent
//! straight to the Deck client's window, for trying changes while
//! developing. The messages go to that window alone, even when it is
//! covered or unfocused, and never move the real mouse or reach another
//! window. Coordinates are a screenshot's pixels (`cargo xtask
//! screenshot`), counted from the window's top-left corner.

use crate::{CommandResult, Outcome, UsageError};

pub(crate) fn click(arguments: &[String]) -> CommandResult {
    let (title, mut arguments) = crate::window_title_and_rest(arguments)?;
    let raise = crate::screenshot::take_flag(&mut arguments, "--raise");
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
    platform::click(&title, x, y, double, right, raise)?;
    Ok(Outcome::Passed)
}

pub(crate) fn type_text(arguments: &[String]) -> CommandResult {
    let (title, mut arguments) = crate::window_title_and_rest(arguments)?;
    let raise = crate::screenshot::take_flag(&mut arguments, "--raise");
    let [text] = &arguments[..] else {
        return Err(UsageError(
            "type takes one argument: the text, where {enter}, {escape}, {tab}, {backspace}, the arrows {up}, {down}, {left} and {right}, {pageup} and {pagedown} press those keys, and {shift+pageup} and {shift+pagedown} hold Shift with them"
                .to_owned(),
        ));
    };
    platform::type_text(&title, text, raise)?;
    Ok(Outcome::Passed)
}

pub(crate) fn wheel(arguments: &[String]) -> CommandResult {
    let (title, mut arguments) = crate::window_title_and_rest(arguments)?;
    let raise = crate::screenshot::take_flag(&mut arguments, "--raise");
    let pixels = crate::screenshot::take_flag(&mut arguments, "--pixels");
    let usage = || {
        UsageError(
            "wheel takes x, y and the notches to turn (pixels with --pixels): positive scrolls up"
                .to_owned(),
        )
    };
    let numbers = arguments
        .iter()
        .map(|value| value.parse::<i32>())
        .collect::<Result<Vec<i32>, _>>()
        .map_err(|_| usage())?;
    let [x, y, notches] = numbers[..] else {
        return Err(usage());
    };
    wheel_at(&title, x, y, notches, pixels, raise)?;
    Ok(Outcome::Passed)
}

#[cfg(windows)]
fn wheel_at(
    title: &str,
    x: i32,
    y: i32,
    notches: i32,
    pixels: bool,
    raise: bool,
) -> Result<(), UsageError> {
    refuse_raise(raise)?;
    if pixels {
        return Err(UsageError(
            "wheel --pixels, a touchpad's scrolling, is macOS only so far".to_owned(),
        ));
    }
    platform::wheel(title, x, y, notches)
}

/// Wheel notches as line events, or with `pixels` a touchpad's pixel
/// scrolling: `macos.rs` (`scroll`).
#[cfg(target_os = "macos")]
fn wheel_at(
    title: &str,
    x: i32,
    y: i32,
    notches: i32,
    pixels: bool,
    raise: bool,
) -> Result<(), UsageError> {
    crate::macos::scroll(title, x, y, notches, pixels, raise)
}

/// Wheel notches as the core buttons 4 and 5, on the dev instance's Xvfb
/// display: `x11.rs` (`wheel`).
#[cfg(target_os = "linux")]
fn wheel_at(
    title: &str,
    x: i32,
    y: i32,
    notches: i32,
    pixels: bool,
    raise: bool,
) -> Result<(), UsageError> {
    refuse_raise(raise)?;
    if pixels {
        return Err(UsageError(
            "wheel --pixels, a touchpad's scrolling, is macOS only so far".to_owned(),
        ));
    }
    crate::x11::wheel(crate::instance::dev_display(title)?, title, x, y, notches)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn wheel_at(
    _title: &str,
    _x: i32,
    _y: i32,
    _notches: i32,
    _pixels: bool,
    _raise: bool,
) -> Result<(), UsageError> {
    Err(UsageError(
        "wheel is only built for Windows, Linux and macOS".to_owned(),
    ))
}

/// `--raise` where input never needs it: refused rather than ignored, so a
/// command that asked for it is never taken for one that raised the window.
#[cfg(not(target_os = "macos"))]
fn refuse_raise(raise: bool) -> Result<(), UsageError> {
    if raise {
        return Err(UsageError(
            "--raise is for click and type on macOS, where input needs the active window; \
             here input reaches the window without raising it"
                .to_owned(),
        ));
    }
    Ok(())
}

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardState, SetKeyboardState, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_MENU,
        VK_SHIFT, VkKeyScanW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowRect, GetWindowThreadProcessId, PostMessageW, WM_KEYDOWN, WM_KEYUP,
        WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP,
    };

    use crate::UsageError;

    const MK_LBUTTON: usize = 0x1;
    const MK_RBUTTON: usize = 0x2;

    /// A key-up's flags: one press, previously down, being released.
    /// Without the last two, `TranslateMessage` takes the key-up for a
    /// press and makes a second character from it.
    const KEY_UP: isize = 0xC000_0001_u32.cast_signed() as isize;

    /// The keys `type` spells in braces: their virtual-key codes, and the
    /// modifiers held with them as `hold` takes them (1 is Shift).
    const NAMED_KEYS: [(&str, usize, u8); 12] = [
        ("{enter}", 0x0D, 0),
        ("{escape}", 0x1B, 0),
        ("{tab}", 0x09, 0),
        ("{backspace}", 0x08, 0),
        ("{left}", 0x25, 0),
        ("{up}", 0x26, 0),
        ("{right}", 0x27, 0),
        ("{down}", 0x28, 0),
        ("{pageup}", 0x21, 0),
        ("{pagedown}", 0x22, 0),
        ("{shift+pageup}", 0x21, 1),
        ("{shift+pagedown}", 0x22, 1),
    ];

    /// This thread's input state joined with the Deck window's thread, so
    /// the modifier keys it sets are the ones GPUI reads with `GetKeyState`
    /// while it handles a posted key. The real keyboard is never touched.
    struct SharedInput {
        ours: u32,
        theirs: u32,
    }

    impl SharedInput {
        fn attach(window: HWND) -> Result<Self, UsageError> {
            // SAFETY: plain calls on a window handle just looked up and on
            // thread ids; no pointers are kept.
            unsafe {
                let theirs = GetWindowThreadProcessId(window, std::ptr::null_mut());
                let ours = GetCurrentThreadId();
                if theirs == 0 || AttachThreadInput(ours, theirs, 1) == 0 {
                    return Err(UsageError(
                        "could not join the window's input state".to_owned(),
                    ));
                }
                Ok(Self { ours, theirs })
            }
        }

        /// Holds the modifiers `VkKeyScanW` asks for (bit 0 Shift, bit 1
        /// Ctrl, bit 2 Alt), or releases them all.
        #[expect(
            clippy::unused_self,
            reason = "the key state set is the window's only while attached"
        )]
        fn hold(&self, modifiers: u8) -> Result<(), UsageError> {
            let mut state = [0_u8; 256];
            // SAFETY: both calls read or write exactly the 256 bytes given.
            unsafe {
                if GetKeyboardState(state.as_mut_ptr()) == 0 {
                    return Err(UsageError("could not read the key state".to_owned()));
                }
                for (bit, keys) in [
                    (1, [VK_SHIFT, VK_LSHIFT]),
                    (2, [VK_CONTROL, VK_LCONTROL]),
                    (4, [VK_MENU, VK_LMENU]),
                ] {
                    let down = if modifiers & bit == 0 { 0 } else { 0x80 };
                    for key in keys {
                        state[usize::from(key)] = down;
                    }
                }
                if SetKeyboardState(state.as_ptr()) == 0 {
                    return Err(UsageError("could not set the key state".to_owned()));
                }
            }
            Ok(())
        }
    }

    impl Drop for SharedInput {
        fn drop(&mut self) {
            let _released = self.hold(0).is_err();
            // SAFETY: undoes the attach made in `attach`.
            unsafe {
                AttachThreadInput(self.ours, self.theirs, 0);
            }
        }
    }

    /// A press of the character's key on the current layout, with the
    /// modifiers it needs held. GPUI works the character out from the key
    /// and the modifiers' state itself, so no `WM_CHAR` is sent: a text input
    /// would take it as a second copy.
    fn press_character(window: HWND, input: &SharedInput, units: &[u16]) -> Result<(), UsageError> {
        // SAFETY: a lookup in the current keyboard layout, no pointers.
        let scan = unsafe { VkKeyScanW(units[0]) };
        let [key, modifiers] = scan.to_le_bytes();
        if scan == -1 || units.len() > 1 {
            return Err(UsageError(format!(
                "{:?} has no key on this keyboard layout",
                String::from_utf16_lossy(units)
            )));
        }
        input.hold(modifiers)?;
        post(window, WM_KEYDOWN, usize::from(key), 1)?;
        post(window, WM_KEYUP, usize::from(key), KEY_UP)?;
        input.hold(0)
    }

    /// Time the window's thread gets to take the joined input state.
    const ATTACH_SETTLE: std::time::Duration = std::time::Duration::from_millis(100);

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
        raise: bool,
    ) -> Result<(), UsageError> {
        super::refuse_raise(raise)?;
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
            let width = u32::try_from(rect.right - rect.left).unwrap_or(0);
            let factor = i32::try_from(crate::screenshot::scale_factor(width)).unwrap_or(1);
            point.x = rect.left + x * factor;
            point.y = rect.top + y * factor;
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

    /// Turns the mouse wheel by `notches` over a screenshot's pixel:
    /// positive away from the user, which scrolls up.
    pub(super) fn wheel(title: &str, x: i32, y: i32, notches: i32) -> Result<(), UsageError> {
        let window = window(title)?;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: reads the window's rectangle into the local passed.
        if unsafe { GetWindowRect(window, &raw mut rect) } == 0 {
            return Err(UsageError(
                "could not read the window's position".to_owned(),
            ));
        }
        let width = u32::try_from(rect.right - rect.left).unwrap_or(0);
        let factor = i32::try_from(crate::screenshot::scale_factor(width)).unwrap_or(1);
        // WM_MOUSEWHEEL carries screen coordinates, not client ones.
        let (Ok(screen_x), Ok(screen_y)) = (
            i16::try_from(rect.left + x * factor),
            i16::try_from(rect.top + y * factor),
        ) else {
            return Err(UsageError(format!("({x}, {y}) is far off the screen")));
        };
        let position = (isize::from(screen_y) << 16) | (isize::from(screen_x) & 0xFFFF);
        // One notch is WHEEL_DELTA, 120, in the high half of the word.
        let Ok(delta) = i16::try_from(notches * 120) else {
            return Err(UsageError(format!("{notches} notches is too many at once")));
        };
        let turn = usize::from(delta.cast_unsigned()) << 16;
        post(window, WM_MOUSEWHEEL, turn, position)
    }

    pub(super) fn type_text(title: &str, text: &str, raise: bool) -> Result<(), UsageError> {
        super::refuse_raise(raise)?;
        let window = window(title)?;
        let input = SharedInput::attach(window)?;
        // Keys posted straight after the attach can arrive before the
        // window's thread has taken the joined input state, and are lost.
        std::thread::sleep(ATTACH_SETTLE);
        let mut rest = text;
        while !rest.is_empty() {
            if let Some((after, key, modifiers)) =
                NAMED_KEYS.iter().find_map(|(name, key, modifiers)| {
                    rest.strip_prefix(name)
                        .map(|after| (after, *key, *modifiers))
                })
            {
                input.hold(modifiers)?;
                post(window, WM_KEYDOWN, key, 1)?;
                post(window, WM_KEYUP, key, KEY_UP)?;
                input.hold(0)?;
                rest = after;
                continue;
            }
            let mut characters = rest.chars();
            let Some(character) = characters.next() else {
                break;
            };
            let mut units = [0_u16; 2];
            let units = character.encode_utf16(&mut units);
            press_character(window, &input, units)?;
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
        raise: bool,
    ) -> Result<(), UsageError> {
        super::refuse_raise(raise)?;
        crate::x11::click(dev_display(title)?, title, x, y, double, right)
    }

    pub(super) fn type_text(title: &str, text: &str, raise: bool) -> Result<(), UsageError> {
        super::refuse_raise(raise)?;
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
        _raise: bool,
    ) -> Result<(), UsageError> {
        Err(UsageError(
            "click is only built for Windows, Linux and macOS".to_owned(),
        ))
    }

    pub(super) fn type_text(_title: &str, _text: &str, _raise: bool) -> Result<(), UsageError> {
        Err(UsageError(
            "type is only built for Windows, Linux and macOS".to_owned(),
        ))
    }
}

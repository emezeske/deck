use gpui_kit::{Pixels, Point, Window, point, px};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[repr(C)]
#[derive(Clone, Copy)]
struct Pixel {
    x: i32,
    y: i32,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetDesktopWindow() -> isize;
    fn ChildWindowFromPointEx(parent: isize, point: Pixel, flags: u32) -> isize;
    fn ClientToScreen(handle: isize, point: *mut Pixel) -> i32;
    fn ScreenToClient(handle: isize, point: *mut Pixel) -> i32;
}

fn handle(window: &Window) -> Option<isize> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(value) => Some(value.hwnd.get()),
        _ => None,
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "physical mouse coordinates fit the desktop and are rounded to pixels"
)]
pub(super) fn position(
    source: &Window,
    target: &Window,
    location: Point<Pixels>,
) -> Option<Point<Pixels>> {
    let from = handle(source)?;
    let to = handle(target)?;
    let mut physical = Pixel {
        x: (f32::from(location.x) * source.scale_factor()).round() as i32,
        y: (f32::from(location.y) * source.scale_factor()).round() as i32,
    };
    // WindowFromPoint sends WM_NCHITTEST synchronously, re-entering GPUI
    // while dispatching a drag. Query desktop z-order without messaging
    // any windows. Skip invisible, disabled and transparent windows.
    const SKIP: u32 = 1 | 2 | 4;
    // SAFETY: Both borrowed windows live throughout. The conversion APIs
    // update a single initialized POINT and do not retain its address.
    unsafe {
        if ClientToScreen(from, &raw mut physical) == 0
            || ChildWindowFromPointEx(GetDesktopWindow(), physical, SKIP) != to
            || ScreenToClient(to, &raw mut physical) == 0
        {
            return None;
        }
    }
    Some(point(
        px(physical.x as f32 / target.scale_factor()),
        px(physical.y as f32 / target.scale_factor()),
    ))
}

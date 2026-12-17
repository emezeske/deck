//! Windows and X11 keep sending pointer events to the pressed window
//! outside its bounds. Route a Files release to the other Deck window so
//! GPUI can apply its normal drop hit test there. macOS and Wayland hand
//! the drag off to the OS instead.
use super::Badge;
use gpui_kit::{
    App, Entity, Global, MouseUpEvent, Pixels, PlatformInput, WeakEntity, Window, WindowId,
};
#[cfg(windows)]
mod windows;

struct Capture(WindowId, WeakEntity<Badge>);
impl Global for Capture {}

pub(super) fn begin(window: &Window, badge: &Entity<Badge>, cx: &mut App) {
    cx.set_global(Capture(
        window.window_handle().window_id(),
        badge.downgrade(),
    ));
}

pub(super) fn release(event: &MouseUpEvent, window: &mut Window, cx: &mut App) {
    let Some(capture) = cx.try_global::<Capture>() else {
        return;
    };
    if capture.0 != window.window_handle().window_id()
        || capture.1.upgrade().is_none()
        || !cx.has_active_drag()
    {
        return;
    }
    let point = event.position;
    let size = window.viewport_size();
    if point.x >= Pixels::ZERO
        && point.y >= Pixels::ZERO
        && point.x < size.width
        && point.y < size.height
    {
        return;
    }
    let mut windows = cx.window_stack().unwrap_or_default();
    if windows.is_empty() {
        windows = cx.windows();
    }
    for target in windows {
        if target == window.window_handle() {
            continue;
        }
        let delivered = target.update(cx, |_, other, cx| {
            let Some(position) = position(window, other, point) else {
                return false;
            };
            let release = MouseUpEvent {
                position,
                ..event.clone()
            };
            other.dispatch_event(PlatformInput::MouseUp(release), cx);
            true
        });
        if matches!(delivered, Ok(true)) {
            break;
        }
    }
}

#[cfg(windows)]
use windows::position;

#[cfg(not(windows))]
use gpui_kit::Point;
#[cfg(not(windows))]
fn position(source: &Window, other: &Window, point: Point<Pixels>) -> Option<Point<Pixels>> {
    use raw_window_handle::RawWindowHandle;
    if !matches!(
        raw_window_handle::HasWindowHandle::window_handle(source)
            .ok()?
            .as_raw(),
        RawWindowHandle::Xcb(_) | RawWindowHandle::Xlib(_)
    ) {
        return None;
    }
    let screen = source.bounds().origin + point;
    other
        .bounds()
        .contains(&screen)
        .then(|| screen - other.bounds().origin)
}

//! Windows and X11 keep sending pointer events to the pressed window.
//! Forward movement as well as release so the same GPUI hit test drives
//! both the visible target and the drop. macOS and Wayland use OS drags.
use super::{Badge, Drag};
use gpui_kit::{
    AnyWindowHandle, App, DragMoveEvent, Entity, Global, MouseMoveEvent, MouseUpEvent, Pixels,
    PlatformInput, Point, WeakEntity, Window, WindowId, point, px,
};
#[cfg(windows)]
mod windows;

struct Capture {
    source: WindowId,
    badge: WeakEntity<Badge>,
    destination: Option<AnyWindowHandle>,
}
impl Global for Capture {}

pub(super) fn begin(window: &Window, badge: &Entity<Badge>, cx: &mut App) {
    cx.set_global(Capture {
        source: window.window_handle().window_id(),
        badge: badge.downgrade(),
        destination: None,
    });
}

pub(super) fn visible(window: &Window, cx: &App) -> bool {
    cx.try_global::<Capture>().is_some_and(|capture| {
        capture
            .destination
            .map_or(capture.source, |w| w.window_id())
            == window.window_handle().window_id()
    })
}

pub(super) fn moved(event: &DragMoveEvent<Drag>, window: &mut Window, cx: &mut App) {
    route(&event.event, None, window, cx);
    #[cfg(windows)]
    if cx.has_active_drag()
        && cx.try_global::<Capture>().is_some_and(|capture| {
            capture.destination.is_none() && capture.source == window.window_handle().window_id()
        })
        && !event.bounds.contains(&event.event.position)
        && windows::left_pressed()
        && let Some(paths) = super::local_paths(&event.drag(cx).0)
    {
        windows::start(paths, window, cx);
    }
}

pub(super) fn release(event: &MouseUpEvent, window: &mut Window, cx: &mut App) {
    let motion = MouseMoveEvent {
        position: event.position,
        modifiers: event.modifiers,
        pressed_button: Some(event.button),
    };
    route(&motion, Some(event), window, cx);
}

fn route(
    event: &MouseMoveEvent,
    release: Option<&MouseUpEvent>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(capture) = cx.try_global::<Capture>() else {
        return;
    };
    if capture.source != window.window_handle().window_id()
        || capture.badge.upgrade().is_none()
        || !cx.has_active_drag()
    {
        return;
    }
    let previous = capture.destination;
    let mut destination = None;
    let location = event.position;
    let size = window.viewport_size();
    if location.x < Pixels::ZERO
        || location.y < Pixels::ZERO
        || location.x >= size.width
        || location.y >= size.height
    {
        let mut windows = cx.window_stack().unwrap_or_default();
        if windows.is_empty() {
            windows = cx.windows();
        }
        for target in windows {
            if target == window.window_handle() {
                continue;
            }
            if let Ok(Some(position)) =
                target.update(cx, |_, other, _| position(window, other, location))
            {
                destination = Some((target, position));
                break;
            }
        }
    }
    let next = destination.map(|(target, _)| target);
    if previous != next {
        cx.global_mut::<Capture>().destination = next;
        if let Some(old) = previous {
            let _closed = old.update(cx, |_, other, cx| {
                other.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position: point(px(-1.), px(-1.)),
                        pressed_button: None,
                        modifiers: event.modifiers,
                    }),
                    cx,
                );
                other.refresh();
            });
        }
    }
    if let Some((target, position)) = destination {
        let _closed = target.update(cx, |_, other, cx| {
            other.dispatch_event(forwarded(event, release, position), cx);
        });
    }
    if release.is_some() {
        window.refresh();
    }
}

fn forwarded(
    motion: &MouseMoveEvent,
    release: Option<&MouseUpEvent>,
    position: Point<Pixels>,
) -> PlatformInput {
    match release {
        Some(up) => PlatformInput::MouseUp(MouseUpEvent {
            position,
            ..up.clone()
        }),
        None => PlatformInput::MouseMove(MouseMoveEvent {
            position,
            ..motion.clone()
        }),
    }
}

#[cfg(windows)]
use windows::position;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_sees_a_pressed_drag_before_the_drop_at_its_own_coordinates() {
        let motion = MouseMoveEvent {
            position: point(px(-140.), px(71.)),
            pressed_button: Some(gpui_kit::MouseButton::Left),
            ..MouseMoveEvent::default()
        };
        let target = point(px(640.), px(45.));
        let PlatformInput::MouseMove(over) = forwarded(&motion, None, target) else {
            panic!("the destination needs motion for hover feedback");
        };
        assert_eq!(over.position, target);
        assert_eq!(over.pressed_button, motion.pressed_button);
        let release = MouseUpEvent {
            position: motion.position,
            ..MouseUpEvent::default()
        };
        let PlatformInput::MouseUp(drop) = forwarded(&motion, Some(&release), target) else {
            panic!("expected a drop");
        };
        assert_eq!(drop.position, over.position);
    }
}

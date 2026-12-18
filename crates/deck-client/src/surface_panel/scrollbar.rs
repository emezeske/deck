//! Neovim owns the viewport. Keep the drag offset local to this client.
use super::{ClientMessage, SurfacePanel};
use crate::style;
use deck_protocol::Viewport;
use gpui_kit::{
    Bounds, Context, CursorStyle, InteractiveElement as _, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, ParentElement as _, Pixels, StatefulInteractiveElement as _,
    Styled as _, Window, canvas, div, fill, point, px, size,
};

#[derive(Clone, Copy)]
struct Thumb {
    offset: Pixels,
    height: Pixels,
    travel: Pixels,
    lines: u32,
}

impl Thumb {
    #[expect(
        clippy::cast_precision_loss,
        reason = "thumb coordinates only resolve whole display pixels"
    )]
    fn new(view: Viewport, track: Pixels) -> Self {
        let visible = view
            .bottom
            .saturating_sub(view.top)
            .saturating_add(1)
            .min(view.total);
        let lines = view.total - visible;
        let height = (track * (visible as f32 / view.total.max(1) as f32))
            .max(px(22.))
            .min(track);
        let travel = track - height;
        let offset = travel * (view.top.saturating_sub(1).min(lines) as f32 / lines.max(1) as f32);
        Self {
            offset,
            height,
            travel,
            lines,
        }
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to the visible range of buffer lines"
    )]
    fn line(self, offset: Pixels) -> u32 {
        let fraction = (offset / self.travel.max(px(1.))).clamp(0., 1.);
        (f64::from(fraction)
            .mul_add(f64::from(self.lines), 1.)
            .round()) as u32
    }
}

#[derive(Default)]
pub(super) struct Scroll {
    grab: Option<Pixels>,
    hovered: bool,
    pending: Option<u32>,
}

impl SurfacePanel {
    fn flush_scroll(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(top) = self.scroll.pending.take() {
            if deck_protocol::profiling() {
                tracing::info!(surface = ?self.surface, top, "send scroll");
            }
            self.request(
                ClientMessage::EditorScroll {
                    surface: self.surface,
                    top,
                },
                cx,
            );
        }
    }

    fn finish_scroll(&mut self, cx: &mut Context<'_, Self>) {
        if self.scroll.grab.take().is_some() {
            self.flush_scroll(cx);
            cx.notify();
        }
    }

    fn scroll_to(&mut self, top: u32, window: &mut Window, cx: &mut Context<'_, Self>) {
        // Send at most one target per frame, even on a high polling rate mouse.
        if self.scroll.pending.replace(top).is_none() {
            let weak = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                let _closed = weak.update(cx, Self::flush_scroll);
            });
        }
    }

    pub(super) fn scrollbar(&self, view: Viewport, cx: &Context<'_, Self>) -> impl IntoElement {
        let weak = cx.weak_entity();
        let color = if self.scroll.grab.is_some() {
            style::foreground()
        } else if self.scroll.hovered {
            style::muted()
        } else {
            style::thumb()
        };
        div()
            .id("editor-scroll")
            .absolute()
            .right_0()
            .top(px(4.))
            .bottom(px(4.))
            .w(px(14.))
            .cursor(CursorStyle::Arrow)
            .on_hover(cx.listener(|this, hovered, _, cx| {
                this.scroll.hovered = *hovered;
                cx.notify();
            }))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        let thumb = Thumb::new(view, bounds.size.height);
                        let rect = Bounds::new(
                            point(bounds.origin.x + px(2.), bounds.origin.y + thumb.offset),
                            size(px(10.), thumb.height),
                        );
                        window.paint_quad(fill(rect, color));
                        // A drag can leave the narrow track and cross the text grid.
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if !phase.capture() {
                                return;
                            }
                            let Some(panel) = weak.upgrade() else {
                                return;
                            };
                            let Some(grab) = panel.read(cx).scroll.grab else {
                                return;
                            };
                            if event.pressed_button == Some(MouseButton::Left) {
                                let top = thumb.line(event.position.y - bounds.origin.y - grab);
                                panel.update(cx, |this, cx| this.scroll_to(top, window, cx));
                                cx.stop_propagation();
                            } else {
                                panel.update(cx, Self::finish_scroll);
                            }
                        });
                    },
                )
                .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    let Some(geometry) = this.geometry.get() else {
                        return;
                    };
                    let y = event.position.y - geometry.bounds.origin.y;
                    let thumb = Thumb::new(view, geometry.bounds.size.height);
                    let offset = y - thumb.offset;
                    window.focus(&this.focus_handle, cx);
                    if offset >= px(0.) && offset <= thumb.height {
                        this.scroll.grab = Some(offset);
                    } else {
                        let grab = thumb.height * 0.5;
                        this.scroll.grab = Some(grab);
                        this.scroll_to(thumb.line(y - grab), window, cx);
                    }
                    cx.notify();
                    cx.stop_propagation();
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_scroll(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_scroll(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn drag_reaches_both_ends_even_with_a_minimum_thumb() {
        let thumb = Thumb::new(
            Viewport {
                top: 1,
                bottom: 50,
                total: 10000,
            },
            px(300.),
        );
        assert_eq!(thumb.line(px(-5.)), 1);
        assert_eq!(thumb.line(thumb.travel), 9951);
        assert_eq!(thumb.height, px(22.));
    }
}

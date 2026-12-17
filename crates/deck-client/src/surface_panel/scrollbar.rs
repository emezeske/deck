//! Neovim owns the viewport. Keep the drag offset local to this client.
use super::{ClientMessage, SurfacePanel};
use deck_protocol::Viewport;
use gpui_kit::{
    Bounds, Context, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, ParentElement as _, Pixels, Styled as _, canvas, div, fill, point, px, rgb,
    size,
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

impl SurfacePanel {
    fn scroll_to(&self, thumb: Thumb, y: Pixels, cx: &mut Context<'_, Self>) {
        if let Some(grab) = self.thumb_grab {
            self.request(
                ClientMessage::EditorScroll {
                    surface: self.surface,
                    top: thumb.line(y - grab),
                },
                cx,
            );
        }
    }

    pub(super) fn scrollbar(view: Viewport, cx: &Context<'_, Self>) -> impl IntoElement {
        div()
            .absolute()
            .right_0()
            .top(px(4.))
            .bottom(px(4.))
            .w(px(14.))
            .cursor_pointer()
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        let thumb = Thumb::new(view, bounds.size.height);
                        let rect = Bounds::new(
                            point(bounds.origin.x + px(2.), bounds.origin.y + thumb.offset),
                            size(px(10.), thumb.height),
                        );
                        window.paint_quad(fill(rect, rgb(0x0055_5555)));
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
                        this.thumb_grab = Some(offset);
                    } else {
                        this.thumb_grab = Some(thumb.height * 0.5);
                        this.scroll_to(thumb, y, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left)
                    && let Some(geometry) = this.geometry.get()
                {
                    this.scroll_to(
                        Thumb::new(view, geometry.bounds.size.height),
                        event.position.y - geometry.bounds.origin.y,
                        cx,
                    );
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.thumb_grab = None),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.thumb_grab = None),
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

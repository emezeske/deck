//! Only translate between Neovim's one-based lines and GPUI scroll offsets.
//! The shared scrollbar owns painting, hit testing and dragging.
use super::{ClientMessage, Geometry, SurfacePanel};
use crate::style;
use deck_protocol::Viewport;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarHandle};
use gpui_kit::{Bounds, Context, Pixels, Point, Size, Window, point, px, size};
use std::cell::Cell;
use std::rc::Rc;

#[derive(Clone)]
struct EditorScroll {
    view: Viewport,
    geometry: Rc<Cell<Option<Geometry>>>,
    pending: Rc<Cell<Option<u32>>>,
}

impl EditorScroll {
    fn visible(&self) -> u32 {
        self.view
            .bottom
            .saturating_sub(self.view.top)
            .saturating_add(1)
            .min(self.view.total)
            .max(1)
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "GPUI uses single precision pixel offsets"
    )]
    fn line_height(&self) -> Pixels {
        self.viewport_bounds().size.height / self.visible() as f32
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "GPUI uses single precision pixel offsets"
)]
impl ScrollbarHandle for EditorScroll {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        let Some(grid) = self.geometry.get() else {
            return Bounds::default();
        };
        let mut bounds = grid.bounds;
        bounds.size.width += super::editor_right();
        bounds
    }

    fn content_size(&self) -> Size<Pixels> {
        let viewport = self.viewport_bounds().size;
        if self.view.total <= self.visible() {
            return viewport;
        }
        size(viewport.width, self.line_height() * self.view.total as f32)
    }

    fn offset(&self) -> Point<Pixels> {
        let top = self.pending.get().unwrap_or(self.view.top);
        point(px(0.), -self.line_height() * top.saturating_sub(1) as f32)
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a saturating cast clamps negative or excessive offsets to buffer lines"
    )]
    fn set_offset(&self, offset: Point<Pixels>) {
        let height = self.line_height();
        if height > px(0.) && self.view.total > self.visible() {
            let line = (-offset.y / height).round() as u32;
            self.pending
                .set(Some(1 + line.min(self.view.total - self.visible())));
        }
    }
}

impl SurfacePanel {
    pub(super) fn scrollbar(&self, view: Viewport) -> Scrollbar {
        let handle = EditorScroll {
            view,
            geometry: Rc::clone(&self.geometry),
            pending: Rc::clone(&self.scroll),
        };
        style::scrollbar("editor-scroll", &handle)
    }

    // GPUI invalidates the view on track click, drag and release. Send only
    // the latest target per frame, even on a high polling rate mouse.
    pub(super) fn flush_scroll(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(top) = self.scroll.take() {
            self.invalidate_drop();
            window.focus(&self.focus_handle, cx);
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_reaches_both_ends_even_with_a_minimum_thumb() {
        let mut handle = EditorScroll {
            view: Viewport {
                top: 1,
                bottom: 50,
                total: 10000,
            },
            geometry: Rc::new(Cell::new(Some(Geometry {
                bounds: Bounds::new(point(px(0.), px(0.)), size(px(500.), px(300.))),
                cell: crate::grid_view::CellSize {
                    width: px(8.),
                    height: px(6.),
                },
            }))),
            pending: Rc::default(),
        };
        let end = handle.viewport_bounds().size.height - handle.content_size().height;
        handle.set_offset(point(px(0.), px(5.)));
        assert_eq!(handle.pending.take(), Some(1));
        handle.set_offset(point(px(0.), end));
        assert_eq!(handle.offset().y, end);
        assert_eq!(handle.pending.take(), Some(9951));
        handle.view = Viewport {
            top: 11,
            bottom: 60,
            total: 10000,
        };
        handle.set_offset(handle.offset());
        assert_eq!(handle.pending.take(), Some(11));
        handle.view = Viewport {
            top: 1,
            bottom: 5,
            total: 5,
        };
        assert_eq!(handle.content_size(), handle.viewport_bounds().size);
        handle.set_offset(point(px(0.), end));
        assert_eq!(handle.pending.take(), None);
    }
}

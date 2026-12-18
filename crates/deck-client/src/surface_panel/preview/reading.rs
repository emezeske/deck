//! Keep the same passage in view as a window or pane changes shape.
use crate::style;
use gpui_kit::component::text::{CaretAffinity, TextView, TextViewState};
use gpui_kit::{
    App, AppContext as _, Bounds, Entity, IntoElement, ParentElement as _, Pixels, ScrollHandle,
    Styled as _, canvas, div, px,
};
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Copy)]
struct Anchor {
    offset: usize,
    affinity: CaretAffinity,
    // Keep the line's original distance from center, including paragraph gaps.
    distance: Pixels,
}

#[derive(Clone, Copy)]
struct Viewport {
    bounds: Bounds<Pixels>,
    offset: Pixels,
    limit: Pixels,
    anchor: Option<Anchor>,
}

#[derive(Clone)]
pub(super) struct Reading {
    pub(super) text: Entity<TextViewState>,
    scroll: ScrollHandle,
    previous: Rc<Cell<Option<Viewport>>>,
}

impl Reading {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            text: cx.new(|cx| TextViewState::markdown("", cx).hit_testable(true)),
            scroll: ScrollHandle::new(),
            previous: Rc::default(),
        }
    }

    pub(super) fn replace(&self, text: &str, cx: &mut App) {
        self.previous.set(None);
        self.text.update(cx, |state, cx| state.set_text(text, cx));
    }

    pub(super) fn view(&self, document: TextView) -> impl IntoElement + use<> {
        let before = self.clone();
        let after = self.clone();
        // Prepaint still has the last frame's text coordinates. Paint runs
        // after the document, when the new positions are available.
        let observer = canvas(
            move |_, _, cx| before.before_reflow(cx),
            move |_, previous, window, cx| {
                if after.after_reflow(previous, cx) {
                    window.request_animation_frame();
                }
            },
        );
        let body = div()
            .w_full()
            .max_w(px(1150.))
            .px_5()
            .py_3()
            .child(document);
        style::scrollable(
            "document",
            &self.scroll,
            div().w_full().flex().justify_center().child(body),
        )
        .child(observer.absolute().inset_0())
    }

    fn before_reflow(&self, cx: &App) -> Option<Viewport> {
        let mut previous = self.previous.get()?;
        // GPUI clamps on resize. Any other movement is the reader scrolling.
        if self.scroll.offset().y != previous.offset.max(-self.scroll.max_offset().y) {
            return None;
        }
        if previous.bounds.size != self.scroll.bounds().size
            && previous.anchor.is_none()
            && previous.offset < px(0.)
            && previous.offset > -previous.limit
        {
            let center = previous.bounds.center();
            let text = self.text.read(cx);
            if let Some(hit) = text.source_offset_for_point(center)
                && let Some(line) = text.bounds_for_source_offset(hit.offset(), hit.affinity())
            {
                previous.anchor = Some(Anchor {
                    offset: hit.offset(),
                    affinity: hit.affinity(),
                    distance: line.center().y - center.y,
                });
            }
        }
        Some(previous)
    }

    fn after_reflow(&self, previous: Option<Viewport>, cx: &App) -> bool {
        let bounds = self.scroll.bounds();
        let limit = self.scroll.max_offset().y;
        let mut position = self.scroll.offset();
        let old = position.y;
        let anchor = previous.and_then(|view| view.anchor);
        if let Some(view) = previous
            && view.bounds.size != bounds.size
        {
            if let Some(anchor) = anchor
                && let Some(line) = self
                    .text
                    .read(cx)
                    .bounds_for_source_offset(anchor.offset, anchor.affinity)
            {
                position.y += bounds.center().y + anchor.distance - line.center().y;
            } else if view.offset < px(0.) {
                // Preserve the ends and approximate position over unmarked content.
                position.y = limit * (view.offset / view.limit);
            }
            position.y = position.y.clamp(-limit, px(0.));
        }
        self.previous.set(Some(Viewport {
            bounds,
            offset: position.y,
            limit,
            anchor,
        }));
        if old == position.y {
            return false;
        }
        self.scroll.set_offset(position);
        true
    }
}

#[cfg(feature = "test-support")]
pub(crate) async fn test_reflow(cx: &mut gpui_kit::AsyncApp) {
    use gpui_kit::{Context, Render, Window, WindowOptions, point};

    struct Reader {
        reading: Reading,
        width: Pixels,
        height: Pixels,
    }

    impl Render for Reader {
        fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
            div().flex().flex_col().w(self.width).h(self.height).child(
                self.reading
                    .view(TextView::new(&self.reading.text).line_height(px(20.))),
            )
        }
    }

    let opened = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
            let reading = Reading::new(cx);
            let prose =
                "Several **words** to wrap, some café text and a [link](topic.md). ".repeat(24);
            let headings = "## Short heading\n\n".repeat(25);
            reading.replace(&format!("{prose}\n\n{headings}{prose}"), cx);
            cx.new(|_| Reader {
                reading,
                width: px(600.),
                height: px(260.),
            })
        })
    });
    let (window, reader) = opened.await.expect("opening Markdown viewer");
    window
        .update(cx, |_, window, cx| {
            let reading = reader.read(cx).reading.clone();
            let scroll = &reading.scroll;
            let resize = |width, height, window: &mut Window, cx: &mut App| {
                reader.update(cx, |view, cx| {
                    view.width = px(width);
                    view.height = px(height);
                    cx.notify();
                });
                // The first paint measures the new text. The next one applies the scroll.
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                assert!((scroll.bounds().size.width - px(width)).abs() < px(1.));
                assert!((scroll.bounds().size.height - px(height)).abs() < px(1.));
            };
            resize(600., 260., window, cx);
            resize(480., 260., window, cx);
            assert_eq!(scroll.offset().y, px(0.));
            assert!(scroll.max_offset().y > px(500.));
            for fraction in [0.7, 0.25] {
                scroll.set_offset(point(px(0.), -scroll.max_offset().y * fraction));
                window.draw(cx).clear(cx);
                let center = scroll.bounds().center();
                let hit = reading
                    .text
                    .read(cx)
                    .source_offset_for_point(center)
                    .expect("text at center");
                let distance = |cx: &App| {
                    let line = reading
                        .text
                        .read(cx)
                        .bounds_for_source_offset(hit.offset(), hit.affinity())
                        .expect("the original character is visible");
                    line.center().y - scroll.bounds().center().y
                };
                let original = distance(cx);
                for (width, height) in [
                    (480., 180.),
                    (260., 260.),
                    (320., 180.),
                    (600., 310.),
                    (480., 260.),
                ] {
                    resize(width, height, window, cx);
                    let shift = distance(cx) - original;
                    assert!(
                        shift.abs() <= px(2.),
                        "center shifted by {shift:?} at {width} x {height}"
                    );
                }
            }
            scroll.scroll_to_bottom();
            window.draw(cx).clear(cx);
            resize(280., 220., window, cx);
            assert_eq!(scroll.offset().y, -scroll.max_offset().y);
            window.remove_window();
        })
        .expect("resizing the Markdown viewer");
}

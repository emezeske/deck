//! Keep the same passage in view as a window or pane changes shape.
use crate::style;
use gpui_kit::component::text::{CaretAffinity, TextView, TextViewState};
use gpui_kit::{
    App, AppContext as _, Bounds, Entity, IntoElement, ParentElement as _, Pixels, ScrollHandle,
    Styled as _, canvas, div, px,
};
use gpui_kit::{ClipboardItem, StyleRefinement, assets::IconName};
use std::sync::Arc;
use std::{cell::Cell, rc::Rc};

/// File and conversation views share typography and code controls. Keep
/// images inert unless a viewer supplies an explicit resolver.
pub(crate) fn markdown(text: &Entity<TextViewState>) -> TextView {
    let body_size = px(14.);
    TextView::new(text)
        .style(gpui_kit::component::text::TextViewStyle {
            heading_font_size: Some(Arc::new(|level, _| {
                px(match level {
                    1 => 24.,
                    2 => 20.,
                    3 => 17.,
                    _ => 14.,
                })
            })),
            table: StyleRefinement::default()
                .bg(style::background())
                .text_size(body_size),
            table_head: StyleRefinement::default().font_weight(gpui_kit::FontWeight::SEMIBOLD),
            table_cell: StyleRefinement::default().px_2().py_1(),
            ..Default::default()
        })
        .text_color(style::foreground())
        .text_size(body_size)
        .line_height(px(22.))
        .inline_code_style(
            StyleRefinement::default()
                .text_color(gpui_kit::rgb(0x00ff_cb70))
                .bg(gpui_kit::rgb(0x0040_4040))
                .font_family(crate::grid_view::font_family())
                .rounded_sm()
                .px(px(3.)),
        )
        .selectable(true)
        .image_source(|_| gpui_kit::ImageSource::Custom(Arc::new(|_, _| None)))
        .code_block_actions(|block, _, cx| {
            let code = block.code();
            style::icon_button(cx, "copy", IconName::Copy, "Copy code").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
            })
        })
}

#[derive(Clone, Copy)]
struct Anchor {
    document: gpui_kit::EntityId,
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
pub(crate) struct Reading {
    pub(crate) text: Entity<TextViewState>,
    page: PageScroll,
}

#[derive(Clone, Default)]
pub(crate) struct PageScroll {
    scroll: ScrollHandle,
    previous: Rc<Cell<Option<Viewport>>>,
    seeking_end: Rc<Cell<bool>>,
}

impl Reading {
    pub(crate) fn new(cx: &mut App) -> Self {
        Self {
            text: cx.new(|cx| TextViewState::markdown("", cx).hit_testable(true)),
            page: PageScroll::default(),
        }
    }

    pub(crate) fn replace(&self, text: &str, cx: &mut App) {
        self.page.previous.set(None);
        self.text.update(cx, |state, cx| state.set_text(text, cx));
    }

    pub(crate) fn view(&self, document: TextView) -> impl IntoElement + use<> {
        self.page.view(
            div()
                .w_full()
                .flex()
                .justify_center()
                .child(div().w_full().max_w(px(1150.)).px_5().child(document)),
            vec![self.text.clone()],
        )
    }
}

impl PageScroll {
    pub(crate) fn at_end(&self) -> bool {
        self.seeking_end.get() || self.scroll.max_offset().y + self.scroll.offset().y <= px(3.)
    }
    pub(crate) fn to_bottom(&self) {
        self.seeking_end.set(true);
        self.scroll.scroll_to_bottom();
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn handle(&self) -> &ScrollHandle {
        &self.scroll
    }

    pub(crate) fn view(
        &self,
        document: impl IntoElement,
        texts: Vec<Entity<TextViewState>>,
    ) -> gpui_kit::Div {
        let before = self.clone();
        let after = self.clone();
        // Prepaint still has the last frame's text coordinates. Paint runs
        // after the document, when the new positions are available.
        let observer = canvas(
            move |_, _, cx| (before.before_reflow(&texts, cx), texts),
            move |_, (previous, texts), window, cx| {
                if after.after_reflow(previous, &texts, cx) {
                    window.request_animation_frame();
                }
            },
        );
        style::scrollable(
            "document",
            &self.scroll,
            div().w_full().py_3().child(document),
        )
        .child(observer.absolute().inset_0())
    }

    fn before_reflow(&self, texts: &[Entity<TextViewState>], cx: &App) -> Option<Viewport> {
        let mut previous = self.previous.get()?;
        // GPUI clamps on resize. Any other movement is the reader scrolling.
        if self.scroll.offset().y != previous.offset.max(-self.scroll.max_offset().y) {
            self.seeking_end.set(false);
            return None;
        }
        if previous.bounds.size != self.scroll.bounds().size
            && previous.anchor.is_none()
            && previous.offset < px(0.)
            && previous.offset > -previous.limit
        {
            let center = previous.bounds.center();
            previous.anchor = texts.iter().find_map(|text| {
                let document = text.entity_id();
                let text = text.read(cx);
                let hit = text.source_offset_for_point(center)?;
                let line = text.bounds_for_source_offset(hit.offset(), hit.affinity())?;
                Some(Anchor {
                    document,
                    offset: hit.offset(),
                    affinity: hit.affinity(),
                    distance: line.center().y - center.y,
                })
            });
        }
        Some(previous)
    }

    fn after_reflow(
        &self,
        previous: Option<Viewport>,
        texts: &[Entity<TextViewState>],
        cx: &App,
    ) -> bool {
        let bounds = self.scroll.bounds();
        let limit = self.scroll.max_offset().y;
        let mut position = self.scroll.offset();
        let old = position.y;
        let anchor = previous.and_then(|view| view.anchor);
        if self.seeking_end.get() {
            // GPUI consumes scroll_to_bottom on the first layout. Large
            // replies have no height until their background parse lands.
            position.y = -limit;
            self.seeking_end
                .set(texts.iter().any(|text| text.read(cx).is_parsing()));
        } else if let Some(view) = previous
            && view.bounds.size != bounds.size
        {
            if let Some(anchor) = anchor
                && let Some(text) = texts
                    .iter()
                    .find(|text| text.entity_id() == anchor.document)
                && let Some(line) = text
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
            let scroll = &reading.page.scroll;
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

            reading.replace(&"Long archived reply with wrapped lines. ".repeat(200), cx);
            reading.page.to_bottom();
            window.draw(cx).clear(cx);
            assert!(reading.text.read(cx).is_parsing());
        })
        .expect("resizing the Markdown viewer");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while cx.update(|cx| reader.read(cx).reading.text.read(cx).is_parsing()) {
        assert!(
            std::time::Instant::now() < deadline,
            "Markdown parse timed out"
        );
        cx.background_executor()
            .timer(std::time::Duration::from_millis(5))
            .await;
    }
    window
        .update(cx, |_, window, cx| {
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let scroll = reader.read(cx).reading.page.handle();
            assert!(scroll.max_offset().y > px(500.));
            assert_eq!(scroll.offset().y, -scroll.max_offset().y);
            window.remove_window();
        })
        .expect("opening the end of an asynchronously parsed reply");
}

//! Keep the same passage in view as a window or pane changes shape.
use crate::style;
use gpui_kit::StyleRefinement;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::text::{CaretAffinity, TextView, TextViewState};
use gpui_kit::{
    App, AppContext as _, Bounds, ClickEvent, Context, DismissEvent, Entity, Focusable as _,
    IntoElement, MouseButton, ParentElement as _, Pixels, Point, ScrollHandle, Styled as _,
    Subscription, Window, anchored, canvas, deferred, div, px,
};
use std::sync::Arc;
use std::{cell::Cell, rc::Rc};

pub(crate) fn activates_link(event: &ClickEvent) -> bool {
    match event {
        ClickEvent::Mouse(click) => click.up.button == MouseButton::Left,
        ClickEvent::Keyboard(_) => true,
        ClickEvent::Touch(click) => !click.long_press,
    }
}

// TextView resolves the link on mouse-up, after a normal context_menu has
// already asked for its items on mouse-down. Use its actual hit-tested URL.
pub(crate) struct LinkMenu {
    position: Point<Pixels>,
    menu: Entity<PopupMenu>,
    _dismiss: Subscription,
}

impl LinkMenu {
    pub(crate) fn bind<T: 'static>(
        document: TextView,
        cx: &Context<'_, T>,
        slot: fn(&mut T) -> &mut Option<Self>,
        open: fn(&mut T, &str, &mut Window, &mut Context<'_, T>),
        extra: fn(&T, &str) -> Option<PopupMenuItem>,
    ) -> TextView {
        let weak = cx.weak_entity();
        document.on_link_click(move |url, event, window, cx| {
            let _closed = weak.update(cx, |this, cx| {
                if activates_link(event) {
                    open(this, url, window, cx);
                } else if let ClickEvent::Mouse(click) = event
                    && click.up.button == MouseButton::Right
                {
                    let item = extra(this, url);
                    *slot(this) = Some(Self::show(
                        click.up.position,
                        url,
                        window,
                        cx,
                        slot,
                        open,
                        item,
                    ));
                }
            });
        })
    }

    fn show<T: 'static>(
        position: Point<Pixels>,
        url: &str,
        window: &mut Window,
        cx: &mut Context<'_, T>,
        slot: fn(&mut T) -> &mut Option<Self>,
        open: impl Fn(&mut T, &str, &mut Window, &mut Context<'_, T>) + 'static,
        extra: Option<PopupMenuItem>,
    ) -> Self {
        let weak = cx.weak_entity();
        let copy = url.to_owned();
        let link = copy.clone();
        let menu = PopupMenu::build(window, cx, |mut menu, window, cx| {
            if let Some(focus) = window.focused(cx) {
                menu = menu.action_context(focus);
            }
            let menu = menu
                .item(PopupMenuItem::new("Copy link").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(copy.clone()));
                }))
                .item(
                    PopupMenuItem::new("Open link").on_click(move |_, window, cx| {
                        let _closed = weak.update(cx, |this, cx| open(this, &link, window, cx));
                    }),
                );
            if let Some(item) = extra {
                menu.item(item)
            } else {
                menu
            }
        });
        let dismiss = cx.subscribe(&menu, move |this, _, _: &DismissEvent, cx| {
            *slot(this) = None;
            cx.notify();
        });
        // Text selection can return focus to the paragraph at the end of
        // pointer dispatch. Focus the popup after that handoff.
        let focus = menu.focus_handle(cx);
        window.defer(cx, move |window, cx| window.focus(&focus, cx));
        cx.notify();
        Self {
            position,
            menu,
            _dismiss: dismiss,
        }
    }

    pub(crate) fn view(&self) -> impl IntoElement + use<> {
        deferred(
            anchored()
                .position(self.position)
                .snap_to_window_with_margin(px(8.))
                .child(self.menu.clone()),
        )
        .with_priority(gpui_kit::base::POPUP_PRIORITY)
    }
}

/// A selectable document needs a focusable ancestor for keyboard Copy
/// even when the selection itself was made with the mouse.
pub(crate) fn copyable(body: gpui_kit::Stateful<gpui_kit::Div>) -> impl IntoElement {
    use gpui_kit::{StatefulInteractiveElement as _, component::menu::ContextMenuExt as _};
    body.focusable().cursor_text().context_menu(copy_menu)
}

/// Capture the selection before the menu takes focus or new output replaces it.
pub(crate) fn copy_menu(
    menu: PopupMenu,
    window: &mut gpui_kit::Window,
    cx: &mut gpui_kit::Context<'_, PopupMenu>,
) -> PopupMenu {
    let selection = gpui_kit::base::TextSelection::selected_text(window, cx);
    // TextView's plain-text serializer appends a paragraph terminator.
    let text = selection.trim_end_matches('\n');
    if text.is_empty() {
        return menu;
    }
    let text = text.to_owned();
    menu.item(PopupMenuItem::new("Copy").on_click(move |_, _, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.clone()));
    }))
}

/// File and conversation views share typography. Keep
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
    prefix_changed: Rc<Cell<bool>>,
}

impl Reading {
    #[cfg(windows)]
    pub(crate) fn visible_text(&self, cx: &App) -> Option<String> {
        let bounds = self.page.scroll.bounds();
        let text = self.text.read(cx);
        // Sample both edges so even one short line has a nonempty range.
        let edge = (bounds.size.width.min(px(1150.)) * 0.5 - px(22.)).max(px(0.));
        let offsets = |x| {
            (0_u8..=12).filter_map(move |step| {
                let y = bounds.top() + bounds.size.height * (f32::from(step) / 12.);
                let hit = text.source_offset_for_point(gpui_kit::point(x, y))?;
                let line = text.bounds_for_source_offset(hit.offset(), hit.affinity())?;
                line.intersects(&bounds).then_some(hit.offset())
            })
        };
        let first = offsets(bounds.center().x - edge).next()?;
        let last = offsets(bounds.center().x + edge).next_back()?;
        // Use the painted revision while a replacement parses. Link
        // destinations and other hidden markup are not visible hints.
        let rendered = text.rendered_text();
        let range = rendered.range_for_source(first..last)?;
        Some(rendered.as_str().get(range)?.chars().take(1024).collect())
    }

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
        use gpui_kit::InteractiveElement as _;
        self.page.view(
            div().w_full().flex().justify_center().child(copyable(
                div()
                    .id("document")
                    .w_full()
                    .max_w(px(1150.))
                    .px_5()
                    .child(document),
            )),
            vec![self.text.clone()],
        )
    }
}

impl PageScroll {
    pub(crate) fn to_bottom(&self) {
        self.seeking_end.set(true);
        self.scroll.scroll_to_bottom();
    }

    pub(crate) fn preserve_on_prefix_change(&self) {
        self.prefix_changed.set(true);
    }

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
        if (self.prefix_changed.get() || previous.bounds.size != self.scroll.bounds().size)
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
        let prefix_changed = self.prefix_changed.replace(false);
        if self.seeking_end.get() {
            // GPUI consumes scroll_to_bottom on the first layout. Large
            // replies have no height until their background parse lands.
            position.y = -limit;
            self.seeking_end
                .set(texts.iter().any(|text| text.read(cx).is_parsing()));
        } else if let Some(view) = previous
            && (prefix_changed || view.bounds.size != bounds.size)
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
            } else if prefix_changed {
                // Over a tool row there is no text anchor. A prepend moves the
                // existing content down by the increase in document height.
                position.y = view.offset + view.limit - limit;
            } else if view.offset < px(0.) {
                // Preserve the ends and approximate position over unmarked content.
                position.y = limit * (view.offset / view.limit);
            }
            position.y = position.y.clamp(-limit, px(0.));
            if prefix_changed && texts.iter().any(|text| text.read(cx).is_parsing()) {
                self.prefix_changed.set(true);
            }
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
    use gpui_kit::{Context, Render, Window, point};

    struct Reader {
        reading: Reading,
        width: Pixels,
        height: Pixels,
    }

    impl Render for Reader {
        fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
            div().flex().flex_col().w(self.width).h(self.height).child(
                self.reading
                    .view(markdown(&self.reading.text).line_height(px(20.))),
            )
        }
    }

    let opened = cx.update(|cx| {
        crate::connection::test_ui::test_only_open(
            gpui_kit::WindowOptions::default(),
            cx,
            |_, cx| {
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
            },
        )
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

            #[cfg(windows)]
            {
                let line = "Compile [SottoRenderer](HiddenPath.rs).";
                reading.replace(line, cx);
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                let excerpt = reading.visible_text(cx).expect("one visible line");
                assert!(excerpt.contains("SottoRenderer"), "{excerpt}");
                assert!(!excerpt.contains("HiddenPath"));
            }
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
        })
        .expect("opening the end of an asynchronously parsed reply");
    window
        .update(cx, |_, window, cx| {
            let reading = reader.read(cx).reading.clone();
            reading.replace("Copy these words", cx);
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let line = reading
                .text
                .read(cx)
                .bounds_for_source_offset(2, CaretAffinity::Downstream)
                .expect("first line");
            let y = line.center().y;
            crate::connection::test_ui::drag(point(px(20.), y), point(px(200.), y), window, cx);
            window.draw(cx).clear(cx);
            assert_eq!(
                gpui_kit::base::TextSelection::selected_text(window, cx).trim(),
                "Copy these words"
            );
            crate::connection::test_ui::copy_and_open_menu(
                "Copy these words",
                point(px(48.), y),
                window,
                cx,
            );
            window.draw(cx).clear(cx);
        })
        .expect("selecting Markdown");
    window
        .update(cx, |_, window, cx| {
            crate::connection::test_ui::check_copy_menu("Copy these words", window, cx);
            window.remove_window();
        })
        .expect("checking Markdown copy menu");
}

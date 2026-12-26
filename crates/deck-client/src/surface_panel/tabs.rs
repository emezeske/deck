//! The list of a tab bar's tabs, offered once they no longer all fit, and the
//! fades where the bar cuts them off.
//!
//! The dock keeps its bar's scroll position to itself, so each tab's title
//! records where it was drawn and the end of the bar works out the rest.
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui_kit::component::dock::DockArea;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::popover::{Popover, PopoverState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Anchor, App, AppContext as _, Bounds, Context, Div, Entity, EntityId, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement as _, Pixels, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, canvas, div,
    fill, linear_color_stop, linear_gradient, point, prelude::FluentBuilder as _, px, size, svg,
};

use super::SurfacePanel;
use crate::connection::ConnectionEvent;
use crate::style::{self, Indicator};
use crate::{assets, workspace};

/// The list button and the gap after it. Counted out when deciding whether
/// the tabs fit: the button takes room from them, so without this one that
/// just fits would make it come and go on every frame.
const BUTTON: Pixels = px(20.);
const GAP: Pixels = px(4.);
/// What the library draws around a title, and before the end of the bar.
const TAB_PADDING: Pixels = px(12.);
const END_PADDING: Pixels = px(9.);
const FADE: Pixels = px(16.);
const LIST_HEIGHT: Pixels = px(420.);

/// Where one tab's title was last drawn.
#[derive(Clone, Copy, Debug)]
struct Place {
    title: Bounds<Pixels>,
    /// The part of its tab that shows.
    shown: Bounds<Pixels>,
}

/// What the last frame showed of a tab bar.
#[derive(Clone, Debug, Default, PartialEq)]
struct Strip {
    /// The tabs need more room than the bar has without the list button.
    crowded: bool,
    /// The tabs scrolled out of view, in order.
    hidden: Vec<bool>,
}

/// Every tab of a group keeps a copy of its bar's `Strip`, since the end of
/// the bar is drawn by whichever one is selected.
#[derive(Clone, Default)]
pub(super) struct Drawn {
    place: Rc<Cell<Option<Place>>>,
    strip: Rc<RefCell<Strip>>,
}

impl Drawn {
    /// Records where a title is. Goes inside it, and draws nothing.
    pub(super) fn track(&self) -> impl IntoElement + use<> {
        let place = Rc::clone(&self.place);
        canvas(
            move |title, window, _| {
                let shown = window.content_mask().bounds;
                place.set(Some(Place { title, shown }));
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full()
    }
}

/// The bar's visible part, given where it ends and whether that includes the
/// list button.
fn measure(places: &[Place], end: Pixels, button: bool) -> Option<(Strip, Bounds<Pixels>)> {
    // The dock draws a lone tab as a title across the whole pane.
    if places.len() < 2 {
        return None;
    }
    let (first, last) = (places.first()?, places.last()?);
    let visible = |place: &&Place| place.shown.size.width > px(0.);
    // A tab that is cut off shows from the very start of the bar.
    let start = places
        .iter()
        .filter(visible)
        .map(|place| place.shown.left())
        .reduce(Pixels::min)?;
    let row = places.iter().find(visible)?.shown;
    let needed = last.title.right() - first.title.left() + TAB_PADDING * 2.;
    let room = end - start + if button { BUTTON + GAP } else { px(0.) };
    let hidden = places
        .iter()
        .map(|place| {
            let shown = place.shown.right().min(place.title.right())
                - place.shown.left().max(place.title.left());
            shown < place.title.size.width / 2.
        })
        .collect();
    Some((
        Strip {
            crowded: needed > room,
            hidden,
        },
        Bounds::new(point(start, row.top()), size(end - start, row.size.height)),
    ))
}

/// The most pressing thing the hidden tabs have to say, if any does.
fn pressing(badges: impl Iterator<Item = Option<Indicator>>) -> Option<Indicator> {
    let rank = |badge: &Indicator| match badge {
        Indicator::Approval => 3,
        Indicator::Failed => 2,
        Indicator::Finished => 1,
        Indicator::Online | Indicator::Offline | Indicator::Working | Indicator::Waiting => 0,
    };
    badges
        .flatten()
        .filter(|badge| rank(badge) > 0)
        .max_by_key(rank)
}

impl SurfacePanel {
    pub(super) fn tab_icon(&self, badge: Option<Indicator>, cx: &App) -> Option<Div> {
        self.icon(cx).map(|icon| {
            style::icon(
                svg()
                    .path(assets::icon_path(icon))
                    .size_full()
                    .text_color(assets::icon_color(icon)),
                badge,
            )
        })
    }

    /// The end of the tab bar: the list of its tabs when they do not all fit,
    /// then `new`, the button for another one.
    pub(super) fn bar_end(&self, new: impl IntoElement, cx: &Context<'_, Self>) -> Div {
        let own = cx.entity_id();
        let strip = self.drawn.strip.borrow().clone();
        let mut drawn = Vec::new();
        let mut badges = Vec::new();
        if let Some(dock) = &self.dock(cx) {
            for panel in tabs(dock, own, cx) {
                // This one is being updated, so it cannot be read.
                let panel = if panel.entity_id() == own {
                    self
                } else {
                    panel.read(cx)
                };
                let hidden = strip.hidden.get(drawn.len()).copied().unwrap_or(false);
                badges.push(hidden.then(|| panel.indicator(cx)).flatten());
                drawn.push(panel.drawn.clone());
            }
        }
        let button = strip.crowded;
        let weak = cx.weak_entity();
        let base: Hsla = cx.theme().tab_bar;
        let edges = canvas(
            move |bounds, _, cx| {
                // The tabs come before the end of the bar, so these places
                // are this frame's.
                let places: Vec<_> = drawn.iter().filter_map(|tab| tab.place.get()).collect();
                let measured = measure(&places, bounds.left() - END_PADDING, button);
                let (strip, area) = measured.unzip();
                let strip = strip.unwrap_or_default();
                if drawn.iter().any(|tab| *tab.strip.borrow() != strip) {
                    for tab in &drawn {
                        tab.strip.replace(strip.clone());
                    }
                    cx.defer(move |cx| {
                        let _closed = weak.update(cx, |_, cx| cx.notify());
                    });
                }
                let area = area?;
                let first = places.first()?.title.left() - TAB_PADDING;
                let last = places.last()?.title.right() + TAB_PADDING;
                Some((
                    area,
                    first < area.left() - px(1.),
                    last > area.right() + px(1.),
                ))
            },
            move |_, edges, window, _| {
                let Some((area, before, after)) = edges else {
                    return;
                };
                let fade = size(FADE.min(area.size.width), area.size.height);
                let solid = linear_color_stop(base, 0.);
                let clear = linear_color_stop(base.opacity(0.), 1.);
                if before {
                    let bounds = Bounds::new(area.origin, fade);
                    window.paint_quad(fill(bounds, linear_gradient(90., solid, clear)));
                }
                if after {
                    let origin = point(area.right() - fade.width, area.top());
                    let bounds = Bounds::new(origin, fade);
                    window.paint_quad(fill(bounds, linear_gradient(270., solid, clear)));
                }
            },
        )
        .absolute()
        .size_full();
        h_flex()
            .relative()
            .h_full()
            .gap(GAP)
            .child(edges)
            .when(button, |end| {
                end.child(list_button(own, pressing(badges.into_iter()), cx))
            })
            .child(new)
    }

    fn dock(&self, cx: &App) -> Option<Entity<DockArea>> {
        self.connection.read(cx).dock.as_ref()?.upgrade()
    }

    /// What the agent in this tab is doing, as Home shows it.
    pub(super) fn indicator(&self, cx: &App) -> Option<Indicator> {
        let machine = crate::file_ops::Peer::from(self.connection.read(cx))?.key;
        crate::fleet::badge(&(machine, self.surface), cx)
    }
}

/// The tabs in the same bar as `anchor`, in order.
fn tabs(dock: &Entity<DockArea>, anchor: EntityId, cx: &App) -> Vec<Entity<SurfacePanel>> {
    let area = dock.read(cx);
    workspace::tab_group(area, anchor.into())
        .unwrap_or_default()
        .iter()
        .filter_map(|id| area.panel(*id)?.view().downcast::<SurfacePanel>().ok())
        .collect()
}

fn list_button(
    anchor: EntityId,
    badge: Option<Indicator>,
    cx: &Context<'_, SurfacePanel>,
) -> Popover {
    let label = match badge {
        Some(Indicator::Approval) => "All tabs (a hidden one needs you)",
        Some(Indicator::Failed) => "All tabs (a hidden one failed)",
        Some(Indicator::Finished) => "All tabs (a hidden one finished)",
        _ => "All tabs",
    };
    let source = cx.weak_entity();
    Popover::new("tab-list")
        .anchor(Anchor::TopRight)
        .trigger(
            style::icon_action(cx, "tab-list-trigger")
                .xsmall()
                .w(BUTTON)
                .tab_stop(false)
                .child(style::icon(
                    svg()
                        .path(gpui_kit::assets::IconName::Menu.path())
                        .size_full()
                        .text_color(style::muted()),
                    badge,
                ))
                .tooltip(label)
                .accessibility_label(label),
        )
        .content(move |_, window, cx| {
            let popup = cx.weak_entity();
            let source = source.clone();
            window.use_keyed_state("tab-list", cx, |window, cx| {
                TabList::new(anchor, source, popup, window, cx)
            })
        })
}

struct TabList {
    anchor: EntityId,
    source: WeakEntity<SurfacePanel>,
    popup: WeakEntity<PopoverState>,
    input: Entity<InputState>,
    /// The row Enter opens, among those that match.
    chosen: usize,
    scroll: ScrollHandle,
    _change: Subscription,
}

impl TabList {
    fn new(
        anchor: EntityId,
        source: WeakEntity<SurfacePanel>,
        popup: WeakEntity<PopoverState>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter tabs"));
        #[cfg(windows)]
        super::sotto::field(&input, "Filter tabs", window, cx);
        let change = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            InputEvent::Change => {
                this.chosen = 0;
                this.scroll.scroll_to_item(0);
                cx.notify();
            }
            InputEvent::PressEnter { .. } => {
                if let Some(panel) = this.matches(cx).get(this.chosen) {
                    this.open(&panel.clone(), window, cx);
                }
            }
            _ => {}
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let mut list = Self {
            anchor,
            source,
            popup,
            input,
            chosen: 0,
            scroll: ScrollHandle::new(),
            _change: change,
        };
        let selected = list
            .matches(cx)
            .iter()
            .position(|panel| panel.read(cx).active);
        list.chosen = selected.unwrap_or(0);
        list.scroll.scroll_to_item(list.chosen);
        list
    }

    fn matches(&self, cx: &App) -> Vec<Entity<SurfacePanel>> {
        let Some(dock) = self
            .source
            .upgrade()
            .and_then(|panel| panel.read(cx).dock(cx))
        else {
            return Vec::new();
        };
        let filter = self.input.read(cx).value().trim().to_lowercase();
        let mut tabs = tabs(&dock, self.anchor, cx);
        tabs.retain(|panel| {
            let title = panel.read(cx).title_text(cx).to_lowercase();
            title.contains(&filter)
        });
        tabs
    }

    fn open(&self, panel: &Entity<SurfacePanel>, window: &mut Window, cx: &mut App) {
        // Closing gives the focus back to the old tab, so it comes first.
        let _closed = self.popup.update(cx, |popup, cx| popup.dismiss(window, cx));
        let surface = panel.read(cx).surface;
        let connection = panel.read(cx).connection.clone();
        connection.update(cx, |_, cx| cx.emit(ConnectionEvent::Select(surface, None)));
    }

    fn on_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<'_, Self>) {
        let step = match event.keystroke.key.as_str() {
            "up" => -1,
            "down" => 1,
            _ => return,
        };
        cx.stop_propagation();
        let count = self.matches(cx).len();
        if count > 0 {
            self.chosen = workspace::cycled(self.chosen.min(count - 1), count, step);
            self.scroll.scroll_to_item(self.chosen);
            cx.notify();
        }
    }
}

impl Render for TabList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let tabs = self.matches(cx);
        let view = window.viewport_size();
        let width = (view.width - px(60.)).clamp(px(200.), px(420.));
        let height = (view.height - px(160.)).clamp(px(60.), LIST_HEIGHT);
        let rows = tabs.iter().enumerate().map(|(index, tab)| {
            let panel = tab.read(cx);
            let title: SharedString = panel.title_text(cx);
            let icon = panel.tab_icon(panel.indicator(cx), cx);
            let current = panel.active;
            let tab = tab.clone();
            style::row(div().id(("tab", tab.entity_id())), index == self.chosen)
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .children(icon)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when(current, |title| title.text_color(style::accent()))
                        .child(title),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.open(&tab, window, cx)))
        });
        let rows: Vec<_> = rows.collect();
        let panel = v_flex()
            .w(width)
            .text_sm()
            .text_color(style::foreground())
            .capture_key_down(cx.listener(Self::on_key));
        #[cfg(windows)]
        let panel = panel.children(super::sotto::inline(self.input.read(cx), cx));
        let panel = panel.child(div().mb_1().child(Input::new(&self.input).cleanable(true)));
        if rows.is_empty() {
            return panel.child(
                div()
                    .p_2()
                    .text_color(style::muted())
                    .child("No matching tabs"),
            );
        }
        panel.child(
            div()
                .relative()
                .child(
                    v_flex()
                        .id("tabs")
                        .max_h(height)
                        .pr(style::SCROLL_GUTTER)
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .children(rows),
                )
                .child(style::scrollbar("tab-list-bar", &self.scroll)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tabs of the given title widths, scrolled left by `offset`, in a bar
    /// that runs from 100 to `end`.
    fn places(widths: &[f32], offset: f32, end: f32) -> Vec<Place> {
        let mut left = 100. - offset;
        widths
            .iter()
            .map(|width| {
                let (tab, right) = (left, left + width + 24.);
                left = right;
                let (from, to) = (tab.clamp(100., end), right.clamp(100., end));
                Place {
                    title: Bounds::new(point(px(tab + 12.), px(8.)), size(px(*width), px(20.))),
                    shown: Bounds::new(point(px(from), px(0.)), size(px(to - from), px(36.))),
                }
            })
            .collect()
    }

    #[test]
    fn a_bar_is_crowded_only_when_its_tabs_do_not_fit() {
        let measured = |widths: &[f32], offset, end, button| {
            measure(&places(widths, offset, end), px(end), button)
                .unwrap()
                .0
        };
        assert!(!measured(&[76., 76.], 0., 300., false).crowded);
        assert!(measured(&[76., 76., 76.], 0., 300., false).crowded);
        // Exactly 200 wide: fits, and must go on fitting when an earlier
        // frame's button has taken its share.
        assert!(!measured(&[76., 76.], 0., 276., true).crowded);
        assert!(measured(&[76., 78.], 0., 276., true).crowded);
        assert!(measure(&places(&[900.], 0., 300.), px(300.), false).is_none());
    }

    #[test]
    fn scrolled_out_tabs_are_hidden_on_both_sides() {
        let places = places(&[76., 76., 76., 76.], 100., 300.);
        let (strip, area) = measure(&places, px(300.), true).unwrap();
        assert_eq!(strip.hidden, [true, false, false, true]);
        assert_eq!((area.left(), area.right()), (px(100.), px(300.)));
    }

    #[test]
    fn hidden_tabs_report_what_needs_the_user_first() {
        use Indicator::{Approval, Finished, Waiting, Working};
        let of = |badges: &[Option<Indicator>]| pressing(badges.iter().copied());
        assert_eq!(of(&[Some(Finished), None, Some(Approval)]), Some(Approval));
        assert_eq!(of(&[Some(Working), Some(Finished)]), Some(Finished));
        assert_eq!(of(&[Some(Working), Some(Waiting), None]), None);
    }
}

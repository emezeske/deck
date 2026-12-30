//! Shared window and session controls use Deck's terminal palette.
use crate::grid_view::color;
use deck_protocol::palette;
use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarHandle, ScrollbarMode};
use gpui_kit::component::{Icon, Sizable as _, WindowExt as _, h_flex};
use gpui_kit::{
    App, Div, Easing, Hsla, IntoElement, ParentElement as _, ScrollHandle, Styled as _,
    TimedTransformation, Transformation, Window, div, px, svg,
};
use std::time::Duration;

pub(crate) fn confirm<E: IntoElement + 'static>(
    title: &'static str,
    action: &'static str,
    content: impl Fn() -> E + 'static,
    window: &mut Window,
    cx: &mut App,
    accept: impl FnOnce(&mut Window, &mut App) + 'static,
) {
    choices(
        title,
        vec![action],
        content,
        window,
        cx,
        move |_, window, cx| accept(window, cx),
    );
}

/// The first choice is primary. Confirmation always requires a click.
pub(crate) fn choices<E: IntoElement + 'static>(
    title: &'static str,
    actions: Vec<&'static str>,
    content: impl Fn() -> E + 'static,
    window: &mut Window,
    cx: &mut App,
    accept: impl FnOnce(usize, &mut Window, &mut App) + 'static,
) {
    use std::{cell::RefCell, rc::Rc};
    let accept = Rc::new(RefCell::new(Some(accept)));
    let stacked = actions.len() > 1;
    let extra = if stacked {
        px(34.) * f32::from(u16::try_from(actions.len()).unwrap_or(u16::MAX))
    } else {
        px(0.)
    };
    // Bring a cross-window drop target forward while Deck is active.
    // A delayed confirmation must not steal focus from another application.
    if cx.active_window().is_some() {
        window.activate_window();
    }
    dialog(title, content, extra, window, cx, move |cx| {
        let footer = if stacked {
            gpui_kit::component::v_flex().gap_1()
        } else {
            h_flex().justify_end().gap_2()
        };
        let cancel = quiet("decline")
            .label("Cancel")
            .on_click(|_, window, cx| window.close_dialog(cx));
        let mut buttons = Vec::new();
        for (index, &action) in actions.iter().enumerate() {
            let accept = accept.clone();
            let button = if index == 0 {
                primary("accept", cx)
            } else {
                quiet(("choice", index))
            };
            let button = if stacked { button.w_full() } else { button };
            buttons.push(button.label(action).on_click(move |_, window, cx| {
                let callback = accept.borrow_mut().take();
                if let Some(callback) = callback {
                    window.close_dialog(cx);
                    callback(index, window, cx);
                }
            }));
        }
        if stacked {
            footer.children(buttons).child(cancel.w_full())
        } else {
            footer.child(cancel).children(buttons)
        }
    });
}

pub(crate) fn alert(title: &'static str, message: String, window: &mut Window, cx: &mut App) {
    dialog(
        title,
        move || div().child(message.clone()),
        px(0.),
        window,
        cx,
        |cx| {
            h_flex().justify_end().child(
                primary("dismiss-alert", cx)
                    .label("Close")
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            )
        },
    );
}

pub(crate) fn dialog<E: IntoElement + 'static>(
    title: &'static str,
    content: impl Fn() -> E + 'static,
    extra: gpui_kit::Pixels,
    window: &mut Window,
    cx: &mut App,
    footer: impl Fn(&App) -> Div + 'static,
) {
    window.open_dialog(cx, move |dialog, window, cx| {
        let height = (window.viewport_size().height - px(156.) - extra).clamp(px(60.), px(300.));
        dialog
            .centered()
            .entrance(gpui_kit::component::dialog::DialogEntrance::None)
            .w(px(460.))
            .bg(background())
            .text_color(foreground())
            .border_color(border())
            .title(title)
            .close_button(false)
            .overlay_closable(false)
            // Require an explicit click. Enter may still be held from the
            // key event that opened a modal over a destructive operation.
            .on_ok(|_, _, _| false)
            .child(capped("dialog-body", height, div().text_sm().child(content()), window, cx))
            .footer(footer(cx))
    });
}

/// Windows still reports Segoe UI as its interface font. Windows 11 also has
/// this redrawn version, whose Text style is made for small sizes and is
/// slightly heavier. `None` where it is missing, such as on Windows 10.
fn interface_font(cx: &App) -> Option<&'static str> {
    const FAMILY: &str = "Segoe UI Variable Text";
    let installed = cfg!(target_os = "windows")
        && cx
            .text_system()
            .all_font_names()
            .iter()
            .any(|name| name == FAMILY);
    installed.then_some(FAMILY)
}

pub(crate) fn init(cx: &mut App) {
    use gpui_kit::component::{Theme, ThemeMode};
    Theme::change(ThemeMode::Dark, None, cx);
    let interface_font = interface_font(cx);
    Theme::update(cx, |theme| {
        if let Some(family) = interface_font {
            theme.font_family = family.into();
        }
        theme.background = background();
        theme.foreground = foreground();
        theme.muted_foreground = muted();
        theme.border = border();
        theme.secondary_foreground = foreground();
        theme.popover_foreground = foreground();
        theme.tab_foreground = muted();
        theme.tab_active_foreground = foreground();
        theme.tab_active = background();
        theme.table_head = hover();
        theme.table_head_foreground = foreground();
        theme.table_hover = hover();
        // Built-in views such as Diff use the theme for both axes.
        theme.scrollbar_mode = ScrollbarMode::Always;
        theme.scrollbar_thumb = thumb();
        theme.scrollbar_thumb_hover = muted();
        // Dark ghost buttons paint half of the accent over the surface.
        theme.accent = tone(241);
        theme.accent_foreground = foreground();
        theme.link = accent();
        theme.link_hover = gpui_kit::rgb(0x0099_d6ff).into();
    });
}

pub(crate) fn title_bar(title: impl Into<gpui_kit::SharedString>) -> gpui_kit::component::TitleBar {
    gpui_kit::component::TitleBar::new()
        .bg(background())
        .border_color(border())
        .text_sm()
        .child(
            h_flex()
                .min_w_0()
                .max_w(gpui_kit::relative(0.45))
                .gap_2()
                .child(gpui_kit::img("deck/icon.png").size(px(18.)).flex_none())
                .child(div().min_w_0().truncate().child(title.into())),
        )
}

pub(crate) fn page() -> Div {
    gpui_kit::component::v_flex()
        .size_full()
        .text_sm()
        .bg(background())
        .text_color(foreground())
}

pub(crate) fn toolbar() -> Div {
    h_flex()
        .flex_none()
        .px_2()
        .py_1()
        .gap_1()
        .border_b_1()
        .border_color(border())
}

pub(crate) fn tab(
    title: impl Into<gpui_kit::SharedString>,
    selected: bool,
) -> gpui_kit::Stateful<Div> {
    use gpui_kit::InteractiveElement as _;
    let title = title.into();
    h_flex()
        .id(title.clone())
        .h_full()
        .px_1()
        .cursor_pointer()
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(if selected { foreground() } else { muted() })
        .border_b_2()
        .border_color(if selected { accent() } else { background() })
        .hover(|tab| tab.text_color(accent()))
        .child(title)
}

pub(crate) fn row(row: gpui_kit::Stateful<Div>, selected: bool) -> gpui_kit::Stateful<Div> {
    use gpui_kit::InteractiveElement as _;
    let row = row.cursor_pointer().rounded_sm();
    if selected {
        row.bg(accent().opacity(0.2))
    } else {
        row.hover(|row| row.bg(hover()))
    }
}

pub(crate) fn action(id: impl Into<gpui_kit::ElementId>) -> Button {
    Button::new(id).small()
}

pub(crate) fn quiet(id: impl Into<gpui_kit::ElementId>) -> Button {
    action(id).ghost()
}

pub(crate) fn outlined(cx: &App, id: impl Into<gpui_kit::ElementId>) -> Button {
    action(id)
        .outline()
        .custom(icon_style(cx).foreground(foreground()).color(border()))
}

pub(crate) fn selector(cx: &App, id: impl Into<gpui_kit::ElementId>) -> Button {
    outlined(cx, id).child(Icon::new(gpui_kit::assets::IconName::ChevronDown).xsmall())
}

pub(crate) fn icon_selector(cx: &App, id: impl Into<gpui_kit::ElementId>) -> Button {
    selector(cx, id).custom(icon_style(cx))
}

/// An [`icon_selector`] whose current choice deserves a second look.
pub(crate) fn warning_selector(cx: &App, id: impl Into<gpui_kit::ElementId>) -> Button {
    selector(cx, id)
        .icon(Icon::new(gpui_kit::assets::IconName::TriangleAlert))
        .custom(
            icon_style(cx)
                .foreground(tone(214))
                .hover_foreground(tone(214)),
        )
}

pub(crate) fn button(label: &'static str) -> Button {
    quiet(label).label(label)
}

pub(crate) const SCROLL_GUTTER: gpui_kit::Pixels = px(14.);

/// Start the next page while a few rows are still available to scroll.
pub(crate) fn near_list_end(visible_end: usize, loaded: usize) -> bool {
    visible_end != 0 && loaded.saturating_sub(visible_end) <= 4
}

fn thumb() -> Hsla {
    tone(242)
}

pub(crate) fn scrollbar(
    id: impl Into<gpui_kit::ElementId>,
    handle: &(impl ScrollbarHandle + Clone),
) -> Scrollbar {
    Scrollbar::vertical(handle)
        .id(id)
        .mode(ScrollbarMode::Always)
        .styles(|s| {
            s.thumb(|t| t.bg(thumb()).width(px(7.)))
                .thumb_hover(|t| t.bg(muted()))
                .thumb_active(|t| t.bg(foreground()))
        })
}

pub(crate) fn tone(index: u8) -> Hsla {
    color(palette::indexed(index))
}

pub(crate) fn background() -> Hsla {
    color(palette::BACKGROUND)
}

pub(crate) fn foreground() -> Hsla {
    color(palette::FOREGROUND)
}

pub(crate) fn muted() -> Hsla {
    tone(248)
}

pub(crate) fn border() -> Hsla {
    tone(237)
}

pub(crate) fn hover() -> Hsla {
    tone(236)
}

pub(crate) fn accent() -> Hsla {
    tone(75)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Indicator {
    Online,
    Offline,
    Working,
    /// Idle until background work it started ends.
    Waiting,
    Approval,
    Failed,
    /// Stopped working since its tab was last on screen.
    Finished,
}

pub(super) fn icon(image: impl IntoElement, indicator: Option<Indicator>) -> Div {
    let icon = div().relative().size_4().flex_none().child(image);
    let Some(indicator) = indicator else {
        return icon;
    };
    let color = match indicator {
        Indicator::Online | Indicator::Finished => tone(2),
        Indicator::Offline => muted(),
        Indicator::Working | Indicator::Waiting => accent(),
        Indicator::Approval | Indicator::Failed => error(),
    };
    let dot = div()
        .size(px(7.))
        .rounded_full()
        .border_1()
        .border_color(color);
    let badge = div()
        .absolute()
        .right(px(-3.))
        .bottom(px(-2.))
        .rounded_full()
        .p(px(1.))
        .bg(background());
    icon.child(match indicator {
        Indicator::Offline => badge.child(dot),
        Indicator::Working => badge.child(
            svg()
                .path("deck/dot.svg")
                .size(px(7.))
                .text_color(color)
                .with_timed_transformation(
                    TimedTransformation::new(Duration::from_secs(2))
                        .from(Transformation::alpha(0.45))
                        .to(Transformation::alpha(1.))
                        .with_easing(Easing::EaseInOut)
                        .alternate()
                        .with_max_fps(10.),
                ),
        ),
        Indicator::Failed => badge.child(dot.rounded_none().bg(color)),
        Indicator::Online | Indicator::Waiting | Indicator::Approval | Indicator::Finished => {
            badge.child(dot.bg(color))
        }
    })
}

/// Turns without redrawing the view around it. An `Animation`, which the
/// component library's spinner uses, redraws a whole conversation on every
/// frame of the display for as long as its agent works.
pub(crate) fn spinner() -> impl IntoElement {
    svg()
        .path("icons/loader.svg")
        .size_4()
        .flex_none()
        .text_color(accent())
        .with_timed_transformation(
            TimedTransformation::rotation(Duration::from_millis(800), Transformation::default())
                .with_easing(Easing::EaseInOut)
                .with_max_fps(30.),
        )
}

fn icon_style(cx: &App) -> ButtonCustomVariant {
    ButtonCustomVariant::new(cx)
        .foreground(muted())
        .hover(tone(239))
        .hover_foreground(foreground())
        .active(tone(241))
}

pub(crate) fn icon_button(
    cx: &App,
    id: impl Into<gpui_kit::ElementId>,
    icon: impl Into<Icon>,
    label: &'static str,
) -> Button {
    icon_action(cx, id)
        .icon(Icon::new(icon))
        .tooltip(label)
        .accessibility_label(label)
}

pub(crate) fn icon_action(cx: &App, id: impl Into<gpui_kit::ElementId>) -> Button {
    action(id).custom(icon_style(cx))
}

pub(crate) fn toggle(id: &'static str, on: bool, cx: &App) -> Button {
    let button = action(id);
    if on {
        button.custom(
            ButtonCustomVariant::new(cx)
                .color(accent().opacity(0.23))
                .foreground(accent())
                .hover(accent().opacity(0.35))
                .active(accent().opacity(0.42))
                .shadow(false),
        )
    } else {
        button.ghost()
    }
}

pub(crate) fn error() -> Hsla {
    tone(9)
}

pub(crate) fn primary(id: impl Into<gpui_kit::ElementId>, cx: &App) -> Button {
    action(id).custom(
        ButtonCustomVariant::new(cx)
            .color(tone(4))
            .foreground(tone(15))
            .hover(tone(12))
            .active(tone(25))
            .shadow(false),
    )
}

pub(super) fn header() -> Div {
    h_flex()
        .h(px(48.))
        .flex_none()
        .gap_1()
        .px_3()
        .border_b_1()
        .border_color(border())
}

pub(crate) fn at_bottom(handle: &ScrollHandle) -> bool {
    handle.max_offset().y + handle.offset().y <= px(0.5)
}

/// Put immediately before a streaming scroll area. At prepaint the handle
/// still has the last frame's limit and the latest wheel or drag position.
/// Check every layout, including late Markdown parses and composer resizes.
pub(crate) fn follow_tail(handle: &ScrollHandle) -> impl IntoElement + use<> {
    let handle = handle.clone();
    gpui_kit::canvas(
        move |_, _, _| {
            if at_bottom(&handle) {
                handle.scroll_to_bottom();
            }
        },
        |_, (), _, _| {},
    )
    .absolute()
    .inset_0()
}

/// Keep the bar outside the scrolled content so its track stays fixed.
pub(crate) fn scrollable(
    id: &'static str,
    handle: &ScrollHandle,
    content: impl IntoElement,
) -> Div {
    use gpui_kit::{InteractiveElement as _, StatefulInteractiveElement as _};
    div()
        .relative()
        .flex_1()
        .min_h_0()
        .child(
            div()
                .id(id)
                .size_full()
                .overflow_y_scroll()
                .track_scroll(handle)
                .child(content),
        )
        .child(scrollbar((id, 0usize), handle))
}

/// Short messages size to their contents. Only long ones need a scrollbar.
pub(crate) fn capped(
    id: impl Into<gpui_kit::ElementId>,
    height: gpui_kit::Pixels,
    content: impl IntoElement,
    window: &mut gpui_kit::Window,
    cx: &mut App,
) -> impl IntoElement {
    let id = id.into();
    let handle = window
        .use_keyed_state(id.clone(), cx, |_, _| ScrollHandle::new())
        .read(cx)
        .clone();
    capped_scroll(id, height, content, &handle)
}

pub(crate) fn capped_scroll(
    id: impl Into<gpui_kit::ElementId>,
    height: gpui_kit::Pixels,
    content: impl IntoElement,
    handle: &ScrollHandle,
) -> gpui_kit::Stateful<Div> {
    use gpui_kit::{InteractiveElement as _, StatefulInteractiveElement as _};
    div()
        .id(id)
        .relative()
        .min_h_0()
        .child(
            div()
                .id("message")
                .max_h(height)
                .pr(SCROLL_GUTTER)
                .overflow_y_scroll()
                .track_scroll(handle)
                .child(content),
        )
        .child(scrollbar("scroll", handle))
}

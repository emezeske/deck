//! One local preview per utterance. The recording owns the lifetime, even
//! when a hidden pane keeps its last rendered elements around.
use super::{Bus, Deck, Preview};
use crate::style;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, ScrollHandle, Styled as _, Task, Window,
    assets::IconName,
    component::{h_flex, v_flex},
    div, px,
};
use std::{rc::Rc, time::Duration};
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND},
        UI::WindowsAndMessaging::SetPropW,
    },
    core::w,
};

pub(super) struct Live {
    id: u64,
    owner: FocusHandle,
    pub(super) words: Entity<Words>,
    _tracking: Task<()>,
}

pub(crate) struct Words {
    id: u64,
    stable: String,
    tentative: String,
    focus: FocusHandle,
    scroll: ScrollHandle,
}

impl Live {
    #[cfg(feature = "test-support")]
    pub(super) fn test_only_cancel(&self, window: &mut Window, cx: &mut App) {
        let bounds = self.words.read(cx).scroll.bounds();
        let close = gpui_kit::point(bounds.right() + px(19.), bounds.center().y);
        crate::connection::test_ui::drag(close, close, window, cx);
        assert!(self.owner.is_focused(window), "cancel took input focus");
    }

    #[cfg(feature = "test-support")]
    pub(super) fn test_only_rendered(&self, window: &mut Window, cx: &mut App) {
        let words = self.words.read(cx);
        assert!(
            words.focus.is_rendered(window),
            "preview missing from visible target"
        );
        assert_eq!(words.tentative, "and list the modified files");
        let text = words.scroll.bounds().center();
        crate::connection::test_ui::drag(text, text, window, cx);
        assert!(self.owner.is_focused(window), "preview took input focus");
        Self::update(self.id, &"multiple lines\n".repeat(12), "last", cx);
        Self::update(self.id + 1, "", "other recording", cx);
        window.draw(cx).clear(cx);
        let words = self.words.read(cx);
        assert_eq!(words.tentative, "last");
        assert!(words.scroll.max_offset().y > px(0.));
        assert_eq!(words.scroll.offset().y, -words.scroll.max_offset().y);
    }

    pub(super) fn start(
        id: u64,
        hwnd: isize,
        token: isize,
        owner: FocusHandle,
        window: &Window,
        cx: &mut App,
    ) -> Rc<Self> {
        let words = cx.new(|cx| Words {
            id,
            stable: String::new(),
            tentative: String::new(),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        });
        let focus = words.read(cx).focus.clone();
        let handle = window.window_handle();
        let tracking = cx.spawn(async move |cx| {
            let mut marker = None;
            loop {
                let Ok(visible) = handle.update(cx, |_, window, _| {
                    window.is_visible() && focus.is_rendered(window)
                }) else {
                    break;
                };
                if !visible {
                    marker = None;
                } else if marker.is_none() {
                    // SAFETY: The property is only a nonzero generation number.
                    match unsafe {
                        SetPropW(
                            HWND(hwnd as _),
                            w!("Sotto.Preview.v1"),
                            Some(HANDLE(token as _)),
                        )
                    } {
                        Ok(()) => marker = Some(Preview { hwnd, token }),
                        Err(error) => {
                            tracing::warn!(%error,"registering dictation preview");
                            break;
                        }
                    }
                }
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
            }
        });
        let live = Rc::new(Self {
            id,
            owner,
            words,
            _tracking: tracking,
        });
        cx.global_mut::<Bus>().preview = Rc::downgrade(&live);
        live
    }

    pub(super) fn update(id: u64, stable: &str, tentative: &str, cx: &mut App) {
        if let Some(live) = cx
            .global::<Bus>()
            .preview
            .upgrade()
            .filter(|live| live.id == id)
        {
            live.words.update(cx, |words, cx| {
                stable.clone_into(&mut words.stable);
                tentative.clone_into(&mut words.tentative);
                cx.notify();
            });
        }
    }
}

pub(crate) fn inline(input: &impl Focusable, cx: &App) -> Option<Entity<Words>> {
    let live = cx.try_global::<Bus>()?.preview.upgrade()?;
    (live.owner == input.focus_handle(cx)).then(|| live.words.clone())
}

impl Render for Words {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let id = self.id;
        let view = cx.entity_id();
        let mut words = v_flex().text_sm().text_color(style::foreground());
        if self.stable.is_empty() && self.tentative.is_empty() {
            words = words.child("Listening…");
        } else {
            if !self.stable.is_empty() {
                words = words.child(self.stable.clone());
            }
            if !self.tentative.is_empty() {
                words = words.child(
                    div()
                        .text_color(style::muted())
                        .child(self.tentative.clone()),
                );
            }
        }
        h_flex()
            // The handle tracks visibility only. Clicking the live words
            // must leave keyboard focus in the original field.
            .track_focus(&self.focus)
            .on_any_mouse_down(|_, window, _| window.prevent_default())
            .w_full()
            .gap_2()
            .child(style::follow_tail(&self.scroll))
            .child(div().flex_1().min_w_0().child(style::capped_scroll(
                "sotto-preview",
                px(94.),
                words,
                &self.scroll,
            )))
            .child(
                style::icon_button(cx, "cancel-dictation", IconName::X, "Cancel dictation")
                    .on_click(move |_, _, cx| {
                        let bus = cx.global::<Bus>();
                        if bus
                            .preview
                            .upgrade()
                            .is_some_and(|p| p.words.entity_id() == view)
                            && bus
                                .sender
                                .as_ref()
                                .is_none_or(|s| s.try_send(Deck::Cancel { id }).is_err())
                        {
                            tracing::warn!("Sotto cancellation undelivered");
                        }
                    }),
            )
    }
}

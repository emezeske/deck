//! Capture the edit before recording and reply on the original connection
//! even after blur. The preview never edits the destination.
use super::{Bus, Deck, Outcome, Registration, Sotto, install, pipe, vocabulary};
use gpui_kit::base::input::{InputBaseState, InputModeKind};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EntityInputHandler as _, FocusHandle, Focusable as _,
    Window,
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Sender;

pub(crate) struct Receipt {
    sender: Sender<Deck>,
    id: u64,
}

impl Receipt {
    pub(crate) fn finish(self, outcome: Outcome) {
        if self
            .sender
            .try_send(Deck::Result {
                id: self.id,
                outcome,
            })
            .is_err()
        {
            tracing::warn!("Sotto receipt undelivered");
        }
    }
}

type Finish = Box<dyn FnOnce(String, Receipt, &mut Window, &mut App)>;
type Capture = Box<dyn Fn(&Window, &mut App) -> Option<Pending>>;

pub(crate) struct Pending {
    pub(crate) label: String,
    pub(crate) terms: Vec<String>,
    pub(crate) finish: Finish,
}

pub(crate) struct Endpoint {
    registration: Registration,
    focus: FocusHandle,
    capture: Capture,
    active: Option<Active>,
}

struct Active {
    start: Instant,
    receipt: Receipt,
    finish: Finish,
    _preview: std::rc::Rc<super::Live>,
}

impl Endpoint {
    fn invalidate(&mut self) {
        self.registration.new_gesture();
        if let Some(active) = &mut self.active {
            active.finish = Box::new(|_, receipt, _, _| receipt.finish(Outcome::Held));
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn test_only_focused(window: &Window, cx: &App) -> Entity<Self> {
        let field = cx
            .global::<Bus>()
            .fields
            .iter()
            .filter_map(|(_, weak)| weak.upgrade())
            .find(|field| field.read(cx).focus.is_focused(window))
            .expect("focused Sotto target");
        let endpoint = field.read(cx);
        assert!(endpoint.focus.is_rendered(window));
        if window.is_window_active() {
            assert!(
                endpoint.registration.advertised(),
                "focused input has no Sotto property"
            );
        }
        field
    }

    #[cfg(feature = "test-support")]
    fn test_only_begin(
        window: &mut Window,
        cx: &mut App,
    ) -> (Entity<Self>, tokio::sync::mpsc::Receiver<Deck>) {
        let endpoint = Self::test_only_focused(window, cx);
        let (sender, mut replies) = tokio::sync::mpsc::channel(4);
        let original = cx.global_mut::<Bus>().sender.replace(sender);
        endpoint.update(cx, |field, cx| {
            if !window.is_window_active() {
                field.registration.register();
            }
            let begin = Sotto::Begin {
                id: 42,
                window: field.registration.hwnd,
                token: field.registration.hotkey,
                reply: false,
            };
            field.receive(&pipe::Notice::Message(begin), window, cx);
        });
        cx.global_mut::<Bus>().sender = original;
        assert!(matches!(
            replies.try_recv(),
            Ok(Deck::Context { id: 42, .. })
        ));
        (endpoint, replies)
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn test_only_preview(
        window: &mut Window,
        cx: &mut App,
    ) -> impl FnOnce(Option<&str>, &mut Window, &mut App) + use<> {
        let (endpoint, mut replies) = Self::test_only_begin(window, cx);
        super::dispatch(
            &pipe::Notice::Message(Sotto::Preview {
                id: 42,
                stable: "Check the current branch".into(),
                tentative: "and list the modified files".into(),
            }),
            cx,
        );
        move |transcript, window, cx| {
            let live = cx.global::<Bus>().preview.upgrade().expect("recording");
            live.test_only_rendered(window, cx);
            if transcript.is_none() {
                let (sender, mut messages) = tokio::sync::mpsc::channel(1);
                let original = cx.global_mut::<Bus>().sender.replace(sender);
                live.test_only_cancel(window, cx);
                cx.global_mut::<Bus>().sender = original;
                assert!(matches!(messages.try_recv(), Ok(Deck::Cancel { id: 42 })));
            }
            drop(live);
            if window.is_visible() {
                let field = endpoint.read(cx);
                // SAFETY: Read only this test window's scalar generation.
                let token = unsafe {
                    windows::Win32::UI::WindowsAndMessaging::GetPropW(
                        windows::Win32::Foundation::HWND(field.registration.hwnd as _),
                        windows::core::w!("Sotto.Preview.v1"),
                    )
                };
                assert_eq!(token.0 as isize, field.registration.hotkey);
            }
            endpoint.update(cx, |field, cx| {
                let message = match transcript {
                    Some(text) => Sotto::Commit {
                        id: 42,
                        text: text.into(),
                    },
                    None => Sotto::Cancel { id: 42 },
                };
                field.receive(&pipe::Notice::Message(message), window, cx);
            });
            if transcript.is_some() {
                assert!(matches!(
                    replies.try_recv(),
                    Ok(Deck::Result {
                        id: 42,
                        outcome: Outcome::Inserted
                    })
                ));
            }
            assert!(cx.global::<Bus>().preview.upgrade().is_none());
            assert!(replies.try_recv().is_err());
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn test_only_dictate(
        text: &str,
        window: &mut Window,
        cx: &mut App,
        during: impl FnOnce(&mut Window, &mut App),
    ) -> Outcome {
        let (endpoint, mut replies) = Self::test_only_begin(window, cx);
        during(window, cx);
        endpoint.update(cx, |field, cx| {
            let commit = Sotto::Commit {
                id: 42,
                text: text.into(),
            };
            field.receive(&pipe::Notice::Message(commit), window, cx);
            field.receive(
                &pipe::Notice::Message(Sotto::Commit {
                    id: 42,
                    text: text.into(),
                }),
                window,
                cx,
            );
        });
        let Ok(Deck::Result { id: 42, outcome }) = replies.try_recv() else {
            panic!("missing dictation result")
        };
        assert!(replies.try_recv().is_err());
        outcome
    }

    pub(crate) fn focused(&mut self, window: &Window) {
        // Dismissing a draft can restore focus before GPUI delivers on_focus.
        // Keep the same token if a new recording has already started.
        if !self.registration.advertised() {
            self.registration.new_gesture();
        }
        self.refresh(window);
    }

    fn refresh(&self, window: &Window) {
        if window.is_window_active()
            && self.focus.is_focused(window)
            && self.focus.is_rendered(window)
        {
            self.registration.register();
        } else {
            self.registration.clear();
        }
    }

    pub(super) fn receive(
        &mut self,
        notice: &pipe::Notice,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        use pipe::Notice;
        match notice {
            Notice::Lost if self.active.is_some() => {
                self.active = None;
                cx.notify();
            }
            Notice::Message(Sotto::Begin {
                id,
                window: handle,
                token,
                reply: false,
            }) if self.registration.hwnd == *handle
                && self.registration.hotkey == *token
                && self.registration.advertised()
                && self.focus.is_focused(window)
                && self.focus.is_rendered(window) =>
            {
                let Some(sender) = cx.global::<Bus>().sender.clone() else {
                    return;
                };
                let Some(Pending {
                    label,
                    terms,
                    finish,
                }) = (self.capture)(window, cx)
                else {
                    return;
                };
                if sender
                    .try_send(Deck::Context {
                        id: *id,
                        label,
                        terms,
                    })
                    .is_ok()
                {
                    self.active = Some(Active {
                        start: Instant::now(),
                        receipt: Receipt { sender, id: *id },
                        finish,
                        _preview: super::Live::start(
                            *id,
                            *handle,
                            *token,
                            self.focus.clone(),
                            window,
                            cx,
                        ),
                    });
                    cx.notify();
                } else {
                    tracing::warn!("Sotto context undelivered");
                }
            }
            Notice::Message(Sotto::Cancel { id } | Sotto::Commit { id, .. })
                if self.active.as_ref().is_some_and(|r| r.receipt.id == *id) =>
            {
                cx.notify();
                if let Some(Active {
                    start,
                    receipt,
                    finish,
                    ..
                }) = self.active.take()
                    && let Notice::Message(Sotto::Commit { text, .. }) = notice
                {
                    if start.elapsed() > Duration::from_mins(31)
                        || text.trim().is_empty()
                        || text.chars().any(|c| c.is_control() && c != '\n')
                    {
                        receipt.finish(Outcome::Held);
                    } else {
                        finish(text.clone(), receipt, window, cx);
                    }
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn bind<T: 'static>(
    focus: FocusHandle,
    window: &mut Window,
    cx: &mut Context<'_, T>,
    capture: impl Fn(&Window, &mut App) -> Option<Pending> + 'static,
) -> Entity<Endpoint> {
    install(cx);
    let field = cx.new(|cx: &mut Context<'_, Endpoint>| {
        // A dock tab also tracks its terminal's handle around the draft.
        // Returning from the draft changes the exact focus within that tab.
        cx.on_focus(&focus, window, |field, window, _| {
            field.focused(window);
        })
        .detach();
        cx.on_blur(&focus, window, |field, _, _| field.registration.clear())
            .detach();
        cx.observe_window_activation(window, |field, window, _| field.refresh(window))
            .detach();
        // A new tab can already have focus on its first render. The focus
        // listeners activate after that frame, and is_rendered reads the
        // previous frame until drawing completes.
        let weak = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            if let Some(field) = weak.upgrade() {
                field.read(cx).refresh(window);
            }
        });
        Endpoint {
            registration: Registration::new(window),
            focus,
            capture: Box::new(capture),
            active: None,
        }
    });
    cx.observe(&field, |_, _, cx| cx.notify()).detach();
    let bus = cx.global_mut::<Bus>();
    bus.fields.retain(|(_, weak)| weak.upgrade().is_some());
    bus.fields.push((window.window_handle(), field.downgrade()));
    field
}

pub(crate) fn field<M: InputModeKind, T: 'static>(
    input: &Entity<InputBaseState<M>>,
    label: &'static str,
    window: &mut Window,
    cx: &mut Context<'_, T>,
) {
    let focus = input.read(cx).focus_handle(cx);
    let weak = input.downgrade();
    let endpoint = bind(focus, window, cx, move |window, cx| {
        let field = weak.upgrade()?;
        let state = field.read(cx);
        if !state.is_editable() || state.is_composing() || state.selections().len() != 1 {
            return None;
        }
        let value = state.value();
        let range = state.selected_range();
        let terms = vocabulary::contextual(
            &[],
            [value.get(range.clone())?, "", &value, ""],
            &[],
            &crate::surface_panel::dictation::visible(window, cx),
        );
        let weak = weak.clone();
        Some(Pending {
            label: label.into(),
            terms,
            finish: Box::new(move |text, receipt, window, cx| {
                let inserted = weak
                    .update(cx, |input, cx| {
                        if !input.focus_handle(cx).is_rendered(window)
                            || !input.is_editable()
                            || input.is_composing()
                            || input.value() != value
                            || input.selected_range() != range
                            || input.selections().len() != 1
                        {
                            return false;
                        }
                        let text = if M::MULTI_LINE {
                            text
                        } else {
                            text.replace('\n', " ")
                        };
                        let mut insert = text.trim().to_owned();
                        if range.is_empty() {
                            if value[..range.start].ends_with(char::is_alphanumeric)
                                && insert.starts_with(char::is_alphanumeric)
                            {
                                insert.insert(0, ' ');
                            }
                            if insert.ends_with(char::is_alphanumeric)
                                && value[range.end..].starts_with(char::is_alphanumeric)
                            {
                                insert.push(' ');
                            }
                        }
                        let mut expected = value.to_string();
                        expected.replace_range(range, &insert);
                        input.replace_text_in_range(None, &insert, window, cx);
                        input.value().as_ref() == expected
                    })
                    .unwrap_or(false);
                receipt.finish(if inserted {
                    Outcome::Inserted
                } else {
                    Outcome::Held
                });
            }),
        })
    });
    let mut range = input.read(cx).selected_range();
    endpoint.update(cx, |_, cx| {
        cx.subscribe(input, |field, _, event, _| {
            if matches!(event, gpui_kit::component::input::InputEvent::Change) {
                field.invalidate();
            }
        })
        .detach();
        cx.observe_in(input, window, move |field, input, window, cx| {
            let next = input.read(cx).selected_range();
            if range != next {
                range = next;
                field.invalidate();
            }
            field.refresh(window);
        })
        .detach();
    });
    input.update(cx, |_, cx| {
        cx.on_release(move |_, _| drop(endpoint)).detach();
    });
}

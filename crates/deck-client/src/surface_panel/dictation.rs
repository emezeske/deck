//! A PTY has no reliable cursor revision. Dictate into a local review
//! field there. Neovim can compare and apply on its own event loop.
use super::{
    SurfacePanel,
    sotto::{self, Outcome, Pending},
};
use crate::style;
use deck_protocol::{
    ClientMessage, SurfaceKind,
    control::{Command, Reply},
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Styled as _, Window,
    assets::IconName,
    component::{
        Disableable as _,
        input::{Input, InputState},
        v_flex,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Sources(Vec<gpui_kit::WeakEntity<SurfacePanel>>);
impl gpui_kit::Global for Sources {}

pub(super) fn track(cx: &mut Context<'_, SurfacePanel>) {
    let panel = cx.weak_entity();
    if !cx.has_global::<Sources>() {
        cx.set_global(Sources::default());
    }
    let sources = &mut cx.global_mut::<Sources>().0;
    sources.retain(|source| source.upgrade().is_some());
    sources.push(panel);
}

// Strip directories before tokenizing. A space in a private folder name
// can otherwise turn one of its words into a standalone spelling hint.
pub(super) fn pane_filename(path: &str) -> Option<&str> {
    path.rsplit(['/', '\\']).next().filter(|s| !s.is_empty())
}

pub(crate) fn visible(window: &Window, cx: &App) -> Vec<String> {
    let Some(sources) = cx.try_global::<Sources>() else {
        return vec![];
    };
    sources
        .0
        .iter()
        .rev()
        .filter_map(|weak| {
            let owner = weak.upgrade()?;
            let panel = owner.read(cx);
            if !panel.focus_handle.is_rendered(window) {
                return None;
            }
            let connection = panel.connection.read(cx);
            match &connection.surfaces.get(&panel.surface)?.kind {
                SurfaceKind::Markdown { .. } => panel.preview.as_ref()?.read(cx).visible_text(cx),
                SurfaceKind::Git { .. } => panel.repository.as_ref()?.read(cx).visible_diff(cx),
                SurfaceKind::Output => connection.controls.as_ref()?.read(cx).visible_output(),
                SurfaceKind::Neovim => {
                    let grid = connection.grid(panel.surface)?;
                    Some(pane_filename(grid.editor_path.as_deref()?)?.to_owned())
                }
                _ => None,
            }
        })
        .take(3)
        .collect()
}

#[derive(Default)]
pub(super) struct GridVoice {
    endpoint: Option<Entity<sotto::Endpoint>>,
    pending: Option<Entity<InputState>>,
    review: Option<Entity<InputState>>,
    stale: bool,
}

impl GridVoice {
    pub(super) fn invalidate(&mut self) {
        self.stale = true;
    }
}

fn single_line(text: &str) -> bool {
    !text.trim().is_empty()
        && !text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

impl SurfacePanel {
    pub(super) fn bind_dictation(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.voice.endpoint.is_some() {
            return;
        }
        let weak = cx.weak_entity();
        self.voice.endpoint = Some(sotto::bind(
            self.focus_handle.clone(),
            window,
            cx,
            move |window, cx| {
                let owner = weak.upgrade()?;
                let panel = owner.read(cx);
                let peer = panel.peer(cx)?;
                let connection = panel.connection.read(cx);
                let surface = panel.surface;
                let info = connection.surfaces.get(&surface)?;
                if !info.running || panel.ended {
                    return None;
                }
                let generation = panel.input_generation;
                let weak = weak.clone();
                let terms = sotto::vocabulary::contextual(&[], [""; 4], &[], &visible(window, cx));
                match &info.kind {
                    SurfaceKind::Terminal { .. } if panel.voice.review.is_none() => Some(Pending {
                        label: format!("{} / Terminal draft", peer.machine),
                        terms,
                        finish: Box::new(move |text, receipt, window, cx| {
                            let staged = weak
                                .update(cx, |panel, cx| {
                                    panel.same_target(&peer, generation, cx)
                                        && panel.stage_command(&text, window, cx)
                                })
                                .unwrap_or(false);
                            receipt.finish(if staged {
                                Outcome::Inserted
                            } else {
                                Outcome::Held
                            });
                        }),
                    }),
                    SurfaceKind::Neovim => Some(Self::editor_capture(
                        weak, peer, surface, generation, terms, cx,
                    )),
                    _ => None,
                }
            },
        ));
    }

    fn same_target(&self, peer: &crate::file_ops::Peer, generation: u64, cx: &App) -> bool {
        !self.ended
            && generation == self.input_generation
            && self.peer(cx).is_some_and(|p| p.key == peer.key)
    }

    fn stage_command(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let text = text.replace(['\n', '\u{2028}', '\u{2029}'], " ");
        if self.voice.review.is_some() || !single_line(&text) {
            return false;
        }
        let draft = self
            .voice
            .pending
            .take()
            .unwrap_or_else(|| cx.new(|cx| InputState::new(window, cx)));
        draft.update(cx, |field, cx| field.set_value(text, window, cx));
        sotto::field(&draft, "Terminal draft", window, cx);
        cx.subscribe(&draft, |_, _, event, cx| {
            if matches!(event, gpui_kit::component::input::InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        if self.focus_handle.is_focused(window) && window.is_window_active() {
            draft.update(cx, |field, cx| field.focus(window, cx));
        }
        self.voice.review = Some(draft);
        self.voice.stale = false;
        cx.notify();
        true
    }

    fn editor_capture(
        weak: gpui_kit::WeakEntity<Self>,
        peer: crate::file_ops::Peer,
        surface: deck_protocol::SurfaceId,
        generation: u64,
        terms: Vec<String>,
        cx: &App,
    ) -> Pending {
        let (sender, ticket) = std::sync::mpsc::channel();
        let started = Instant::now();
        let label = format!("{} / Neovim", peer.machine);
        let host = peer.clone();
        cx.background_executor()
            .spawn(async move {
                match host.connect().and_then(|mut link| {
                    link.call(Command::EditorDictation {
                        surface,
                        edit: None,
                    })
                }) {
                    Ok(Reply::EditorTicket(Some(ticket)))
                        if started.elapsed() < Duration::from_millis(300) =>
                    {
                        if sender.send(ticket).is_err() {
                            tracing::debug!("dictation cancelled before editor capture");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error,"capturing Neovim insertion");
                    }
                    _ => {}
                }
            })
            .detach();
        Pending {
            label,
            terms,
            finish: Box::new(move |text, receipt, _, cx| {
                let valid = weak.upgrade().is_some_and(|owner| {
                    let panel = owner.read(cx);
                    panel.same_target(&peer, generation, cx)
                });
                let Some(ticket) = ticket.try_recv().ok().filter(|_| valid) else {
                    receipt.finish(Outcome::Held);
                    return;
                };
                cx.background_executor()
                    .spawn(async move {
                        let result = peer.connect().and_then(|mut link| {
                            link.call(Command::EditorDictation {
                                surface,
                                edit: Some((ticket, text)),
                            })
                        });
                        receipt.finish(match result {
                            Ok(Reply::Done) => Outcome::Inserted,
                            Ok(Reply::EditorTicket(None)) => Outcome::Held,
                            Err(error) => {
                                tracing::warn!(%error,"Neovim dictation receipt");
                                Outcome::Unknown
                            }
                            _ => Outcome::Unknown,
                        });
                    })
                    .detach();
            }),
        }
    }

    fn dismiss_command(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.voice.review = None;
        window.focus(&self.focus_handle, cx);
        // The draft can disappear before the next frame reports the focus change.
        // A second hotkey should work as soon as the grid has focus again.
        if let Some(endpoint) = &self.voice.endpoint {
            endpoint.update(cx, |field, _| field.focused(window));
        }
        cx.notify();
    }

    fn reviewed_command(&self, cx: &App) -> Option<String> {
        if self.voice.stale || self.ended || self.peer(cx).is_none() || self.grid_recording(cx) {
            return None;
        }
        let field = self.voice.review.as_ref()?.read(cx);
        let text = field.value();
        (!field.is_composing() && single_line(&text)).then(|| text.to_string())
    }

    fn paste_command(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(text) = self.reviewed_command(cx) {
            self.invalidate_drop();
            self.selection = None;
            self.request(
                ClientMessage::Paste {
                    surface: self.surface,
                    text,
                },
                cx,
            );
            self.dismiss_command(window, cx);
        }
    }

    pub(super) fn grid_recording(&self, cx: &App) -> bool {
        sotto::inline(self, cx).is_some()
            || self
                .voice
                .review
                .as_ref()
                .is_some_and(|draft| sotto::inline(draft.read(cx), cx).is_some())
    }

    pub(super) fn with_dictation(
        &mut self,
        content: impl IntoElement,
        editor: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let preview = sotto::inline(self, cx);
        if editor {
            let Some(preview) = preview else {
                return content.into_any_element();
            };
            let cursor = self
                .connection
                .read(cx)
                .grid(self.surface)
                .and_then(|grid| grid.cursor);
            return div()
                .size_full()
                .relative()
                .overflow_hidden()
                .child(content)
                .child(editor_preview(preview, cursor, self.geometry.clone()))
                .into_any_element();
        }
        if preview.is_some() {
            self.voice.pending.get_or_insert_with(|| {
                cx.new(|cx| InputState::new(window, cx).placeholder("Command"))
            });
        } else {
            self.voice.pending = None;
        }
        let Some(input) = self.voice.review.as_ref().or(self.voice.pending.as_ref()) else {
            return content.into_any_element();
        };
        let preview = preview.or_else(|| sotto::inline(input.read(cx), cx));
        let listening = preview.is_some();
        let toolbar = style::toolbar()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .mr_1()
                    .child(Input::new(input).disabled(self.voice.review.is_none())),
            )
            .child(
                style::primary("paste-dictation", cx)
                    .label("Paste")
                    .disabled(self.reviewed_command(cx).is_none())
                    .tooltip(if self.voice.stale {
                        "Session changed. Copy the text to keep it."
                    } else {
                        "Paste without pressing Enter"
                    })
                    .on_click(cx.listener(|panel, _, window, cx| {
                        panel.paste_command(window, cx);
                    })),
            )
            .when(!listening, |row| {
                row.child(
                    style::icon_button(cx, "discard-dictation", IconName::X, "Discard draft")
                        .on_click(
                            cx.listener(|panel, _, window, cx| panel.dismiss_command(window, cx)),
                        ),
                )
            });
        v_flex()
            .size_full()
            .child(div().flex_1().min_h_0().relative().child(content))
            .children(preview.map(|words| div().px_2().pt_1().child(words)))
            .child(toolbar)
            .into_any_element()
    }
}

// Measure against this frame's grid. Neither a long utterance nor a pane
// resize should move the insertion point or cover it with the preview.
fn editor_preview(
    words: impl IntoElement + 'static,
    cursor: Option<deck_protocol::Cursor>,
    geometry: std::rc::Rc<std::cell::Cell<Option<crate::selection::Geometry>>>,
) -> impl IntoElement {
    use gpui_kit::{AvailableSpace, canvas, point, size};
    canvas(
        move |_, window, cx| {
            let crate::selection::Geometry { bounds, cell } = geometry.get()?;
            let cursor = cursor?;
            let width = bounds.size.width.min(px(420.));
            if width < px(84.) {
                return None;
            }
            let anchor = point(
                bounds.left() + cell.width * f32::from(cursor.column),
                bounds.top() + cell.height * f32::from(cursor.row),
            );
            if !bounds.contains(&anchor) {
                return None;
            }
            let mut card = div()
                .occlude()
                .w(width)
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(style::border())
                .bg(style::background())
                .shadow_md()
                .child(words)
                .into_any_element();
            let measured = card.layout_as_root(
                size(AvailableSpace::Definite(width), AvailableSpace::MaxContent),
                window,
                cx,
            );
            let gap = px(5.);
            let x = (anchor.x - px(8.))
                .clamp(bounds.left(), (bounds.right() - width).max(bounds.left()));
            let above = anchor.y - gap - measured.height;
            let below = anchor.y + cell.height + gap;
            let y = if above >= bounds.top() {
                above
            } else if below + measured.height <= bounds.bottom() {
                below
            } else {
                return None;
            };
            card.prepaint_at(point(x, y), window, cx);
            Some(card)
        },
        |_, card, window, cx| {
            if let Some(mut card) = card {
                card.paint(window, cx);
            }
        },
    )
    .absolute()
    .inset_0()
}

#[cfg(feature = "test-support")]
impl SurfacePanel {
    pub(crate) fn test_only_close_button(&self, cx: &App) -> gpui_kit::Point<gpui_kit::Pixels> {
        let draft = self.test_only_review(cx);
        let bounds = draft.read(cx).input_bounds();
        gpui_kit::point(
            self.geometry.get().expect("painted grid").bounds.right() - px(4.),
            bounds.center().y,
        )
    }

    pub(crate) fn test_only_discarded(&self, window: &Window) {
        assert!(self.voice.review.is_none(), "draft still open");
        assert!(
            self.focus_handle.is_focused(window),
            "grid has lost focus after dismissing draft"
        );
    }

    pub(crate) fn test_only_review(&self, cx: &App) -> Entity<InputState> {
        assert_eq!(
            self.reviewed_command(cx).as_deref(),
            Some("cargo test --workspace")
        );
        self.voice.review.clone().expect("terminal editor")
    }

    pub(crate) fn test_only_paste(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let generation = self.input_generation;
        self.paste_command(window, cx);
        assert!(self.voice.review.is_none());
        assert_ne!(
            generation, self.input_generation,
            "a pending path drop is still valid"
        );
        assert!(self.stage_command("never paste", window, cx));
        self.invalidate_session(cx);
        self.paste_command(window, cx);
        assert!(self.voice.review.is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_cannot_submit_or_inject_keys() {
        assert!(single_line("cargo test --workspace"));
        for invalid in [
            " ",
            "run\nnext",
            "bad\r",
            "a\tb",
            "bad\x1b[A",
            "bad\u{2028}",
        ] {
            assert!(!single_line(invalid));
        }
    }
}

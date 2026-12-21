//! An agent's questions, all shown at once. Answers stay editable in any
//! order until the whole set is sent, since an agent asks once and reads
//! every answer together.
use super::{composer, editor, submit_key};
use crate::style;
use deck_protocol::live::Ask;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, ScrollHandle, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window,
    assets::IconName,
    base::SelectableText,
    component::{Disableable as _, Icon, Sizable as _, h_flex, input::TextareaState, v_flex},
    div,
    prelude::FluentBuilder as _,
    px,
};
use std::collections::BTreeSet;

/// Taller than a single question needs; a long set scrolls. A short window
/// keeps part of its height for the conversation the questions are about.
const HEIGHT: gpui_kit::Pixels = px(420.);
const WINDOW_SHARE: f32 = 0.45;

pub(super) struct Form {
    asks: Vec<Ask>,
    slots: Vec<Slot>,
    /// Set while an answer is on its way, so the set is sent once.
    pub(super) busy: bool,
    /// The question cards are this list's direct children, so Enter can
    /// bring the next one into view by index.
    scroll: ScrollHandle,
    _typing: Vec<Subscription>,
}

struct Slot {
    chosen: BTreeSet<usize>,
    typed: Entity<TextareaState>,
}

pub(super) enum Reply {
    /// The answers, one list per question in order.
    Answers(Vec<Vec<String>>),
    /// Decline the whole request, as a tool approval's Decline does.
    Cancel,
}

impl EventEmitter<Reply> for Form {}

impl Form {
    /// `focus` puts the caret in the first answer field.
    pub(super) fn new(
        asks: Vec<Ask>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let mut slots = Vec::new();
        let mut typing = Vec::new();
        for (index, ask) in asks.iter().enumerate() {
            let placeholder = if ask.options.is_empty() {
                "Type your answer"
            } else {
                "Or type your own answer"
            };
            let typed = cx.new(|cx| composer(window, cx, placeholder, true));
            typing.push(
                cx.subscribe_in(&typed, window, move |form, _, event, window, cx| {
                    if matches!(event, gpui_kit::component::input::InputEvent::Change) {
                        form.typed(index, cx);
                    }
                    if submit_key(event) {
                        form.entered(index, window, cx);
                    }
                }),
            );
            slots.push(Slot {
                chosen: BTreeSet::new(),
                typed,
            });
        }
        if focus && let Some(first) = slots.first() {
            first.typed.update(cx, |field, cx| field.focus(window, cx));
        }
        Self {
            asks,
            slots,
            busy: false,
            scroll: ScrollHandle::new(),
            _typing: typing,
        }
    }

    fn answer(&self, index: usize, cx: &gpui_kit::App) -> Vec<String> {
        let (Some(ask), Some(slot)) = (self.asks.get(index), self.slots.get(index)) else {
            return Vec::new();
        };
        let mut answer: Vec<String> = slot
            .chosen
            .iter()
            .filter_map(|&choice| ask.options.get(choice))
            .map(|choice| choice.label.clone())
            .collect();
        let typed = slot.typed.read(cx).value();
        let typed = typed.trim();
        if !typed.is_empty() {
            answer.push(typed.to_owned());
        }
        answer
    }

    fn answered(&self, cx: &gpui_kit::App) -> usize {
        (0..self.asks.len())
            .filter(|&index| !self.answer(index, cx).is_empty())
            .count()
    }

    /// A typed answer replaces a single choice, as choosing replaces typing.
    fn typed(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        let multiple = self.asks.get(index).is_some_and(|ask| ask.multiple);
        if let Some(slot) = self.slots.get_mut(index)
            && !multiple
            && !slot.typed.read(cx).value().trim().is_empty()
        {
            slot.chosen.clear();
        }
        cx.notify();
    }

    fn choose(
        &mut self,
        index: usize,
        choice: usize,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let (Some(ask), Some(slot)) = (self.asks.get(index), self.slots.get_mut(index)) else {
            return;
        };
        if ask.multiple {
            if !slot.chosen.remove(&choice) {
                slot.chosen.insert(choice);
            }
        } else {
            slot.chosen = BTreeSet::from([choice]);
            slot.typed
                .update(cx, |field, cx| field.set_value("", window, cx));
        }
        // One single-choice question needs nothing more, as in the agents'
        // own pickers.
        if self.asks.len() == 1 && !ask.multiple {
            self.submit(cx);
        }
        cx.notify();
    }

    /// Enter keeps the answer and moves down to the next question, or from
    /// the last one back to the first still unanswered. Only a lone
    /// question is sent from the keyboard; with more, the set stays open
    /// for review until Submit.
    fn entered(&mut self, index: usize, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.asks.len() == 1 {
            self.submit(cx);
            return;
        }
        let next = if index + 1 < self.asks.len() {
            Some(index + 1)
        } else {
            (0..index).find(|&other| self.answer(other, cx).is_empty())
        };
        if let Some(next) = next
            && let Some(slot) = self.slots.get(next)
        {
            slot.typed.update(cx, |field, cx| field.focus(window, cx));
            self.scroll.scroll_to_item(next);
        }
        cx.notify();
    }

    fn submit(&mut self, cx: &mut Context<'_, Self>) {
        if self.busy || self.answered(cx) != self.asks.len() {
            return;
        }
        let answers = (0..self.asks.len())
            .map(|index| self.answer(index, cx))
            .collect();
        cx.emit(Reply::Answers(answers));
    }

    fn cancel(&mut self, cx: &mut Context<'_, Self>) {
        if !self.busy {
            cx.emit(Reply::Cancel);
        }
    }

    fn question(&self, index: usize, cx: &mut Context<'_, Self>) -> impl IntoElement + use<> {
        let ask = &self.asks[index];
        let slot = &self.slots[index];
        let done = !self.answer(index, cx).is_empty();
        let mut heading = h_flex().gap_2().items_center().child(
            Icon::new(if done {
                IconName::CircleCheck
            } else {
                IconName::Circle
            })
            .small()
            .text_color(if done { style::tone(2) } else { style::muted() }),
        );
        if self.asks.len() > 1 {
            heading = heading.child(div().text_color(style::muted()).child(format!(
                "{} of {}",
                index + 1,
                self.asks.len()
            )));
        }
        if !ask.header.is_empty() {
            heading = heading.child(
                div()
                    .px_1p5()
                    .rounded_sm()
                    .bg(style::accent().opacity(0.2))
                    .text_color(style::accent())
                    .text_xs()
                    .child(ask.header.clone()),
            );
        }
        let mut card = v_flex()
            .gap_1p5()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(style::border())
            .child(heading)
            .child(crate::reading::copyable(
                div()
                    .id(("question-text", index))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(SelectableText::new(
                        ("question-lines", index),
                        ask.question.clone(),
                    )),
            ));
        for (choice, option) in ask.options.iter().enumerate() {
            let chosen = slot.chosen.contains(&choice);
            let marker = match (ask.multiple, chosen) {
                (true, true) => IconName::SquareCheck,
                (true, false) => IconName::Square,
                (false, true) => IconName::CircleCheck,
                (false, false) => IconName::Circle,
            };
            let mut text = v_flex().min_w_0().child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .child(option.label.clone()),
            );
            if !option.description.is_empty() {
                text = text.child(
                    div()
                        .text_color(style::muted())
                        .child(option.description.clone()),
                );
            }
            card = card.child(
                style::row(
                    h_flex()
                        .id(("choice", index * 64 + choice))
                        .items_start()
                        .gap_2()
                        .px_2()
                        .py_1(),
                    chosen,
                )
                .child(
                    div()
                        .w(px(16.))
                        .flex_none()
                        .text_color(style::muted())
                        .child(format!("{}.", choice + 1)),
                )
                .child(
                    Icon::new(marker)
                        .small()
                        .flex_none()
                        .mt(px(2.))
                        .text_color(if chosen {
                            style::accent()
                        } else {
                            style::muted()
                        }),
                )
                .child(text)
                .on_click(cx.listener(move |form, _, window, cx| {
                    form.choose(index, choice, window, cx);
                })),
            );
        }
        card.child(editor(&slot.typed, self.busy))
    }
}

impl Render for Form {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let questions = (0..self.asks.len())
            .map(|index| self.question(index, cx).into_any_element())
            .collect::<Vec<_>>();
        let answered = self.answered(cx);
        let total = self.asks.len();
        // Wraps in a narrow split rather than clipping the count.
        let footer = h_flex()
            .flex_wrap()
            .gap_2()
            .justify_end()
            .items_center()
            .when(total > 1, |footer| {
                footer.child(
                    div()
                        .text_color(style::muted())
                        .child(format!("{answered} of {total} answered")),
                )
            })
            .child(
                style::outlined(cx, "cancel-questions")
                    .label("Cancel")
                    .disabled(self.busy)
                    .on_click(cx.listener(|form, _, _, cx| form.cancel(cx))),
            )
            .child(
                style::primary("submit-answers", cx)
                    .label(if total > 1 {
                        "Submit answers"
                    } else {
                        "Submit"
                    })
                    .disabled(self.busy || answered != total)
                    .on_click(cx.listener(|form, _, _, cx| form.submit(cx))),
            );
        let list = div()
            .relative()
            .min_h_0()
            .child(
                v_flex()
                    .id("questions")
                    .gap_2()
                    .max_h(HEIGHT.min(window.viewport_size().height * WINDOW_SHARE))
                    .pr(style::SCROLL_GUTTER)
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(questions),
            )
            .child(style::scrollbar("questions-scroll", &self.scroll));
        // The line sets the questions apart from the conversation above,
        // which shares their background.
        v_flex()
            .gap_2()
            .pt_2()
            .border_t_1()
            .border_color(style::border())
            .child(list)
            .child(footer)
    }
}

//! Complete a room mention without moving focus out of the message draft.
use super::{Home, Place, Thread, style};
use deck_protocol::control::{Directory, Message, mention};
use gpui_kit::component::input::{
    Enter, Escape, IndentInline, Input, InputState, MoveDown, MoveUp,
};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, ScrollHandle,
    Styled as _, Window, div, point, prelude::FluentBuilder as _, px,
};
use std::{collections::BTreeSet, ops::Range};

const ROW: f32 = 30.;
const VISIBLE: usize = 6;

struct Choice {
    address: Option<String>,
    name: String,
}

pub(super) struct Picker {
    range: Range<usize>,
    choices: Vec<Choice>,
    selected: usize,
    scroll: ScrollHandle,
}

fn token(text: &str, cursor: usize) -> Option<Range<usize>> {
    let before = text.get(..cursor)?;
    let word = before.split_whitespace().next_back()?;
    let query = mention(word)?;
    // Match the host's standalone tokens. Never join a completed
    // address to the remainder of a word beyond the caret.
    let rest = text[cursor..].trim_start_matches([',', '.', ':', '!', '?']);
    if !before.ends_with(word)
        || query.contains('@')
        || query.len() + 1 != word.len()
        || !(rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return None;
    }
    Some(cursor - word.len()..cursor)
}

fn choices(
    directory: &Directory,
    thread: &Thread,
    history: &[Message],
    query: &str,
) -> Vec<Choice> {
    let query = query.to_lowercase();
    // Subscription lists are private to each host. For custom rooms
    // suggest known participants, never the whole global directory.
    let (room, members) = match thread {
        Thread::Room(room) if room.starts_with("#room/") => {
            let participants = history
                .iter()
                .flat_map(|message| std::iter::once(&message.sender).chain(message.recipients()))
                .collect::<BTreeSet<_>>();
            ("#global", Some(participants))
        }
        Thread::Room(room) => (room.as_str(), None),
        Thread::Direct(a, b) => ("#global", Some(BTreeSet::from([a, b]))),
    };
    let mut choices = Vec::new();
    for (machine, session) in directory.room_agents(room) {
        let person = machine.participant(session);
        if members
            .as_ref()
            .is_some_and(|set| !set.contains(&person.address))
        {
            continue;
        }
        let location = deck_protocol::paths::location(person.project.as_deref(), &person.machine);
        let provider = crate::assets::application(session.icon);
        let mut name = format!("{}/{}", machine.name, session.id.0);
        let title = person.title.to_lowercase();
        if !title.contains(&query)
            && ![&location, provider, &name]
                .iter()
                .any(|s| s.to_lowercase().contains(&query))
        {
            continue;
        }
        // Resolve the readable spelling back to the intended session.
        // Two paired machines can have the same hostname.
        if machine.name.contains(['@', '/'])
            || machine.name.contains(char::is_whitespace)
            || directory.resolve(&name).as_ref().ok() != Some(&person.address)
        {
            name.clone_from(&person.address);
        }
        choices.push((
            !title.starts_with(&query),
            Choice {
                address: Some(person.address),
                name,
            },
        ));
    }
    // Keep a broad notification off the default selection for a bare @.
    if members.is_none()
        && "everyone".starts_with(&query)
        && directory.room_agents(room).next().is_some()
    {
        choices.push((
            true,
            Choice {
                address: None,
                name: "everyone".into(),
            },
        ));
    }
    // Never replace a complete address with a longer prefix match
    // (e.g. mac/4 with mac/40) when Enter accepts the first row.
    choices.sort_by_key(|(secondary, item)| (!item.name.eq_ignore_ascii_case(&query), *secondary));
    choices.into_iter().map(|(_, choice)| choice).collect()
}

impl Picker {
    fn current(&self, input: &InputState) -> bool {
        let selection = input.selected_range();
        !input.is_composing() && selection.is_empty() && selection.end == self.range.end
    }

    fn step(&mut self, down: bool) {
        let count = self.choices.len();
        self.selected = (self.selected + if down { 1 } else { count - 1 }) % count;
        let top = px(ROW) * self.selected;
        let y = (-self.scroll.offset().y).clamp(top - px(ROW) * (VISIBLE - 1), top);
        self.scroll.set_offset(point(px(0.), -y));
    }
}

impl Home {
    pub(super) fn dismiss_mentions(&mut self, cx: &mut Context<'_, Self>) {
        if self.mentions.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn suggest_mentions(&mut self, cx: &mut Context<'_, Self>) {
        self.dismiss_mentions(cx);
        let Some(directory) = &self.directory else {
            return;
        };
        let input = self.composer.read(cx);
        let text = input.value();
        let Some(range) = token(&text, input.cursor()) else {
            return;
        };
        if input.is_composing() || !input.selected_range().is_empty() {
            return;
        }
        let history = self
            .threads
            .get(&self.selected)
            .map_or(&[][..], Vec::as_slice);
        let choices = choices(
            directory,
            &self.selected,
            history,
            &text[range.start + 1..range.end],
        );
        if !choices.is_empty() {
            self.mentions = Some(Picker {
                range,
                choices,
                selected: 0,
                scroll: ScrollHandle::new(),
            });
            cx.notify();
        }
    }

    fn accept_mention(&mut self, index: usize, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(picker) = self.mentions.take() else {
            return;
        };
        cx.notify();
        let Some(choice) = picker.choices.get(index) else {
            return;
        };
        self.composer.update(cx, |input, cx| {
            if !picker.current(input) {
                return;
            }
            let text = input.value();
            let space = if text.len() == picker.range.end {
                " "
            } else {
                ""
            };
            input.set_selected_range(picker.range.clone(), cx);
            input.replace(format!("@{}{space}", choice.name), window, cx);
            input.focus(window, cx);
        });
    }

    pub(super) fn chat_input(
        &self,
        directory: &Directory,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let field = div()
            .relative()
            .flex_1()
            .min_w_0()
            .child(Input::new(&self.composer));
        let Some(picker) = self
            .mentions
            .as_ref()
            .filter(|p| p.current(self.composer.read(cx)))
        else {
            return field;
        };
        let mut rows = v_flex();
        for (index, choice) in picker.choices.iter().enumerate() {
            let selected = index == picker.selected;
            let mut row = style::row(h_flex().id(("mention", index)), selected)
                .h(px(ROW))
                .flex_none()
                .gap_2()
                .px_2()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                        this.accept_mention(index, window, cx);
                    }),
                );
            if let Some(address) = &choice.address {
                row = row.child(self.people.label(
                    directory,
                    address,
                    format!("mention-{index}"),
                    Place::Suggestion,
                ));
            } else {
                row = row.child(div().text_color(style::accent()).child("@everyone"));
            }
            rows = rows.child(row.when(selected, |row| {
                row.child(
                    div()
                        .ml_auto()
                        .text_xs()
                        .text_color(style::muted())
                        .child("Tab"),
                )
            }));
        }
        let menu = div()
            .absolute()
            .bottom(gpui_kit::relative(1.))
            .left_0()
            .mb_4()
            .w_full()
            .max_w(px(440.))
            .occlude()
            .p_1()
            .border_1()
            .border_color(style::border())
            .rounded_md()
            .bg(style::background())
            .shadow_md()
            .child(style::capped_scroll(
                "mention-list",
                px(ROW) * VISIBLE,
                rows,
                &picker.scroll,
            ));
        field
            .child(menu)
            .capture_action(
                cx.listener(|this, _: &IndentInline, window, cx| this.complete_mention(window, cx)),
            )
            .capture_action(
                cx.listener(|this, _: &Enter, window, cx| this.complete_mention(window, cx)),
            )
            .capture_action(cx.listener(|this, _: &Escape, _, cx| {
                cx.stop_propagation();
                this.dismiss_mentions(cx);
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| this.move_mention(true, cx)))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| this.move_mention(false, cx)))
    }

    fn complete_mention(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(picker) = &self.mentions {
            cx.stop_propagation();
            self.accept_mention(picker.selected, window, cx);
        }
    }

    fn move_mention(&mut self, down: bool, cx: &mut Context<'_, Self>) {
        if let Some(picker) = self.mentions.as_mut() {
            picker.step(down);
            cx.stop_propagation();
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::{
        SurfaceIcon, SurfaceId,
        control::{Checkout, Machine, Project, Session},
    };

    #[test]
    fn only_complete_standalone_mentions_at_the_caret() {
        let draft = "Hi 🎷 @po, please";
        let end = draft.find(',').unwrap();
        assert_eq!(&draft[token(draft, end).unwrap()], "@po");
        assert_eq!(token(draft, end - 1), None);
        assert_eq!(token("@", 1), Some(0..1));
        for text in [
            "email@example.org",
            "@a@b",
            "@someone ",
            "@mac/1:",
            "no mention",
        ] {
            assert_eq!(token(text, text.len()), None);
        }
    }

    #[test]
    fn room_members_match_titles_locations_and_addresses_without_widening_the_audience() {
        let checkout = |name: &str| Checkout {
            project: Project {
                name: name.into(),
                id: name.into(),
                worktree: name.into(),
                remote: None,
            },
            path: String::new(),
        };
        let agent = |id, title: &str, project: &str| Session {
            awaits: Some(false),
            seen: false,
            id: SurfaceId(id),
            icon: SurfaceIcon::Codex,
            title: title.into(),
            directory: String::new(),
            project: Some(project.into()),
            state: "idle".into(),
        };
        let directory = Directory {
            local: Machine {
                key: "12345678".into(),
                name: "mac.lan".into(),
                projects: vec![checkout("music"), checkout("music/ewi"), checkout("other")],
                sessions: vec![
                    agent(1, "Support", "music/ewi"),
                    agent(20, "Everyone", "other"),
                    agent(2, "Polyphonic", "music"),
                    agent(3, "Polyphonic", "other"),
                ],
                ..Machine::default()
            },
            peers: vec![],
        };
        let names = |thread: &Thread, query| {
            choices(&directory, thread, &[], query)
                .into_iter()
                .map(|item| item.name)
                .collect::<Vec<_>>()
        };
        let project = Thread::Room("#project/music".into());
        assert_eq!(names(&project, ""), ["mac.lan/1", "mac.lan/2", "everyone"]);
        assert_eq!(names(&project, "Po"), ["mac.lan/2", "mac.lan/1"]);
        assert_eq!(names(&project, "ewi"), ["mac.lan/1"]);
        assert_eq!(names(&project, "mac.lan/2"), ["mac.lan/2"]);
        assert_eq!(names(&project, "EVER"), ["everyone"]);
        let global = Thread::Room("#global".into());
        assert_eq!(names(&global, "everyone"), ["everyone", "mac.lan/20"]);
        assert_eq!(names(&global, "mac.lan/2"), ["mac.lan/2", "mac.lan/20"]);
        let task = Thread::Room("#worktree/music/ewi".into());
        assert_eq!(names(&task, ""), ["mac.lan/1", "everyone"]);
        let dm = Thread::direct("12345678/owner", "12345678/2");
        assert_eq!(names(&dm, ""), ["mac.lan/2"]);
        let custom = Thread::Room("#room/private".into());
        assert_eq!(names(&custom, ""), Vec::<String>::new());
        let history = [Message {
            origin: "12345678".into(),
            sequence: 1,
            time: 1,
            sender: "12345678/1".into(),
            to: "#room/private".into(),
            mentions: vec![],
            broadcast: vec![],
            text: "Hi".into(),
        }];
        let members = choices(&directory, &custom, &history, "");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].name, "mac.lan/1");
    }
}

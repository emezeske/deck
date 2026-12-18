use super::{Bus, Conversation, Deck, Outcome, Voice};
use deck_protocol::live::{Action, Cursor, Draft, Launch, MAX_DRAFT};
use gpui_kit::{App, Context, Window};
use std::ops::Range;

#[derive(Clone)]
pub(super) struct Target {
    pub invalid: bool,
    key: String,
    cursor: Cursor,
    draft: Draft,
    selection: Range<usize>,
    range: Range<usize>,
    pub token: isize,
    pub(super) quote: Option<String>,
}

impl Target {
    fn confirms(&self, launch: &Launch, saved: &Draft, inserted: &str) -> bool {
        let Some(before) = self.draft.text.get(..self.range.start) else {
            return false;
        };
        let Some(after) = self.draft.text.get(self.range.end..) else {
            return false;
        };
        self.cursor.launch == *launch
            && self.draft.revision.checked_add(1) == Some(saved.revision)
            && self.draft.images == saved.images
            && saved
                .text
                .strip_prefix(before)
                .and_then(|rest| rest.strip_prefix(inserted))
                == Some(after)
    }

    // A receipt for this editor's own autosave can arrive during speech.
    // Never advance the event sequence: a question asked and answered
    // meanwhile must still invalidate the original gesture at the owner.
    fn autosaved(&mut self, launch: &Launch, sent: &Draft, saved: &Draft) {
        if self.cursor.launch == *launch
            && self.draft == *sent
            && sent.revision.checked_add(1) == Some(saved.revision)
            && sent.text == saved.text
            && sent.images == saved.images
        {
            self.cursor.draft_revision = saved.revision;
            self.draft.revision = saved.revision;
        }
    }

    fn insertion(&self, text: &str) -> Option<(Draft, String)> {
        if self.invalid
            || self.range.start > self.range.end
            || text.trim().is_empty()
            || text.chars().any(|c| c.is_control() && c != '\n')
        {
            return None;
        }
        let mut insert = String::new();
        let mut draft = self.draft.clone();
        let before = draft.text.get(..self.range.start)?;
        let after = draft.text.get(self.range.end..)?;
        if let Some(quote) = &self.quote {
            if !before.trim_end().is_empty() {
                insert.push_str("\n\n");
            }
            for line in quote.trim().lines() {
                insert.push_str("> ");
                insert.push_str(line);
                insert.push('\n');
            }
            insert.push('\n');
        } else if !before.is_empty()
            && !before.ends_with(char::is_whitespace)
            && !text.starts_with(['.', ',', '?', ':', '!'])
        {
            insert.push(' ');
        }
        insert.push_str(text.trim());
        if !after.starts_with(char::is_whitespace) && !after.starts_with(['.', ',', '?', ':', '!'])
        {
            insert.push(' ');
        }
        if before.len() + insert.len() + after.len() > MAX_DRAFT {
            return None;
        }
        draft.text.replace_range(self.range.clone(), &insert);
        Some((draft, insert))
    }
}

impl Voice {
    pub(in crate::surface_panel::conversation) fn autosaved(
        &mut self,
        launch: &Launch,
        sent: &Draft,
        saved: &Draft,
    ) {
        if let Some((_, _, target)) = &mut self.requesting {
            target.autosaved(launch, sent, saved);
        }
        if let Some(recording) = &mut self.recording {
            recording.target.autosaved(launch, sent, saved);
        }
    }
}

pub(super) fn dictionary(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter(|line| {
            let valid = line.len() <= 192 && !line.chars().any(char::is_control);
            if !valid {
                tracing::warn!("ignoring invalid project dictionary entry");
            }
            valid
        })
        .take(64)
        .map(str::to_owned)
        .collect()
}

fn identifiers(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|term| {
            (3..=32).contains(&term.len())
                && !term.contains(|c: char| c.is_ascii_digit())
                && !term.contains("__")
                && (term.contains('_') || term.chars().skip(1).any(char::is_uppercase))
        })
}

impl Conversation {
    pub(super) fn capture(&self, reply: bool, window: &Window, cx: &App) -> Option<Target> {
        let mut cursor = self.viewer.cursor()?.clone();
        let state = self.viewer.state()?;
        let agent = state.agent.as_ref()?;
        let field = self.input.read(cx);
        let draft = &self.sync.buffer.local;
        if !self.connection_error.is_empty()
            || self.sync.launch.as_ref() != Some(&cursor.launch)
            || self.sending
            || self.sync.problem.is_some()
            || self.sync.buffer.conflict.is_some()
            || self.sync.decoding
            || self.voice.writing
            || field.is_composing()
            || agent.failure.is_some()
            || agent.submitting
            || !state.pending.is_empty()
            || field.value().as_ref() != draft.text
        {
            return None;
        }
        // The editor can already have a successful write receipt when the
        // next poll has yet to advance the viewer's independent cursor.
        cursor.draft_revision = draft.revision;
        let selection = field.selected_range();
        let reader = self.reader.read(cx);
        let reading = reader.focus.contains_focused(window, cx);
        // A selection left in the draft belongs to an earlier edit.
        // Dictating from a message must not replace that text.
        let range = if reading && !selection.is_empty() {
            draft.text.len()..draft.text.len()
        } else {
            selection.clone()
        };
        let quote = if reply {
            let quote = if range.is_empty() {
                reader.quote(window, cx)?
            } else {
                draft.text.get(range.clone())?.to_owned()
            };
            if quote.len() > 32768 || quote.trim().is_empty() {
                return None;
            }
            Some(quote)
        } else {
            None
        };
        Some(Target {
            invalid: false,
            key: self.peer.key.clone(),
            cursor,
            draft: draft.clone(),
            selection,
            range,
            token: self.voice.token,
            quote,
        })
    }

    pub(super) fn terms(&self, target: &Target, cx: &App) -> Vec<String> {
        let mut terms = Vec::<String>::new();
        let quote = target.quote.as_deref().unwrap_or_default();
        let draft = &target.draft.text;
        let selected = draft.get(target.range.clone()).unwrap_or_default();
        let recent = self.reader.read(cx);
        let recent = recent
            .page
            .messages
            .iter()
            .rev()
            .filter(|m| m.role == "You")
            .take(4)
            .flat_map(|m| identifiers(&m.text).take(8));
        for term in self
            .voice
            .terms
            .iter()
            .map(String::as_str)
            .chain(identifiers(selected))
            .chain(identifiers(quote))
            .chain(identifiers(&self.voice.label))
            .chain(identifiers(draft))
            .chain(recent)
        {
            if !terms.iter().any(|t| t.eq_ignore_ascii_case(term)) {
                terms.push(term.to_owned());
                if terms.len() == 64 {
                    break;
                }
            }
        }
        terms
    }

    fn unchanged(&self, target: &Target, cx: &App) -> bool {
        let field = self.input.read(cx);
        !target.invalid
            && self.voice.token == target.token
            && self.peer.key == target.key
            && self
                .viewer
                .cursor()
                .is_some_and(|c| c.launch == target.cursor.launch)
            && self.sync.buffer.local == target.draft
            && field.value().as_ref() == target.draft.text
            && field.selected_range() == target.selection
            && !field.is_composing()
            && self.connection_error.is_empty()
    }

    pub(super) fn dictate(
        &mut self,
        target: Target,
        id: u64,
        text: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some((draft, insert)) = target.insertion(text) else {
            return false;
        };
        if self.sync.saving
            || self.sync.buffer.dirty()
            || self.sync.decoding
            || self.sending
            || self.sync.problem.is_some()
            || !self.unchanged(&target, cx)
        {
            return false;
        }
        let Some(sender) = cx.global::<Bus>().sender.clone() else {
            return false;
        };
        self.sync.saving = true;
        self.voice.writing = true;
        let surface = self.surface;
        let peer = self.peer.clone();
        let cursor = target.cursor.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let receipt = peer
                        .connect()?
                        .live(surface, Action::Dictate { cursor, draft })?;
                    Ok::<_, anyhow::Error>((
                        receipt.launch,
                        receipt
                            .state
                            .ok_or_else(|| anyhow::anyhow!("Missing insertion receipt"))?
                            .draft,
                    ))
                })
                .await;
            let result = result.and_then(|(launch, saved)| {
                anyhow::ensure!(
                    target.confirms(&launch, &saved, &insert),
                    "Unexpected insertion receipt"
                );
                Ok((launch, saved))
            });
            let outcome = if result.is_ok() {
                Outcome::Inserted
            } else {
                Outcome::Unknown
            };
            let _closed = this.update_in(cx, |chat, window, cx| {
                chat.sync.saving = false;
                chat.voice.writing = false;
                match result {
                    Ok((launch, saved))
                        if chat.peer.key == target.key
                            && chat.viewer.cursor().is_some_and(|c| c.launch == launch) =>
                    {
                        if chat.unchanged(&target, cx) {
                            chat.sync.buffer.take_shared(saved);
                            chat.input.update(cx, |field, cx| {
                                if target.range != target.selection {
                                    field.set_selected_range(target.range.clone(), cx);
                                }
                                field.replace(insert, window, cx);
                            });
                        } else {
                            chat.sync.buffer.observe(&saved);
                            chat.render_draft(window, cx);
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        chat.error = format!("Check the original draft before pasting. {error:#}");
                    }
                }
                chat.refresh(cx);
                chat.schedule_save(window, cx);
            });
            if sender.try_send(Deck::Result { id, outcome }).is_err() {
                tracing::warn!("Sotto receipt undelivered");
            }
        })
        .detach();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::live::{Launch, Provider};
    fn example() -> Target {
        Target {
            invalid: false,
            key: "paired".into(),
            draft: Draft {
                text: "λ test.".into(),
                ..Default::default()
            },
            cursor: Cursor {
                launch: Launch {
                    provider: Provider::Claude,
                    conversation: "a".into(),
                    generation: "b".into(),
                },
                sequence: 0,
                draft_revision: 0,
            },
            selection: 3..7,
            range: 3..7,
            token: 1,
            quote: None,
        }
    }
    #[test]
    fn a_background_edit_cannot_reclaim_the_window_after_focus_moves() -> anyhow::Result<()> {
        use windows::{
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
            },
            core::w,
        };
        // SAFETY: This thread owns the hidden window for the entire test.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("test"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                None,
                None,
            )?
        };
        let pane = |token| Voice {
            hwnd: window.0 as isize,
            hotkey: token,
            token,
            range: 0..0,
            recording: None,
            requesting: None,
            project: None,
            label: "test".into(),
            terms: vec![],
            loaded: None,
            preview: None,
            writing: false,
        };
        let mut first = pane(1);
        let mut second = pane(2);
        first.register();
        second.register();
        first.disconnected();
        assert_ne!(first.token, 1);
        drop(first);
        assert!(second.advertised());
        second.new_gesture();
        assert_ne!(second.hotkey, 2);
        assert_eq!(second.token, 2);
        assert!(second.advertised());
        second.invalidate();
        assert_ne!(second.token, 2);
        assert!(second.advertised());
        drop(second);
        // SAFETY: No remaining pane can reference this window.
        unsafe {
            DestroyWindow(window)?;
        }
        Ok(())
    }

    #[test]
    fn receipts_confirm_the_exact_launch_revision_and_edit() {
        let target = example();
        let (mut saved, insert) = target.insertion("works").unwrap();
        let mut launch = target.cursor.launch.clone();
        assert!(!target.confirms(&launch, &saved, &insert));
        saved.revision += 1;
        assert!(target.confirms(&launch, &saved, &insert));
        assert!(!target.confirms(&launch, &saved, "different"));
        launch.generation = "restarted".into();
        assert!(!target.confirms(&launch, &saved, &insert));
    }

    #[test]
    fn only_an_exact_autosave_can_advance_the_frozen_draft() {
        let mut target = example();
        target.cursor.sequence = 7;
        let launch = target.cursor.launch.clone();
        let sent = target.draft.clone();
        let saved = Draft {
            revision: 1,
            ..sent.clone()
        };
        let mut other = launch.clone();
        other.generation = "restarted".into();
        target.autosaved(&other, &sent, &saved);
        target.autosaved(
            &launch,
            &sent,
            &Draft {
                text: "different".into(),
                ..saved.clone()
            },
        );
        target.autosaved(&launch, &Draft::default(), &saved);
        assert_eq!(target.draft, sent);
        assert_eq!(target.cursor.draft_revision, 0);
        target.autosaved(&launch, &sent, &saved);
        assert_eq!(target.cursor.draft_revision, 1);
        assert_eq!(target.cursor.sequence, 7);
        assert_eq!(target.insertion("final").unwrap().0.revision, 1);
    }
    #[test]
    fn insertion_preserves_unicode_and_never_becomes_a_submission() {
        let mut target = example();
        assert_eq!(target.insertion("works").unwrap().0.text, "λ works.");
        assert!(target.insertion("\u{1b}[201~").is_none());
        target.range = 1..1;
        assert!(target.insertion("wrong").is_none());
        target.range = Range { start: 7, end: 3 };
        assert!(target.insertion("reversed").is_none());
        target.range = 0..8;
        target.quote = Some("first\nsecond".into());
        assert_eq!(
            target.insertion("reply").unwrap().0.text,
            "> first\n> second\n\nreply "
        );
        target.invalid = true;
        assert!(target.insertion("stale").is_none());
    }
    #[test]
    fn bounded_terms_ignore_normal_prose() {
        assert_eq!(
            identifiers("User typed CamelCase input_data a32_B abc").collect::<Vec<_>>(),
            ["CamelCase", "input_data"]
        );
        assert_eq!(
            dictionary("# title\n\n Deck <- decked\n"),
            ["Deck <- decked"]
        );
        assert_eq!(dictionary(&"term\n".repeat(1000)).len(), 64);
    }
}

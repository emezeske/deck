//! A viewer opening mid-turn can get 512 events without a single prompt.
//! Read recent dialogue once on attachment, independently of live polling.
use super::Conversation;
use anyhow::ensure;
use deck_protocol::{
    archive::{Message, Request},
    control::{Command, Link, Reply},
    live::Transcript,
};
use gpui_kit::{Context, Task};

#[derive(Default)]
pub(super) struct Scrollback {
    live: Transcript,
    earlier: Vec<Message>,
    limited: bool,
    loading: Option<Task<()>>,
}

fn dialogue(message: &Message) -> bool {
    matches!(message.role.as_str(), "You" | "Agent")
}

// A replay window can start with the tail of a streamed message. Long
// archive records instead start with an 8 KiB fragment of the live text.
fn same(saved: &Message, live: &Message) -> bool {
    let text = live.text.trim();
    saved.role == live.role
        && (saved.text == text
            || (saved.text.len() >= 8189 && text.starts_with(&saved.text))
            || (live.role == "Agent" && text.len() >= 4 && saved.text.ends_with(text)))
}

fn recent(link: &mut Link, key: &str) -> anyhow::Result<Vec<Message>> {
    let mut from = i64::MAX;
    let mut rows = Vec::new();
    // Each index page contains at most 24 records. Never chase an
    // unbounded transcript or request the intervening command logs.
    for _ in 0..3 {
        let Reply::Conversation(page) = link.call(Command::Archive(Request::Read {
            key: key.to_owned(),
            from,
            backwards: true,
            tools: false,
        }))?
        else {
            anyhow::bail!("Expected a conversation page")
        };
        ensure!(
            page.summary.key == key && page.messages.len() <= 24,
            "Unexpected history page"
        );
        for message in page.messages.into_iter().rev() {
            ensure!(message.id > 0 && message.id < from, "Invalid history order");
            from = message.id;
            rows.push(message);
        }
        if !page.earlier || rows.len() >= Transcript::OLDER_ROWS {
            break;
        }
    }
    rows.reverse();
    Ok(rows)
}

// Provider event IDs and archive row IDs are unrelated. Align on dialogue,
// skipping tool traffic on both sides. A repeated prompt such as "Go" must
// not displace a longer match with the following replies.
fn prefix(mut history: Vec<Message>, live: &[Message]) -> Vec<Message> {
    let saved: Vec<_> = history
        .iter()
        .enumerate()
        .filter(|(_, m)| dialogue(m))
        .collect();
    let current: Vec<_> = live
        .iter()
        .filter(|m| dialogue(m))
        .take(Transcript::OLDER_ROWS)
        .collect();
    let mut cut = history.len();
    let mut best = 0;
    for (i, (position, _)) in saved.iter().enumerate() {
        let matched = saved[i..]
            .iter()
            .zip(&current)
            .take_while(|((_, a), b)| same(a, b))
            .count();
        if matched > 0 && matched >= best {
            best = matched;
            cut = *position;
        }
    }
    // The first item can be a partial delta or include extra provider
    // context. Use the next matching reply to avoid repeating the entire
    // live window. Only step back over rows from the expected speakers.
    if best == 0 {
        for (skip, message) in current.iter().enumerate().skip(1) {
            if let Some(index) = saved.iter().rposition(|(_, row)| same(row, message)) {
                let before = saved[..index]
                    .iter()
                    .rev()
                    .zip(current[..skip].iter().rev())
                    .take_while(|((_, row), expected)| row.role == expected.role)
                    .count();
                cut = saved[index - before].0;
                break;
            }
        }
    }
    history.truncate(cut);
    // When provider replay starts at a prompt, its images can be on
    // either side of the text in the archive.
    if current.first().is_some_and(|row| row.role == "You") {
        while history.last().is_some_and(|row| {
            row.role == "Image"
                && live
                    .iter()
                    .take_while(|m| !dialogue(m))
                    .any(|m| m.role == "Image" && m.text == row.text)
        }) {
            history.pop();
        }
    }
    // Archive IDs occupy the negative half of the reader's sort order.
    // Live IDs stay stable when the asynchronous read completes.
    for row in &mut history {
        row.id += i64::MIN;
    }
    history
}

fn notice(row: &Message) -> bool {
    row.role == "Deck"
        && matches!(
            row.text.as_str(),
            "Earlier messages are in History"
                | "Recent messages only. See History for the full conversation."
        )
}

impl Conversation {
    pub(super) fn update_scrollback(&mut self, cx: &mut Context<'_, Self>) {
        let Some(cursor) = self.viewer.cursor() else {
            return;
        };
        let reset = self.scrollback.live.update(&self.viewer);
        let truncated = self
            .viewer
            .entries()
            .first()
            .is_some_and(|entry| entry.sequence > 1);
        if !reset && !self.scrollback.live.changed() && (!truncated || self.scrollback.limited) {
            return;
        }
        let mut live = self.scrollback.live.messages();
        let provider_limit = live.iter().any(notice);
        let truncated = truncated || provider_limit;
        live.retain(|row| !notice(row));
        if reset || (!self.scrollback.limited && provider_limit) {
            self.scrollback.loading = None;
            self.scrollback.earlier.clear();
            self.scrollback.limited = false;
            if truncated && live.iter().filter(|m| dialogue(m)).count() < Transcript::OLDER_ROWS {
                let launch = cursor.launch.clone();
                let key = launch.archive_key();
                let peer = self.peer.clone();
                self.scrollback.loading = Some(cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move { recent(&mut peer.connect()?, &key) })
                        .await;
                    let _closed = this.update(cx, |chat, cx| {
                        if chat.viewer.cursor().is_none_or(|c| c.launch != launch) {
                            return;
                        }
                        chat.scrollback.loading = None;
                        match result {
                            Ok(history) => {
                                let mut live = chat.scrollback.live.messages();
                                live.retain(|row| !notice(row));
                                chat.scrollback.earlier = prefix(history, &live);
                                chat.show_scrollback(live, cx);
                            }
                            Err(error) => tracing::warn!(%error, "reading earlier conversation"),
                        }
                    });
                }));
            }
        }
        self.scrollback.limited |= truncated;
        self.show_scrollback(live, cx);
    }

    fn show_scrollback(&mut self, mut live: Vec<Message>, cx: &mut Context<'_, Self>) {
        let Some(cursor) = self.viewer.cursor() else {
            return;
        };
        let earlier = &mut self.scrollback.earlier;
        if !earlier.is_empty() {
            let mut budget = Transcript::OLDER_BYTES;
            let mut left = Transcript::OLDER_ROWS;
            for row in live.iter().rev().filter(|m| dialogue(m)) {
                left = left.saturating_sub(1);
                budget = budget.saturating_sub(row.text.len());
            }
            let keep = earlier
                .iter()
                .rev()
                .take(left)
                .take_while(|m| {
                    let Some(rest) = budget.checked_sub(m.text.len()) else {
                        return false;
                    };
                    budget = rest;
                    true
                })
                .count();
            earlier.drain(..earlier.len() - keep);
            live.splice(..0, earlier.iter().cloned());
        }
        self.reader.update(cx, |reader, cx| {
            reader.page.summary.key = cursor.launch.archive_key();
            if reader.limited_history != self.scrollback.limited {
                reader.limited_history = self.scrollback.limited;
                cx.notify();
            }
            reader.stream(live, cx);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, role: &str, text: &str) -> Message {
        Message {
            id,
            role: role.into(),
            text: text.into(),
        }
    }

    #[test]
    fn three_live_replies_after_a_command_burst_recover_the_prior_dialogue_once() {
        let history: Vec<_> = (1..=72)
            .map(|i| row(i, "Agent", &format!("reply {i}")))
            .collect();
        let live = [
            row(500, "Command", "test"),
            row(502, "Agent", "reply 70"),
            row(530, "File changes", "lib.rs"),
            row(600, "Agent", "reply 71"),
            row(640, "Agent", "reply 72"),
        ];
        let earlier = prefix(history.clone(), &live);
        assert_eq!(earlier.len(), 69);
        assert_eq!(earlier.last().unwrap().text, "reply 69");
        assert!(
            earlier
                .windows(2)
                .all(|rows| rows[0].id < rows[1].id && rows[1].id < 0)
        );
        assert_eq!(prefix(history, &live[..1]).len(), 72);
    }

    #[test]
    fn overlap_uses_replies_to_disambiguate_repeated_prompts_and_partial_text() {
        let history = vec![
            row(1, "Agent", "earlier"),
            row(2, "You", "Go"),
            row(3, "Agent", "first"),
            row(4, "You", "Go"),
            row(5, "Agent", "second"),
        ];
        assert_eq!(prefix(history.clone(), &history[1..]).len(), 1);
        assert_eq!(prefix(history.clone(), &history[3..]).len(), 3);
        let replay = [
            row(99, "You", "Go [Attachment]"),
            row(100, "Agent", "second"),
        ];
        assert_eq!(prefix(history.clone(), &replay).len(), 3);
        assert_eq!(prefix(history, &[row(12, "Agent", "cond")]).len(), 4);
    }
}

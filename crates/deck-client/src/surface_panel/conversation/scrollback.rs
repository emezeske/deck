//! A viewer opening mid-turn can get 512 events without a single prompt.
//! Read recent dialogue once on attachment, independently of live polling.
use super::{Conversation, Reader};
use deck_protocol::{
    archive::{ACTIVITY, Message, Request, Startup},
    control::{Command, Reply},
    live::Transcript,
};
use gpui_kit::{Context, Task};

#[derive(Default)]
pub(super) struct Scrollback {
    live: Transcript,
    earlier: Vec<Message>,
    limited: bool,
    loading: Option<Task<()>>,
    startup: Option<Loading>,
    awaiting_replay: bool,
}

struct Loading {
    since: std::time::Instant,
    source: Option<Startup>,
    _read: Task<()>,
}

pub(super) fn loading_label(source: Option<&Startup>, claude: bool, seconds: u64) -> String {
    let agent = if claude { "Claude" } else { "Codex" };
    let verb = match source {
        Some(s) if s.fork => "Forking",
        Some(_) => "Resuming",
        None => "Starting",
    };
    let size = source
        .and_then(|s| s.bytes)
        .map_or_else(String::new, |bytes| {
            format!(" · {}", crate::file_ops::size(bytes))
        });
    let time = crate::home::search::reader::elapsed(seconds);
    format!("{verb} {agent}{size} · {time}")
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

// Provider event IDs and archive row IDs are unrelated. Align on dialogue,
// skipping tool traffic on both sides. A repeated prompt such as "Go" must
// not displace a longer match with the following replies.
fn trim_overlap(history: &mut Vec<Message>, live: &[Message]) {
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
    // A receipt uniquely identifies a complete wake. Matching a later,
    // repeated reply instead could drop the tail of a lagging index.
    if best == 0
        && !current.first().is_some_and(|row| {
            row.role == "You" && deck_protocol::control::inbox_label(&row.text).is_some()
        })
    {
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
}

fn prefix(mut history: Vec<Message>, live: &[Message]) -> Vec<Message> {
    trim_overlap(&mut history, live);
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

impl Scrollback {
    // A ready provider may first send an empty page or just status
    // events. Keep the cached rows until dialogue gives us an anchor.
    fn reconcile_startup(&mut self, live: &[Message], same_session: bool) {
        if !self.awaiting_replay {
            return;
        }
        if !same_session {
            // A fork cannot resolve activity IDs against its parent's index.
            self.earlier.retain(dialogue);
        }
        if live.iter().any(dialogue) {
            trim_overlap(&mut self.earlier, live);
            self.awaiting_replay = false;
        }
    }
}

impl Conversation {
    // Keep the archive read off the live poll connection. Startup can
    // finish before the index replies, especially on a remote host.
    pub(super) fn starting(&mut self, cx: &mut Context<'_, Self>) {
        if self.scrollback.startup.is_none() {
            let peer = self.peer.clone();
            let surface = self.surface;
            let read = cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let mut link = peer.connect()?;
                        let Reply::ArchiveStartup(source) =
                            link.call(Command::Archive(Request::Startup(surface)))?
                        else {
                            anyhow::bail!("expected launch details")
                        };
                        Ok::<_, anyhow::Error>((link, source))
                    })
                    .await;
                let (mut link, source) = match result {
                    Ok((link, Some(source))) => (link, source),
                    Ok((_, None)) => return,
                    Err(error) => {
                        tracing::warn!(%error, "reading agent launch details");
                        return;
                    }
                };
                let key = source.key.clone();
                let read = this.update(cx, |chat, cx| {
                    let Some(startup) = chat.scrollback.startup.as_mut() else {
                        return false;
                    };
                    startup.source = Some(source);
                    chat.show_startup(cx);
                    // Prefer live messages already on screen during a restart.
                    chat.viewer.cursor().is_none()
                });
                if !matches!(read, Ok(true)) {
                    return;
                }
                let result = cx
                    .background_executor()
                    .spawn(async move { Reader::recent(&mut link, &key) })
                    .await;
                let rows = match result {
                    Ok(rows) if rows.is_empty() => return,
                    Ok(rows) => rows,
                    Err(error) => {
                        tracing::warn!(%error, "reading cached conversation at startup");
                        return;
                    }
                };
                let _closed = this.update(cx, |chat, cx| {
                    let Some(source) = chat
                        .scrollback
                        .startup
                        .as_ref()
                        .and_then(|s| s.source.as_ref())
                    else {
                        return;
                    };
                    if chat.viewer.cursor().is_some() {
                        return;
                    }
                    chat.scrollback.earlier = prefix(rows, &[]);
                    chat.scrollback.awaiting_replay = true;
                    chat.reader.update(cx, |reader, cx| {
                        reader.page.summary.key.clone_from(&source.key);
                        reader.stream(chat.scrollback.earlier.clone(), cx);
                    });
                });
            });
            self.scrollback.startup = Some(Loading {
                since: std::time::Instant::now(),
                source: None,
                _read: read,
            });
        }
        self.show_startup(cx);
    }

    fn show_startup(&self, cx: &mut Context<'_, Self>) {
        if let Some(startup) = &self.scrollback.startup {
            let label = loading_label(
                startup.source.as_ref(),
                self.claude,
                startup.since.elapsed().as_secs(),
            );
            self.reader
                .update(cx, |reader, cx| reader.loading(Some(label), cx));
        }
    }

    pub(super) fn finish_startup(&mut self, cx: &mut Context<'_, Self>) {
        if self.scrollback.startup.take().is_some()
            || self.connection_error.ends_with("Starting agent…")
        {
            self.reader
                .update(cx, |reader, cx| reader.loading(None, cx));
        }
    }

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
        if self.scrollback.awaiting_replay {
            self.scrollback.reconcile_startup(
                &live,
                self.reader.read(cx).page.summary.key == cursor.launch.archive_key(),
            );
        } else if reset || (!self.scrollback.limited && provider_limit) {
            // A relaunch of the same conversation can reuse event IDs.
            self.reader
                .update(cx, |reader, cx| reader.stream(Vec::new(), cx));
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
                        .spawn(async move { super::Reader::recent(&mut peer.connect()?, &key) })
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
                .take_while(|m| {
                    // A summary must never displace a prompt or a reply.
                    if is_work(m) {
                        return true;
                    }
                    let Some(rows) = left.checked_sub(1) else {
                        return false;
                    };
                    left = rows;
                    let Some(rest) = budget.checked_sub(m.text.len()) else {
                        return false;
                    };
                    budget = rest;
                    true
                })
                .count();
            earlier.drain(..earlier.len() - keep);
            // The first live events can still be the tail of the last
            // archived run. Display its full summary once that tail expires.
            let overlap = if live.iter().take_while(|m| !dialogue(m)).any(is_work) {
                earlier.iter().rev().take_while(|m| is_work(m)).count()
            } else {
                0
            };
            let end = earlier.len() - overlap;
            live.splice(..0, earlier[..end].iter().cloned());
        }
        self.reader.update(cx, |reader, cx| {
            let key = cursor.launch.archive_key();
            if reader.page.summary.key == key {
                keep_expired_work(&reader.page.messages, &mut live);
            } else {
                reader.page.summary.key = key;
            }
            if reader.limited_history != self.scrollback.limited {
                reader.limited_history = self.scrollback.limited;
                cx.notify();
            }
            reader.stream(live, cx);
        });
    }
}

fn is_work(row: &Message) -> bool {
    matches!(
        row.role.as_str(),
        "Command" | "File changes" | "Tool" | "Tool output" | ACTIVITY
    )
}

// The live journal evicts individual tool items long before their adjacent
// dialogue. Keep a marker while the same replies remain on screen. Positive
// IDs are live: resolve them against the index only on an explicit click.
fn keep_expired_work(previous: &[Message], current: &mut Vec<Message>) {
    let mut inserts = Vec::new();
    for (index, row) in current.iter().enumerate() {
        if row.id <= 0 || !dialogue(row) {
            continue;
        }
        if current[index + 1..]
            .iter()
            .take_while(|m| !dialogue(m))
            .any(is_work)
        {
            continue;
        }
        let Ok(old) = previous.binary_search_by_key(&row.id, |m| m.id) else {
            continue;
        };
        let Some(work) = previous[old + 1..]
            .iter()
            .take_while(|m| !dialogue(m))
            .find(|m| is_work(m))
        else {
            continue;
        };
        let position = current.partition_point(|m| m.id < work.id);
        if current.get(position).is_some_and(|next| next.id == work.id) {
            continue;
        }
        let text = match work.role.as_str() {
            ACTIVITY => work.text.clone(),
            "Command" => "Ran commands".into(),
            "File changes" => "File changes".into(),
            _ => "Tool activity".into(),
        };
        inserts.push((
            position,
            Message {
                id: work.id,
                role: ACTIVITY.into(),
                text,
            },
        ));
    }
    for (index, row) in inserts.into_iter().rev() {
        current.insert(index, row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_indicates_source_size_and_time_waiting() {
        let mut source = Startup {
            key: "codex:test".into(),
            fork: true,
            bytes: Some(12 << 30),
        };
        assert_eq!(
            loading_label(Some(&source), false, 94),
            "Forking Codex · 12.0 GB · 1m 34s"
        );
        source.fork = false;
        source.bytes = None;
        assert_eq!(
            loading_label(Some(&source), true, 8),
            "Resuming Claude · 8s"
        );
        assert_eq!(loading_label(None, false, 0), "Starting Codex · 0s");
    }

    fn row(id: i64, role: &str, text: &str) -> Message {
        Message {
            id,
            role: role.into(),
            text: text.into(),
        }
    }

    #[test]
    fn startup_keeps_cached_dialogue_until_replay_and_trims_overlap_once() {
        for same_session in [true, false] {
            let mut cache = Scrollback {
                earlier: prefix(
                    vec![
                        row(1, "You", "hello"),
                        row(2, ACTIVITY, "Ran commands"),
                        row(3, "Agent", "reply"),
                    ],
                    &[],
                ),
                awaiting_replay: true,
                ..Scrollback::default()
            };
            cache.reconcile_startup(&[], same_session);
            assert_eq!(cache.earlier.last().unwrap().text, "reply");
            assert!(cache.awaiting_replay);
            cache.reconcile_startup(&[row(1, "Agent", "reply")], true);
            assert_eq!(cache.earlier.len(), 1 + usize::from(same_session));
            assert_eq!(cache.earlier[0].id, i64::MIN + 1);
            assert!(!cache.awaiting_replay);
        }
    }

    #[test]
    fn summaries_survive_reconnect_and_rolling_eviction_without_repeating_commands() {
        let history = vec![
            row(10, "Agent", "before"),
            row(11, ACTIVITY, "Ran commands"),
            row(12, "Agent", "after"),
        ];
        let prefix = prefix(history, &[row(100, "Agent", "after")]);
        assert_eq!(prefix.len(), 2);
        assert_eq!(prefix[1].id, i64::MIN + 11);
        let old = vec![
            row(100, "Agent", "after"),
            row(101, "Command", "cargo test"),
            row(102, "Tool output", "passed"),
            row(103, "Agent", "done"),
        ];
        let mut live = vec![old[0].clone(), old[2].clone(), old[3].clone()];
        keep_expired_work(&old, &mut live);
        assert_eq!(live.len(), 3);
        let mut expired = vec![old[0].clone(), old[3].clone()];
        keep_expired_work(&live, &mut expired);
        assert_eq!(expired[1].role, ACTIVITY);
        assert_eq!(expired[1].id, 102);
        live.remove(1);
        keep_expired_work(&expired, &mut live);
        assert_eq!(live, expired);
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
    fn an_unindexed_wake_does_not_displace_an_earlier_reply_from_the_same_agent() {
        let wake = |id, digest| {
            row(
                id,
                "You",
                &format!(
                    "{}\nReceived chat from Build/deck/mac",
                    deck_protocol::control::inbox_prompt(&[digest; 32])
                ),
            )
        };
        let saved = vec![wake(1, 1), row(2, "Agent", "Done")];
        let live = [wake(3, 2), row(4, "Agent", "Done")];
        assert_eq!(prefix(saved.clone(), &live).len(), 2);
        let mut indexed = saved;
        indexed.extend_from_slice(&live);
        assert_eq!(prefix(indexed, &live).len(), 2);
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

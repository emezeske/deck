//! Each expanded archive row owns one bounded page. Dropping the block
//! cancels delivery, even if the live reader has already reused its index.
use super::{Reader, details};
use crate::style;
use anyhow::{Context as _, ensure};
use deck_protocol::{
    archive::{ACTIVITY, ACTIVITY_PAGE, Message, Request},
    control::{Command, Link, Reply},
    live::Transcript,
};
use gpui_kit::{
    AppContext as _, Context, Div, ParentElement as _, Styled as _, Task,
    assets::IconName,
    component::{Disableable as _, h_flex, text::TextViewState},
    div,
};

#[derive(Clone, Copy)]
pub(super) struct Position {
    from: i64,
    backwards: bool,
}

pub(super) enum State {
    Loading {
        _task: Task<()>,
    },
    Failed {
        error: String,
        retry: Option<Position>,
    },
    Ready {
        previous: Option<Position>,
        next: Option<Position>,
    },
}

impl State {
    pub(super) fn controls(&self, index: usize, cx: &Context<'_, Reader>) -> Option<Div> {
        let mut controls = h_flex().pl_5().gap_1().text_color(style::muted());
        Some(match self {
            Self::Loading { .. } => controls.child("Loading activity…"),
            Self::Failed { error, retry } => {
                let retry = *retry;
                controls
                    .child(
                        style::icon_button(cx, ("retry-work", index), IconName::RotateCw, "Retry")
                            .on_click(cx.listener(move |reader, _, _, cx| {
                                reader.load_activity(index, retry, cx);
                            })),
                    )
                    .child(div().min_w_0().child(error.clone()))
            }
            Self::Ready { previous, next } => {
                if previous.is_none() && next.is_none() {
                    return None;
                }
                for (at, label) in [(*previous, "Previous"), (*next, "Next")] {
                    controls = controls.child(
                        style::outlined(cx, (label, index))
                            .label(label)
                            .disabled(at.is_none())
                            .on_click(cx.listener(move |reader, _, _, cx| {
                                if let Some(at) = at {
                                    reader.load_activity(index, Some(at), cx);
                                }
                            })),
                    );
                }
                controls
            }
        })
    }
}

pub(super) fn read(
    link: &mut Link,
    request: Request,
    limit: usize,
) -> anyhow::Result<Vec<Message>> {
    let Reply::ArchiveRows(rows) = link.call(Command::Archive(request))? else {
        anyhow::bail!("Expected indexed activity")
    };
    ensure!(
        rows.len() <= limit
            && rows.iter().all(|m| m.id > 0 && m.text.len() <= 8192)
            && rows.windows(2).all(|pair| pair[0].id < pair[1].id),
        "Invalid archive rows"
    );
    Ok(rows)
}

// Only rows restored from History carry an archive ID. When a live run
// expires, match the neighboring replies on demand. Refuse an ambiguous
// match rather than showing the results of a different command.
enum Location {
    Known(Position),
    Between(Message, Option<Message>),
}

fn speech(m: &Message) -> bool {
    matches!(m.role.as_str(), "You" | "Agent")
}

// Match every fragment: the live reader joins deltas, but the index splits
// a long message at the last UTF-8 boundary within each 8 KiB record.
fn fragments(message: &Message) -> Vec<&str> {
    let mut text = message.text.trim();
    let mut parts = Vec::new();
    while !text.is_empty() {
        let (part, rest) = text.split_at(text.floor_char_boundary(8192));
        parts.push(part);
        text = rest;
    }
    parts
}

fn adjacent<'a, 'b>(
    rows: impl Iterator<Item = &'a Message>,
    role: &str,
    parts: impl Iterator<Item = &'b str>,
) -> bool {
    let mut rows = rows.skip_while(|row| row.role == "Image");
    let mut matched = false;
    for part in parts {
        if !rows
            .next()
            .is_some_and(|row| row.role == role && row.text == part)
        {
            return false;
        }
        matched = true;
    }
    matched
}

impl Location {
    fn new(rows: &[Message], index: usize) -> anyhow::Result<Self> {
        let marker = &rows[index];
        if marker.id < 0 {
            return Ok(Self::Known(Position {
                from: marker.id - i64::MIN,
                backwards: false,
            }));
        }
        let before = rows[..index]
            .iter()
            .rev()
            .find(|m| speech(m))
            .context("Earlier message unavailable")?;
        let after = rows[index + 1..].iter().find(|m| speech(m));
        // The index can lag behind the live session by one or more turns.
        // A single archived match is not sufficient if the live pair repeats.
        if let Some(after) = after {
            let dialogue: Vec<_> = rows.iter().filter(|m| speech(m)).collect();
            ensure!(
                !dialogue.windows(2).any(|pair| pair[0].id != before.id
                    && pair[0].role == before.role
                    && pair[0].text.trim() == before.text.trim()
                    && pair[1].role == after.role
                    && pair[1].text.trim() == after.text.trim()),
                "Multiple matching replies. Open History to inspect the original records."
            );
        }
        Ok(Self::Between(before.clone(), after.cloned()))
    }

    fn resolve(&self, history: &[Message]) -> anyhow::Result<Position> {
        let (before, after) = match self {
            Self::Known(position) => return Ok(*position),
            Self::Between(before, after) => (before, after),
        };
        let left = fragments(before);
        let right = after.as_ref().map(|row| (&row.role, fragments(row)));
        let mut candidates = history
            .iter()
            .enumerate()
            .filter(|(index, m)| {
                m.role == ACTIVITY
                    || (m.role == "Tool" && (*index == 0 || history[*index - 1].role != "Tool"))
            })
            .filter(|(i, _)| {
                let end = if history[*i].role == "Tool" {
                    *i + history[*i..]
                        .iter()
                        .take_while(|row| row.role == "Tool")
                        .count()
                } else {
                    *i + 1
                };
                adjacent(
                    history[..*i].iter().rev(),
                    &before.role,
                    left.iter().rev().copied(),
                ) && match &right {
                    Some((role, parts)) => {
                        adjacent(history[end..].iter(), role, parts.iter().copied())
                    }
                    None => end == history.len(),
                }
            });
        let (_, marker) = candidates
            .next()
            .context("Activity not yet indexed. Retry in a moment.")?;
        ensure!(
            candidates.next().is_none(),
            "Multiple matching replies. Open History to inspect the original records."
        );
        Ok(Position {
            from: marker.id,
            backwards: false,
        })
    }
}

struct Page {
    previous: Option<Position>,
    next: Option<Position>,
    source: String,
    detail: Option<super::detail::Detail>,
}

impl Page {
    fn chat(lines: &[deck_protocol::control::ChatLine]) -> Self {
        Self {
            previous: None,
            next: None,
            source: String::new(),
            detail: Some(super::detail::Detail::chat(lines)),
        }
    }
}

fn page(mut rows: Vec<Message>, at: Position, initial: bool) -> anyhow::Result<Page> {
    ensure!(
        rows.iter().all(|m| m.role == "Tool"),
        "Unexpected activity record"
    );
    let extra = rows.len() > ACTIVITY_PAGE;
    let mut next = None;
    if extra {
        if at.backwards {
            rows.remove(0);
        } else {
            next = rows.pop().map(|m| Position {
                from: m.id,
                backwards: false,
            });
        }
    }
    let first = rows.first().context("No saved activity at this position")?;
    if at.backwards {
        ensure!(
            rows.iter().all(|row| row.id < at.from),
            "Invalid previous page"
        );
        next = Some(Position {
            from: at.from,
            backwards: false,
        });
    } else {
        ensure!(
            first.id == at.from,
            "Activity has changed. Reopen this conversation."
        );
    }
    let previous = (!initial && (!at.backwards || extra)).then_some(Position {
        from: first.id,
        backwards: true,
    });
    Ok(Page {
        previous,
        next,
        source: details(&rows),
        detail: super::detail::Detail::changes(&rows),
    })
}

impl Reader {
    pub(crate) fn recent(link: &mut Link, key: &str) -> anyhow::Result<Vec<Message>> {
        Self::scrollback(link, key, None)
    }

    pub(super) fn scrollback(
        link: &mut Link,
        key: &str,
        before: Option<i64>,
    ) -> anyhow::Result<Vec<Message>> {
        let request = match before {
            Some(before) => Request::Earlier {
                key: key.into(),
                before,
            },
            None => Request::Scrollback { key: key.into() },
        };
        let rows = read(link, request, Transcript::OLDER_ROWS * 3 + 1)?;
        ensure!(
            rows.iter().all(|m| before.is_none_or(|id| m.id < id)
                && matches!(
                    m.role.as_str(),
                    "You" | "Agent" | "Image" | "Tool" | ACTIVITY
                )),
            "Unexpected scrollback record"
        );
        Ok(rows)
    }

    pub(super) fn load_activity(
        &mut self,
        index: usize,
        position: Option<Position>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(block) = self.blocks.get(index) else {
            return;
        };
        let offset = block.records.start;
        let row = &self.page.messages[offset];
        let receipt = deck_protocol::control::displayed_receipt(&row.text).map(str::to_owned);
        let incoming = row.role == "You" && block.tool == super::ToolKind::Chat;
        if row.role != ACTIVITY && !incoming {
            return;
        }
        let id = row.id;
        let location = position.map_or_else(
            || {
                if row.role == ACTIVITY && id > 0 && !self.paging.live {
                    return Ok(Location::Known(Position {
                        from: id,
                        backwards: false,
                    }));
                }
                let index = if incoming {
                    let following = &self.page.messages[offset + 1..];
                    let next = following
                        .iter()
                        .take_while(|m| m.role != "You")
                        .position(|m| m.role == ACTIVITY)
                        .context("No message recorded yet. Check Chat in Home.")?;
                    offset + 1 + next
                } else {
                    offset
                };
                Location::new(&self.page.messages, index)
            },
            |at| Ok(Location::Known(at)),
        );
        let key = self.archive_key(id).to_owned();
        // A summary inserted before a tool search hit ends at the
        // retained record, even if the same tool run continues past it.
        let until = self
            .page
            .messages
            .get(offset + 1)
            .filter(|_| !self.paging.live && !incoming)
            .map(|row| row.id);
        let recorded = block.chat.as_ref().map(|exchange| exchange.lines.clone());
        let target = self.target.clone();
        let task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if let Some(receipt) = receipt {
                        let saved = || -> anyhow::Result<_> {
                            let mut link =
                                target.as_ref().context("Machine is offline")?.connect()?;
                            let Reply::ChatReceipt(lines) =
                                link.call(Command::ChatReceipt(receipt))?
                            else {
                                anyhow::bail!("Expected a chat receipt")
                            };
                            Ok(lines)
                        };
                        match saved() {
                            Ok(lines) => return Ok(Page::chat(&lines)),
                            Err(error) => {
                                tracing::warn!(%error,"loading chat receipt");
                                if let Some(lines) = recorded {
                                    return Ok(Page::chat(&lines));
                                }
                                if location.is_err() {
                                    return Err(error);
                                }
                            }
                        }
                    }
                    let mut link = target.context("Machine is offline")?.connect()?;
                    let location = location?;
                    let history = if matches!(location, Location::Between(..)) {
                        Self::recent(&mut link, &key)?
                    } else {
                        Vec::new()
                    };
                    let at = location.resolve(&history)?;
                    let request = Request::Activity {
                        key,
                        from: at.from,
                        backwards: at.backwards,
                    };
                    let mut rows = read(&mut link, request, ACTIVITY_PAGE + 1)?;
                    if let Some(until) = until {
                        rows.retain(|row| row.id < until);
                    }
                    if incoming {
                        if let Some(exchange) = super::chat::archived_inbox(&rows) {
                            return Ok(Page::chat(&exchange.lines));
                        }
                        anyhow::bail!(
                            "No message was recorded for this notification. Check Chat in Home."
                        );
                    }
                    page(rows, at, position.is_none())
                })
                .await;
            let _closed = this.update(cx, |reader, cx| {
                let Some(block) = reader
                    .blocks
                    .iter_mut()
                    .find(|b| reader.page.messages[b.records.start].id == id)
                else {
                    return;
                };
                if !matches!(block.archived, Some(State::Loading { .. })) {
                    return;
                }
                block.archived = Some(match result {
                    Ok(page) => {
                        block.detail = page.detail;
                        block.text = block.detail.is_none().then(|| {
                            cx.new(|cx| {
                                TextViewState::markdown(&page.source, cx).hit_testable(true)
                            })
                        });
                        State::Ready {
                            previous: page.previous,
                            next: page.next,
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error,"loading archived work");
                        State::Failed {
                            error: format!("{error:#}"),
                            retry: position,
                        }
                    }
                });
                cx.notify();
            });
        });
        // Keep the current page laid out while the next request is in flight.
        self.blocks[index].archived = Some(State::Loading { _task: task });
        cx.notify();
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
    fn an_expired_marker_can_find_chat_records_retained_in_full() {
        let live = [
            row(1, "You", "Check"),
            row(2, ACTIVITY, "Ran commands"),
            row(3, "Agent", "Done"),
        ];
        let history = [
            row(6, "You", "Check"),
            row(7, "Tool", "exec deck send"),
            row(8, "Tool", "receipt"),
            row(9, "Agent", "Done"),
        ];
        assert_eq!(
            Location::new(&live, 1)
                .unwrap()
                .resolve(&history)
                .unwrap()
                .from,
            7
        );
    }

    #[test]
    fn split_messages_and_repeated_live_prompts_resolve_only_the_right_run() {
        let text = format!("{}音", "x".repeat(8191));
        let rows = [
            row(1, "Agent", &text),
            row(2, ACTIVITY, "Ran commands"),
            row(3, "Agent", &text),
        ];
        let history = [
            row(6, "Agent", &text[..8191]),
            row(7, "Agent", "音"),
            row(8, ACTIVITY, "Ran commands"),
            row(9, "Agent", &text[..8191]),
            row(10, "Agent", "音"),
        ];
        assert_eq!(
            Location::new(&rows, 1)
                .unwrap()
                .resolve(&history)
                .unwrap()
                .from,
            8
        );
        let mut repeated = rows.to_vec();
        repeated.extend([row(4, ACTIVITY, "Ran commands"), row(5, "Agent", &text)]);
        assert!(Location::new(&repeated, 3).is_err());
    }

    #[test]
    fn a_live_marker_requires_a_unique_matching_pair_of_replies() {
        let rows = [
            row(5, "You", "Go"),
            row(6, ACTIVITY, "Ran commands"),
            row(7, "Agent", "Done"),
        ];
        let location = Location::new(&rows, 1).unwrap();
        assert_eq!(location.resolve(&rows).unwrap().from, 6);
        assert!(location.resolve(&rows[..2]).is_err());
        assert!(location.resolve(&[rows.clone(), rows].concat()).is_err());
        let known = Location::new(&[row(i64::MIN + 6, ACTIVITY, "Ran commands")], 0).unwrap();
        assert_eq!(known.resolve(&[]).unwrap().from, 6);
    }

    #[test]
    fn forward_and_backward_paging_do_not_repeat_the_lookahead_row() {
        let rows: Vec<_> = (1..=ACTIVITY_PAGE + 1)
            .map(|n| {
                row(
                    i64::try_from(n * 2).unwrap(),
                    "Tool",
                    &format!("result-{n}."),
                )
            })
            .collect();
        let first = page(
            rows.clone(),
            Position {
                from: 2,
                backwards: false,
            },
            true,
        )
        .unwrap();
        assert!(first.previous.is_none());
        assert!(!first.source.contains(&rows[ACTIVITY_PAGE].text));
        let last = page(rows[ACTIVITY_PAGE..].to_vec(), first.next.unwrap(), false).unwrap();
        assert!(last.next.is_none());
        let back = page(
            rows[..ACTIVITY_PAGE].to_vec(),
            last.previous.unwrap(),
            false,
        )
        .unwrap();
        assert!(back.previous.is_none());
        assert_eq!(back.source, first.source);
        assert_eq!(back.next.unwrap().from, first.next.unwrap().from);
    }
}

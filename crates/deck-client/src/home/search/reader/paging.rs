//! History and live tabs share one reader. Archived records have database
//! cursors. Live messages need one initial alignment with the index.
use super::{Reader, Target};
use crate::style;
use anyhow::ensure;
use deck_protocol::archive::{ACTIVITY, Conversation, Message, Request};
use gpui_kit::{
    Context, IntoElement, ParentElement as _, Styled as _, Task, component::h_flex, div, px,
};

pub(crate) fn dialogue(message: &Message) -> bool {
    matches!(message.role.as_str(), "You" | "Agent")
}

pub(crate) fn is_work(row: &Message) -> bool {
    matches!(
        row.role.as_str(),
        "Command" | "File changes" | "Tool" | "Tool output" | ACTIVITY
    )
}

// The first live events can still be the tail of the last archived run.
// Display its full summary once that tail expires.
pub(crate) fn before_live(earlier: &[Message], live: &[Message]) -> usize {
    if live.iter().take_while(|m| !dialogue(m)).any(is_work) {
        earlier.len() - earlier.iter().rev().take_while(|m| is_work(m)).count()
    } else {
        earlier.len()
    }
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
pub(crate) fn trim_overlap(history: &mut Vec<Message>, live: &[Message]) {
    let saved: Vec<_> = history
        .iter()
        .enumerate()
        .filter(|(_, m)| dialogue(m))
        .collect();
    let current: Vec<_> = live.iter().filter(|m| dialogue(m)).collect();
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

pub(crate) fn prefix(mut history: Vec<Message>, live: &[Message]) -> Vec<Message> {
    trim_overlap(&mut history, live);
    // Archive IDs occupy the negative half of the reader's sort order.
    // Live IDs stay stable when the asynchronous read completes.
    for row in &mut history {
        row.id += i64::MIN;
    }
    history
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    Earlier,
    Later,
}

#[derive(Default)]
pub(super) struct Paging {
    task: Option<Task<()>>,
    error: Option<(Edge, String)>,
    pub(super) live: bool,
    exhausted: bool,
    browsing: bool,
}

impl Paging {
    pub(super) fn reconnect(&mut self) {
        self.task = None;
        self.error = None;
    }

    pub(super) fn merge_live(
        &mut self,
        page: &Conversation,
        rows: &mut Vec<Message>,
        at_bottom: bool,
    ) {
        // While reading the past, retain the prefix that would otherwise
        // fall out of the live journal. Return to its ordinary budget once
        // following the tail. An empty replay marks a launch change.
        if rows.is_empty() {
            *self = Self::default();
        } else if let (Some(old), Some(first)) = (page.messages.first(), rows.first()) {
            if self.browsing && !at_bottom {
                let count = page.messages.partition_point(|m| m.id < first.id);
                rows.splice(..0, page.messages[..count].iter().cloned());
            } else if old.id != first.id {
                self.exhausted = false;
                self.browsing = false;
            }
        }
        self.live = true;
    }
}

struct Batch {
    rows: Vec<Message>,
    more: bool,
}

fn older(
    first: i64,
    live: &[Message],
    mut fetch: impl FnMut(Option<i64>) -> anyhow::Result<Vec<Message>>,
) -> anyhow::Result<Batch> {
    if let Some(id) = first.checked_sub(i64::MIN) {
        let rows = fetch(Some(id))?;
        return Ok(Batch {
            more: !rows.is_empty(),
            rows: prefix(rows, &[]),
        });
    }
    let mut history = Vec::new();
    let mut before = None;
    let count = live.iter().filter(|row| dialogue(row)).count();
    // A full journal of dialogue may cover more than one index page.
    // Align once, then all subsequent reads use exact exclusive cursors.
    // Bound the search even when the provider has rewritten its history.
    // A page holds at least twelve full 8 KiB records. Cover the
    // 512-event journal plus retained dialogue with room for fragments.
    for _ in 0..64 {
        let rows = fetch(before)?;
        let end = rows.is_empty();
        before = rows.first().map(|row| row.id);
        history.splice(..0, rows);
        // A page starting halfway through the live window can match a
        // later reply. Don't cut the preceding page until it is aligned.
        if !end && history.iter().filter(|row| dialogue(row)).count() <= count {
            continue;
        }
        let mut earlier = history.clone();
        trim_overlap(&mut earlier, live);
        if count == 0 || earlier.len() < history.len() {
            earlier.truncate(before_live(&earlier, live));
            if !earlier.is_empty() || end {
                return Ok(Batch {
                    more: !end,
                    rows: prefix(earlier, &[]),
                });
            }
        }
        if end {
            break;
        }
    }
    anyhow::bail!("Live messages haven't matched the history index yet.")
}

fn read(
    target: &Target,
    key: &str,
    edge: Edge,
    id: i64,
    live: Option<Vec<Message>>,
) -> anyhow::Result<Batch> {
    let mut link = target.connect()?;
    if let Some(messages) = live {
        return older(id, &messages, |before| {
            Reader::scrollback(&mut link, key, before)
        });
    }
    let backwards = edge == Edge::Earlier;
    let request = Request::Adjacent {
        key: key.to_owned(),
        cursor: id,
        backwards,
    };
    let rows = super::archived::read(&mut link, request, 24)?;
    ensure!(
        rows.iter()
            .all(|row| if backwards { row.id < id } else { row.id > id }),
        "Invalid conversation page"
    );
    let more = rows.len() == 24 || (rows.len() == 2 && rows.iter().any(|row| row.role == ACTIVITY));
    Ok(Batch { rows, more })
}

impl Reader {
    fn next_edge(&self) -> Option<Edge> {
        if self.target.is_none()
            || self.paging.task.is_some()
            || self.paging.error.is_some()
            || self.page.messages.is_empty()
            || self.loading.is_some()
        {
            return None;
        }
        let handle = self.scroll.handle();
        let top = -handle.offset().y;
        let limit = handle.max_offset().y;
        let margin = (handle.bounds().size.height * 0.35).min(px(240.));
        if self.paging.live {
            return (self.limited_history
                && !self.paging.exhausted
                && top <= margin
                && (limit <= px(0.5) || !style::at_bottom(handle)))
            .then_some(Edge::Earlier);
        }
        if self.page.later && limit - top <= margin {
            Some(Edge::Later)
        } else if self.page.earlier && top <= margin {
            Some(Edge::Earlier)
        } else {
            None
        }
    }

    pub(super) fn page_observer(cx: &Context<'_, Self>) -> impl IntoElement + use<> {
        let weak = cx.weak_entity();
        // Inspect the settled scroll handle after reflow and tail following.
        // A wheel, thumb drag or keyboard scroll can paint without rendering.
        gpui_kit::canvas(
            |_, _, _| (),
            move |_, (), window, cx| {
                if let Some(reader) = weak.upgrade()
                    && let Some(edge) = reader.read(cx).next_edge()
                {
                    window.defer(cx, move |_, cx| {
                        reader.update(cx, |reader, cx| {
                            if reader.next_edge() == Some(edge) {
                                reader.fetch_page(edge, cx);
                            }
                        });
                    });
                }
            },
        )
        .absolute()
        .inset_0()
    }

    pub(super) fn page_error(&self, cx: &Context<'_, Self>) -> Option<gpui_kit::Div> {
        let (edge, error) = self.paging.error.as_ref()?;
        let edge = *edge;
        Some(
            h_flex()
                .flex_none()
                .px_3()
                .gap_2()
                .child(
                    style::button("Retry")
                        .on_click(cx.listener(move |reader, _, _, cx| reader.fetch_page(edge, cx))),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_color(style::error())
                        .child(error.clone()),
                ),
        )
    }

    fn fetch_page(&mut self, edge: Edge, cx: &mut Context<'_, Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let rows = &self.page.messages;
        let boundary = if edge == Edge::Earlier {
            rows.first()
        } else {
            rows.last()
        };
        let Some(id) = boundary.map(|row| row.id) else {
            return;
        };
        // Only the first read needs the live dialogue to align the two
        // ID spaces. Subsequent pages have an exact database cursor.
        let live = self
            .paging
            .live
            .then(|| if id < 0 { Vec::new() } else { rows.clone() });
        let key = self.archive_key(id).to_owned();
        let start = std::time::Instant::now();
        // Starting a background read changes no pixels except on Retry.
        // Redrawing the whole transcript here delays delivery on long tabs.
        if self.paging.error.take().is_some() {
            cx.notify();
        }
        self.paging.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { read(&target, &key, edge, id, live) })
                .await;
            let _closed = this.update(cx, |reader, cx| {
                reader.paging.task = None;
                cx.notify();
                if edge == Edge::Earlier
                    && reader.page.messages.first().is_none_or(|row| row.id != id)
                {
                    return;
                }
                match result {
                    Ok(batch) => reader.append_page(edge, batch, cx),
                    Err(error) => reader.paging.error = Some((edge, format!("{error:#}"))),
                }
                if deck_protocol::profiling() {
                    tracing::info!(?edge, elapsed = ?start.elapsed(), "conversation page");
                }
            });
        }));
    }

    #[cfg(feature = "test-support")]
    pub(super) fn test_only_page(
        &mut self,
        earlier: bool,
        rows: Vec<Message>,
        cx: &mut Context<'_, Self>,
    ) {
        self.append_page(
            if earlier { Edge::Earlier } else { Edge::Later },
            Batch { rows, more: false },
            cx,
        );
    }

    fn append_page(&mut self, edge: Edge, batch: Batch, cx: &mut Context<'_, Self>) {
        if self.paging.live {
            self.paging.exhausted = !batch.more;
            self.paging.browsing = true;
        } else if edge == Edge::Earlier {
            self.page.earlier = batch.more;
        } else {
            self.page.later = batch.more;
        }
        if batch.rows.is_empty() {
            return;
        }
        let rows = batch.rows;
        // Keep the existing blocks intact. In particular a tool search
        // hit can sit in the middle of a run spanning both pages.
        let mut added = super::blocks(self.page.summary.icon, &rows);
        for block in &mut added {
            if block.activity.is_none() {
                block.expand(&rows, &self.page.summary.directory, cx);
            }
        }
        let (shift, by) = match edge {
            Edge::Earlier => (&mut self.blocks, rows.len()),
            Edge::Later => (&mut added, self.page.messages.len()),
        };
        for block in shift {
            block.records.start += by;
            block.records.end += by;
        }
        if edge == Edge::Earlier {
            if self.paging.live && style::at_bottom(self.scroll.handle()) {
                self.streaming = true;
            } else if let Some(first) = self.page.messages.first() {
                self.anchor.prepend(first.id);
            }
            self.blocks.splice(..0, added);
            self.page.messages.splice(..0, rows);
        } else {
            self.blocks.extend(added);
            self.page.messages.extend(rows);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replies(ids: std::ops::RangeInclusive<i64>) -> Vec<Message> {
        ids.map(|id| Message {
            id,
            role: "Agent".into(),
            text: format!("Reply {id}"),
        })
        .collect()
    }

    #[test]
    fn align_across_pages_before_accepting_a_partial_match() {
        let live = replies(21..=100);
        let batch = older(1, &live, |before| {
            Ok(match before {
                None => replies(37..=100),
                Some(37) => replies(1..=36),
                _ => panic!("unexpected page"),
            })
        })
        .unwrap();
        assert_eq!(batch.rows, prefix(replies(1..=20), &[]));
        let first = batch.rows.first().unwrap().id;
        let end = older(first, &[], |before| {
            assert_eq!(before, Some(1));
            Ok(Vec::new())
        })
        .unwrap();
        assert!(!end.more);
    }

    #[test]
    fn unaligned_history_is_retryable_and_not_the_start() {
        let result = older(1, &replies(11..=12), |before| {
            Ok(if before.is_none() {
                replies(1..=10)
            } else {
                Vec::new()
            })
        });
        assert!(result.is_err());
    }
}

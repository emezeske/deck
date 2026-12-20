//! Old session owners only recorded the CLI exchange. Use the receipt in
//! the result, never the proposed command text, as evidence of a send.
use super::Message;
use deck_protocol::control::{ChatLine, inbox_label};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(PartialEq, Eq)]
pub(super) struct Exchange {
    pub end: usize,
    pub lines: Vec<ChatLine>,
    pub read: Option<std::ops::Range<usize>>,
}

impl Exchange {
    pub(super) fn label(&self, received: bool) -> String {
        let (verb, address) = if received {
            (
                "Received chat from",
                self.lines.first().map(|line| &line.from),
            )
        } else {
            ("Sent chat to", self.lines.first().map(|line| &line.to))
        };
        if let Some(address) = address
            && self.lines.iter().all(|line| {
                if received {
                    &line.from == address
                } else {
                    &line.to == address
                }
            })
        {
            format!("{verb} {address}")
        } else if received {
            "Received chat".into()
        } else {
            "Sent chat".into()
        }
    }
}

fn valid_id(id: &str) -> bool {
    id.split_once(':').is_some_and(|(key, sequence)| {
        key.len() == 64
            && key.bytes().all(|b| b.is_ascii_hexdigit())
            && sequence.parse::<u64>().is_ok_and(|n| n > 0)
    })
}

fn plain(text: &str) -> Vec<ChatLine> {
    let mut lines: Vec<ChatLine> = Vec::new();
    for line in text.trim_end_matches(['\r', '\n']).lines() {
        if let Some((id, rest)) = line.split_once("  ")
            && valid_id(id)
            && let Some((from, rest)) = rest.split_once(" -> ")
            && let Some((to, body)) = rest.split_once("  ")
            && from.contains('/')
            && !to.is_empty()
        {
            lines.push(ChatLine {
                from: from.into(),
                to: to.into(),
                text: body.into(),
            });
        } else if let Some(last) = lines.last_mut() {
            last.text.push('\n');
            last.text.push_str(line);
        }
    }
    lines
}

fn output(text: &str) -> Vec<ChatLine> {
    unpack(text, 2)
}

fn unpack(text: &str, wrappers: u8) -> Vec<ChatLine> {
    // Claude serializes tool results as strings or text blocks. Codex
    // can wrap a command's stdout in its execution result object.
    if !text.contains(" -> ") && !text.contains("destination") {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return plain(text);
    };
    if let Some(text) = value.as_str().or_else(|| value["output"].as_str()) {
        if value["exit_code"].as_i64().is_some_and(|code| code != 0) {
            return Vec::new();
        }
        return if wrappers > 0 {
            unpack(text, wrappers - 1)
        } else {
            plain(text)
        };
    }
    let mut messages = Vec::new();
    for entry in value.as_array().into_iter().flatten() {
        if let Some(body) = entry["text"].as_str() {
            if let (Some(from), Some(to), Some(id)) = (
                entry["from"].as_str(),
                entry["destination"].as_str(),
                entry["id"].as_str(),
            ) && valid_id(id)
            {
                messages.push(ChatLine {
                    from: from.into(),
                    to: to.into(),
                    text: body.into(),
                });
            } else if wrappers > 0 {
                messages.extend(unpack(body, wrappers - 1));
            }
        }
    }
    messages
}

fn call(row: &Message) -> bool {
    row.role == "Command"
        || (row.role == "Tool"
            && (row.text.starts_with("exec ")
                || row.text.starts_with("functions.exec ")
                || super::invocation(&row.text).is_some()
                || row.text.contains("\ncompleted\n")))
}

fn result(rows: &[Message], start: usize) -> Option<Exchange> {
    let row = &rows[start];
    if let Some((_, stdout)) = row.text.split_once("\ncompleted\n") {
        let lines = output(stdout);
        return (!lines.is_empty()).then_some(Exchange {
            end: start + 1,
            lines,
            read: None,
        });
    }
    // A saved invocation and result may be separated by an execution
    // status record. Never cross a new call, reply or prompt.
    for (offset, next) in rows[start + 1..].iter().take(8).enumerate() {
        if !matches!(next.role.as_str(), "Tool" | "Tool output") || call(next) {
            break;
        }
        let mut end = start + 2 + offset;
        while end < rows.len() && super::continuation(&rows[end - 1], &rows[end]) {
            end += 1;
        }
        let lines = if end > start + 2 + offset {
            output(&super::prose(&rows[start + 1 + offset..end]))
        } else {
            output(&next.text)
        };
        if !lines.is_empty() {
            return Some(Exchange {
                end,
                lines,
                read: None,
            });
        }
    }
    None
}

pub(super) fn archived_inbox(rows: &[Message]) -> Option<Exchange> {
    let index = rows
        .iter()
        .position(|row| call(row) && inbox_command(&row.text))?;
    result(rows, index)
}

fn inbox_command(command: &str) -> bool {
    command.contains("deck inbox --unread") || command.contains("deck --json inbox --unread")
}

pub(super) fn exchanges(rows: &[Message]) -> BTreeMap<usize, Exchange> {
    let mut pending = None;
    let mut exchanges = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        if row.role == "You" {
            pending = inbox_label(&row.text).map(|_| index);
            continue;
        }
        if !call(row) {
            continue;
        }
        let command = row
            .text
            .split_once("\ncompleted\n")
            .map_or(row.text.as_str(), |(command, _)| command);
        if command.contains("deck send ") || command.contains("deck --json send ") {
            if let Some(exchange) = result(rows, index) {
                exchanges.insert(index, exchange);
            }
        } else if let Some(wake) = pending
            && inbox_command(command)
            && let Some(mut exchange) = result(rows, index)
        {
            pending = None;
            // A bare inbox fetch repeats the chat verbatim. Compound
            // commands can contain other useful results, so keep them.
            if !command.contains([';', '&', '|', '\n']) {
                exchange.read = Some(index..exchange.end);
            }
            exchange.end = wake + 1;
            exchanges.insert(wake, exchange);
        }
    }
    exchanges
}

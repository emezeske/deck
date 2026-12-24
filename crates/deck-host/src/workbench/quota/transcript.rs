//! The token counts in the agents' transcripts. Their formats are
//! undocumented, so a line that does not fit is passed over.
use deck_protocol::{live::Provider, quota::Reading};
use serde::Deserialize;
use std::path::Path;

/// No reply comes near it. A larger number would not fit the database once
/// summed.
const MOST: u64 = 1 << 32;

#[derive(Clone, Copy)]
pub(super) struct Tokens {
    /// Neither written to a cache nor read from one.
    pub(super) input: u64,
    pub(super) written: u64,
    /// Written to a cache that lasts an hour.
    pub(super) written_hour: u64,
    pub(super) cached: u64,
    pub(super) output: u64,
}

pub(super) struct Reply {
    pub(super) id: String,
    pub(super) session: String,
    pub(super) model: Option<String>,
    pub(super) time: i64,
    pub(super) tokens: Tokens,
    pub(super) fast: bool,
}

pub(super) enum Entry {
    Reply(Reply),
    /// What Codex said of a limit after a reply, with the limit's label.
    Limit(String, Reading),
}

pub(super) struct Parser {
    provider: Provider,
    /// The thread a Codex file is named for.
    thread: String,
    /// Whether the last reply was one of this thread. A fork's copies all
    /// come before its first own reply. False until the first reply of each
    /// chunk, which can lose a reading. The next reply brings another.
    own: bool,
}

fn seconds<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    let text = std::borrow::Cow::<str>::deserialize(deserializer)?;
    let time: jiff::Timestamp = text.parse().map_err(serde::de::Error::custom)?;
    Ok(time.as_second())
}

#[derive(Deserialize)]
struct ClaudeLine {
    #[serde(rename = "timestamp", deserialize_with = "seconds")]
    time: i64,
    #[serde(rename = "sessionId")]
    session: String,
    message: ClaudeMessage,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    id: String,
    model: String,
    usage: ClaudeUsage,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    cache_creation: Option<CacheCreation>,
    speed: Option<String>,
}

#[derive(Deserialize)]
struct CacheCreation {
    #[serde(default)]
    ephemeral_1h_input_tokens: u64,
}

#[derive(Deserialize)]
struct CodexLine<T> {
    #[serde(rename = "timestamp", deserialize_with = "seconds")]
    time: i64,
    payload: T,
}

#[derive(Deserialize)]
struct CodexRecord {
    thread_id: String,
    session_id: Option<String>,
    response_id: String,
    model: Option<String>,
    usage: CodexUsage,
}

#[derive(Deserialize)]
struct CodexUsage {
    /// Includes the cached and written ones.
    #[serde(default, rename = "input_tokens")]
    input: u64,
    #[serde(default, rename = "cached_input_tokens")]
    cached: u64,
    #[serde(default, rename = "cache_write_input_tokens")]
    written: u64,
    #[serde(default, rename = "output_tokens")]
    output: u64,
}

#[derive(Deserialize)]
struct TokenCount {
    rate_limits: RateLimits,
}

#[derive(Deserialize)]
struct RateLimits {
    primary: Option<Window>,
    secondary: Option<Window>,
}

#[derive(Deserialize)]
struct Window {
    used_percent: f64,
    #[serde(rename = "window_minutes")]
    minutes: Option<u64>,
    resets_at: Option<i64>,
}

fn contains(bytes: &[u8], text: &str) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|bytes| bytes.contains(text))
}

impl Parser {
    pub(super) fn new(provider: Provider, path: &Path) -> Self {
        let name = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let thread = name
            .len()
            .checked_sub(36)
            .and_then(|start| name.get(start..))
            .unwrap_or(name);
        Self {
            provider,
            thread: thread.to_owned(),
            own: false,
        }
    }

    pub(super) fn line(&mut self, line: &[u8]) -> Vec<Entry> {
        match self.provider {
            Provider::Claude => claude(line).map(Entry::Reply).into_iter().collect(),
            Provider::Codex => self.codex(line),
        }
    }

    fn codex(&mut self, line: &[u8]) -> Vec<Entry> {
        // Its kind comes first in a line, and the line can be megabytes.
        // The prefix is ASCII up to there, or this is another kind of line.
        let start = String::from_utf8_lossy(&line[..line.len().min(200)]);
        if start.contains(r#""token_usage_record""#) {
            let Ok(line) = serde_json::from_slice::<CodexLine<CodexRecord>>(line) else {
                return Vec::new();
            };
            let record = line.payload;
            // A fork starts with copies of its parent's, stamped with the
            // time of the fork.
            self.own = record.thread_id == self.thread;
            if !self.own {
                return Vec::new();
            }
            let usage = record.usage;
            let cached = usage.cached.min(MOST);
            let written = usage.written.min(MOST);
            return vec![Entry::Reply(Reply {
                id: record.response_id,
                session: record.session_id.unwrap_or(record.thread_id),
                model: record.model,
                time: line.time,
                tokens: Tokens {
                    input: usage.input.min(MOST).saturating_sub(cached + written),
                    written,
                    written_hour: 0,
                    cached,
                    output: usage.output.min(MOST),
                },
                fast: false,
            })];
        }
        // The limits come after the reply's tool calls. Copied ones are older
        // than their stamp, and can come without their replies.
        if !self.own || !start.contains(r#""token_count""#) {
            return Vec::new();
        }
        let Ok(line) = serde_json::from_slice::<CodexLine<TokenCount>>(line) else {
            return Vec::new();
        };
        let time = line.time;
        let limits = line.payload.rate_limits;
        [("primary", limits.primary), ("secondary", limits.secondary)]
            .into_iter()
            .filter_map(|(key, window)| {
                let window = window?;
                let percent = crate::session::live::usage::whole_percent(window.used_percent)?;
                Some(Entry::Limit(
                    crate::session::live::usage::codex_label(window.minutes, key),
                    Reading {
                        time,
                        percent,
                        resets: window.resets_at,
                    },
                ))
            })
            .collect()
    }
}

fn claude(line: &[u8]) -> Option<Reply> {
    if !contains(line, r#""usage""#) {
        return None;
    }
    let line: ClaudeLine = serde_json::from_slice(line).ok()?;
    let message = line.message;
    // What the CLI itself says in the agent's place.
    if message.model == "<synthetic>" {
        return None;
    }
    let usage = message.usage;
    let hour = usage
        .cache_creation
        .map_or(0, |written| written.ephemeral_1h_input_tokens)
        .min(MOST);
    Some(Reply {
        id: message.id,
        session: line.session,
        model: Some(message.model),
        time: line.time,
        tokens: Tokens {
            input: usage.input_tokens.min(MOST),
            written: usage
                .cache_creation_input_tokens
                .min(MOST)
                .saturating_sub(hour),
            written_hour: hour,
            cached: usage.cache_read_input_tokens.min(MOST),
            output: usage.output_tokens.min(MOST),
        },
        fast: usage.speed.as_deref() == Some("fast"),
    })
}

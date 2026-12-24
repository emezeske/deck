//! Plan usage belongs to the CLI signed in on this machine. Query it without
//! attaching to a conversation or relying on the version of a detached owner.
use super::{
    runtime::{Input, Threads},
    wire,
};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    control::{Reply, UsageLimit},
    live::Provider,
};
use serde_json::{Value, json};
use std::{
    sync::{Mutex, TryLockError, mpsc},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(crate) struct Cache {
    claude: Mutex<Option<Reading>>,
    codex: Mutex<Option<Reading>>,
}

struct Reading {
    result: Result<Vec<UsageLimit>, String>,
    /// Unix seconds.
    time: i64,
    expires: Instant,
}

impl Cache {
    pub(crate) fn read(&self, provider: Provider) -> anyhow::Result<Reply> {
        self.lookup(provider, || query(provider))
    }

    /// The last successful reading and when it was taken, in Unix seconds.
    /// None while another is being taken.
    pub(crate) fn latest(&self, provider: Provider) -> Option<(i64, Vec<UsageLimit>)> {
        let slot = self.slot(provider).try_lock().ok()?;
        let reading = slot.as_ref()?;
        Some((reading.time, reading.result.as_ref().ok()?.clone()))
    }

    fn slot(&self, provider: Provider) -> &Mutex<Option<Reading>> {
        match provider {
            Provider::Claude => &self.claude,
            Provider::Codex => &self.codex,
        }
    }

    fn lookup(
        &self,
        provider: Provider,
        fetch: impl FnOnce() -> anyhow::Result<Vec<UsageLimit>>,
    ) -> anyhow::Result<Reply> {
        let slot = self.slot(provider);
        // Keep the lock private to this provider. Concurrent viewers get
        // a pending response instead of waiting on another CLI launch.
        let mut slot = match slot.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::WouldBlock) => return Ok(Reply::Usage(None)),
            Err(TryLockError::Poisoned(_)) => bail!("usage cache unavailable"),
        };
        if slot
            .as_ref()
            .is_none_or(|reading| reading.expires <= Instant::now())
        {
            let result = fetch().map_err(|error| format!("{error:#}"));
            let time = jiff::Timestamp::now().as_second();
            let seconds = result
                .as_ref()
                .map_or(60, |limits| cache_seconds(limits, time));
            *slot = Some(Reading {
                result,
                time,
                expires: Instant::now() + Duration::from_secs(seconds),
            });
        }
        let reading = slot.as_ref().context("missing usage reading")?;
        let limits = reading
            .result
            .as_ref()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(Reply::Usage(Some((
            limits.clone(),
            reading
                .expires
                .saturating_duration_since(Instant::now())
                .as_secs()
                + 1,
        ))))
    }
}

fn cache_seconds(limits: &[UsageLimit], now: i64) -> u64 {
    // Refresh an exhausted window at its reset. A stale timestamp from
    // the CLI must not make every viewer launch another query.
    limits
        .iter()
        .filter_map(|limit| limit.resets)
        .filter(|&reset| reset > now)
        .map(|reset| reset.abs_diff(now))
        .fold(600, u64::min)
}

fn query(provider: Provider) -> anyhow::Result<Vec<UsageLimit>> {
    // Neither command gets a user prompt, thread, project or transcript.
    // Keep stdin open until the reply. Codex cancels pending requests at EOF.
    let directory = tempfile::tempdir()?;
    let mut command = match provider {
        Provider::Claude => {
            let mut command = wire::command("claude")?;
            command.args([
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--no-session-persistence",
                "--strict-mcp-config",
                "--setting-sources",
                "user",
            ]);
            command
        }
        Provider::Codex => {
            let mut command = wire::command("codex")?;
            command.arg("app-server");
            command
        }
    };
    command.current_dir(directory.path());
    let mut threads = Threads::default();
    let (events, input) = mpsc::sync_channel(4);
    let (_child, write) = wire::start(command, events, &mut threads)?;
    let send = |value| {
        write
            .try_send(value)
            .map_err(|_| anyhow::anyhow!("usage request undeliverable"))
    };
    match provider {
        Provider::Claude => {
            send(
                json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}}),
            )?;
            send(
                json!({"type":"control_request","request_id":"usage","request":{"subtype":"get_usage"}}),
            )?;
        }
        Provider::Codex => {
            send(
                json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"deck","title":"Deck","version":env!("CARGO_PKG_VERSION")}}}),
            )?;
            send(json!({"method":"initialized"}))?;
            send(json!({"id":2,"method":"account/rateLimits/read"}))?;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .context("usage query timed out")?;
        let Input::Record(record) = input
            .recv_timeout(remaining)
            .context("waiting for usage reply")?
        else {
            bail!("CLI closed before reporting usage");
        };
        // Never forward raw responses or CLI errors. They can include
        // account details unrelated to the requested percentages.
        match provider {
            Provider::Claude if record["response"]["request_id"] == "usage" => {
                return claude(&record["response"]["response"]["rate_limits"]);
            }
            Provider::Codex if record["id"] == 2 => {
                return codex(&record["result"]["rateLimits"]);
            }
            _ => {}
        }
    }
}

fn percent(value: &Value) -> anyhow::Result<u8> {
    let number = value.as_f64().context("missing usage percentage")?;
    whole_percent(number).context("invalid usage percentage")
}

pub(crate) fn whole_percent(number: f64) -> Option<u8> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked percentage rounded to whole units"
    )]
    (0.0..=100.0)
        .contains(&number)
        .then(|| number.round() as u8)
}

/// What Deck calls a Codex limit, from the length of its window.
pub(crate) fn codex_label(minutes: Option<u64>, key: &str) -> String {
    match minutes {
        Some(10080) => "Weekly".into(),
        Some(300) => "5 hours".into(),
        Some(minutes) => format!("{minutes} min"),
        None => key.to_owned(),
    }
}

fn claude(data: &Value) -> anyhow::Result<Vec<UsageLimit>> {
    let mut limits = Vec::new();
    let mut push = |label: &str, window: &Value| -> anyhow::Result<()> {
        if !window.is_null() {
            let reset = window["resets_at"]
                .as_str()
                .map(str::parse::<jiff::Timestamp>)
                .transpose()
                // Parse errors can include the original CLI input.
                .map_err(|_| anyhow::anyhow!("invalid Claude usage reset time"))?;
            limits.push(UsageLimit {
                label: label.to_owned(),
                percent: percent(&window["utilization"])?,
                resets: reset.map(jiff::Timestamp::as_second),
            });
        }
        Ok(())
    };
    push("Weekly", &data["seven_day"])?;
    if let Some(fable) = data["model_scoped"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["display_name"] == "Fable"))
    {
        push("Fable", fable)?;
    }
    push("5 hours", &data["five_hour"])?;
    ensure!(!limits.is_empty(), "Claude did not report plan limits");
    Ok(limits)
}

fn codex(data: &Value) -> anyhow::Result<Vec<UsageLimit>> {
    let mut limits = Vec::new();
    for key in ["primary", "secondary"] {
        let window = &data[key];
        if window.is_null() {
            continue;
        }
        limits.push(UsageLimit {
            label: codex_label(window["windowDurationMins"].as_u64(), key),
            percent: percent(&window["usedPercent"])?,
            resets: window["resetsAt"].as_i64(),
        });
    }
    ensure!(!limits.is_empty(), "Codex did not report plan limits");
    Ok(limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_limits_are_distinct_from_token_counts_and_spend() {
        let rows = claude(&json!({
            "seven_day":{"utilization":2,"resets_at":"2026-12-25T06:00:00+00:00"},
            "model_scoped":[{"display_name":"Fable","utilization":0,"resets_at":"2026-12-25T06:00:00+00:00"}],
            "extra_usage":{"utilization":99}
        }))
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].resets, Some(1_798_178_400));
        assert_eq!((rows[1].label.as_str(), rows[1].percent), ("Fable", 0));
        assert_eq!(rows[1].resets, Some(1_798_178_400));
        let rows = codex(&json!({
            "primary":{"usedPercent":28,"windowDurationMins":10080,"resetsAt":1_798_236_675},
            "secondary":{"usedPercent":51,"windowDurationMins":300}
        }))
        .unwrap();
        assert_eq!((rows[0].label.as_str(), rows[0].percent), ("Weekly", 28));
        assert_eq!(rows[1].percent, 51);
        assert!(codex(&json!({"primary":{"usedPercent":-1}})).is_err());
        assert!(claude(&Value::Null).is_err());
    }

    #[test]
    fn cached_errors_hide_malformed_cli_input() {
        let cache = Cache::default();
        let error = cache
            .lookup(Provider::Claude, || {
                claude(&json!({
                    "seven_day":{"utilization":2,"resets_at":"2026-12-25T06:00:00Z private-account"}
                }))
            })
            .unwrap_err();
        assert_eq!(format!("{error:#}"), "invalid Claude usage reset time");
    }

    #[test]
    fn cache_expires_at_the_next_future_reset_or_after_ten_minutes() {
        let limits = codex(&json!({
            "primary":{"usedPercent":10,"resetsAt":2000},
            "secondary":{"usedPercent":100,"resetsAt":1005}
        }))
        .unwrap();
        assert_eq!(cache_seconds(&limits, 1000), 5);
        assert_eq!(cache_seconds(&limits, 1005), 600);
        assert_eq!(cache_seconds(&limits, 1999), 1);
        assert_eq!(cache_seconds(&limits, 2001), 600);
    }

    #[test]
    fn concurrent_viewers_share_one_query_per_provider() {
        let cache = Cache::default();
        let get = || {
            cache.lookup(Provider::Claude, || {
                assert!(matches!(
                    cache.lookup(Provider::Claude, || panic!()).unwrap(),
                    Reply::Usage(None)
                ));
                claude(&json!({"seven_day":{"utilization":2}}))
            })
        };
        assert!(matches!(get().unwrap(), Reply::Usage(Some(_))));
        assert!(matches!(
            cache.lookup(Provider::Claude, || panic!()).unwrap(),
            Reply::Usage(Some(_))
        ));
        assert!(cache.lookup(Provider::Codex, || bail!("offline")).is_err());
        assert!(cache.lookup(Provider::Codex, || panic!()).is_err());
    }
}

//! `deck quota`: the plan limits that the message box shows as pies.
mod history;
pub(super) use history::run as history;

use super::{C, Link, Reply, emit};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{control::UsageLimit, live::Provider};
use serde_json::json;
use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

const PROVIDERS: [(&str, Provider); 2] = [
    ("Claude Code", Provider::Claude),
    ("Codex", Provider::Codex),
];

fn read(provider: Provider) -> anyhow::Result<Vec<UsageLimit>> {
    let mut link = Link::local()?;
    // The host asks the agent's CLI for up to 12 s. It answers None while it
    // does so for someone else.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match link.call(C::Usage(provider))? {
            Reply::Usage(Some((limits, _))) => return Ok(limits),
            Reply::Usage(None) => {}
            _ => bail!("unexpected reply about plan usage"),
        }
        ensure!(Instant::now() < deadline, "timed out reading plan usage");
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn remaining(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    let (days, hours) = (minutes / 1440, minutes / 60 % 24);
    match (days, hours) {
        (0, 0) => format!("{minutes}m"),
        (0, _) => format!("{hours}h {}m", minutes % 60),
        _ => format!("{days}d {hours}h"),
    }
}

fn describe(limit: &UsageLimit, now: i64, zone: &jiff::tz::TimeZone) -> anyhow::Result<String> {
    let mut text = format!("  {:<8} {:>3}% used", limit.label, limit.percent);
    if let Some(reset) = limit.resets {
        let time = jiff::Timestamp::from_second(reset).context("invalid reset time")?;
        write!(
            text,
            ", resets {} (in {})",
            zone.to_datetime(time).strftime("%a %b %-d %H:%M"),
            remaining(reset - now)
        )?;
    }
    Ok(text)
}

pub(super) fn run(json: bool) -> anyhow::Result<u8> {
    let results = std::thread::scope(|scope| {
        PROVIDERS
            .map(|(name, provider)| {
                let thread = std::thread::Builder::new()
                    .name("quota".into())
                    .spawn_scoped(scope, move || read(provider));
                (name, thread)
            })
            .map(|(name, thread)| {
                let result = thread.map_err(anyhow::Error::from).and_then(|thread| {
                    thread
                        .join()
                        .map_err(|_| anyhow::anyhow!("worker failed"))?
                });
                (name, result)
            })
    });
    let now = jiff::Timestamp::now().as_second();
    let zone = jiff::tz::TimeZone::system();
    let mut failed = false;
    let mut rows = Vec::new();
    let mut lines = Vec::new();
    for (name, result) in results {
        lines.push(name.to_owned());
        match result {
            Ok(limits) => {
                for limit in &limits {
                    lines.push(describe(limit, now, &zone)?);
                }
                rows.push(json!({"agent":name,"limits":limits}));
            }
            Err(error) => {
                failed = true;
                lines.push(format!("  unavailable: {error:#}"));
                rows.push(json!({"agent":name,"error":format!("{error:#}")}));
            }
        }
    }
    emit(json, &rows, lines.join("\n"))?;
    Ok(u8::from(failed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_shows_its_reset_only_when_known() {
        let zone = jiff::tz::TimeZone::UTC;
        let mut limit = UsageLimit {
            label: "Weekly".into(),
            percent: 62,
            resets: None,
        };
        let now = 1_798_178_400 - 187_260;
        assert_eq!(
            describe(&limit, now, &zone).unwrap(),
            "  Weekly    62% used"
        );
        limit.resets = Some(1_798_178_400);
        assert_eq!(
            describe(&limit, now, &zone).unwrap(),
            "  Weekly    62% used, resets Fri Dec 25 06:00 (in 2d 4h)"
        );
        assert_eq!(remaining(7_500), "2h 5m");
        assert_eq!(remaining(59 * 60), "59m");
        // A reading can outlive its window by a moment.
        assert_eq!(remaining(-5), "0m");
    }
}

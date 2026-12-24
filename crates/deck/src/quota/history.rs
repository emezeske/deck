//! `deck quota --history`: what Home's Quota tab shows.
use super::PROVIDERS;
use crate::{C, Directory, Link, Reply, emit};
use anyhow::{Context as _, bail};
use deck_protocol::{
    live::Provider,
    quota::{DAY, Group, HOUR, History, Limit, Share, merge, shares},
};
use jiff::{civil::Date, tz::TimeZone};
use serde_json::json;
use std::fmt::Write as _;

/// Rows of a table before the rest is summed up.
const ROWS: usize = 15;

struct Answer<'a> {
    machine: &'a str,
    key: &'a str,
    result: anyhow::Result<History>,
}

fn ask(directory: &Directory, days: u8) -> Vec<Answer<'_>> {
    let machines = std::iter::once((&directory.local, true)).chain(
        directory
            .peers
            .iter()
            .map(|peer| (&peer.machine, peer.online)),
    );
    std::thread::scope(|scope| {
        let threads: Vec<_> = machines
            .map(|(machine, online)| {
                let thread = online.then(|| {
                    std::thread::Builder::new()
                        .name("quota-history".into())
                        .spawn_scoped(scope, move || {
                            match Link::target(directory, &machine.key)?
                                .call(C::QuotaHistory(days))?
                            {
                                Reply::QuotaHistory(history) => Ok(*history),
                                _ => bail!("unexpected reply about quota history"),
                            }
                        })
                });
                (machine, thread)
            })
            .collect();
        threads
            .into_iter()
            .map(|(machine, thread)| Answer {
                machine: &machine.name,
                key: &machine.key,
                result: match thread {
                    None => Err(anyhow::anyhow!("offline")),
                    Some(thread) => thread.map_err(anyhow::Error::from).and_then(|thread| {
                        thread
                            .join()
                            .map_err(|_| anyhow::anyhow!("worker failed"))?
                    }),
                },
            })
            .collect()
    })
}

/// The last reading of each day, under the day's name.
fn readings(limits: &[&Limit], zone: &TimeZone) -> anyhow::Result<String> {
    let mut days = std::collections::BTreeMap::<Date, Vec<Option<u8>>>::new();
    for (index, limit) in limits.iter().enumerate() {
        for reading in &limit.readings {
            let time = jiff::Timestamp::from_second(reading.time).context("invalid time")?;
            let row = days
                .entry(zone.to_datetime(time).date())
                .or_insert_with(|| vec![None; limits.len()]);
            row[index] = Some(reading.percent);
        }
    }
    let mut text = format!("  {:<12}", "");
    for limit in limits {
        write!(text, " {:>8}", limit.label)?;
    }
    for (day, row) in days {
        write!(text, "\n  {:<12}", day.strftime("%a %b %-d").to_string())?;
        for percent in row {
            let percent = percent.map_or_else(|| "-".into(), |percent| format!("{percent}%"));
            write!(text, " {percent:>8}")?;
        }
    }
    Ok(text)
}

fn portion(weight: u64, total: u64) -> String {
    #[expect(clippy::cast_precision_loss, reason = "shown with one decimal")]
    let percent = weight as f64 / total as f64 * 100.;
    format!("{percent:.1}%")
}

/// What a row stands for, from its largest part.
fn label(row: &Share<'_>, group: Group, machines: &[&str]) -> String {
    let Some(part) = row.parts.first() else {
        return String::new();
    };
    let machine = machines.get(part.machine).copied().unwrap_or("?");
    let spending = part.spending;
    match group {
        Group::Session => {
            let title: String = spending
                .title
                .as_deref()
                .unwrap_or(&spending.key)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(60)
                .collect();
            let project = spending.project.as_deref().unwrap_or("general");
            let model = spending.model.as_deref().unwrap_or("unknown model");
            format!("{title}  {project}/{machine}  {model}")
        }
        Group::Project => spending.project.as_deref().unwrap_or("general").into(),
        Group::Model => spending.model.as_deref().unwrap_or("unknown").into(),
        Group::Machine => machine.into(),
    }
}

fn table(
    title: &str,
    rows: &[Share<'_>],
    group: Group,
    machines: &[&str],
) -> anyhow::Result<String> {
    let total = rows
        .iter()
        .map(|row| row.weight)
        .fold(0, u64::saturating_add);
    let mut text = format!("  {title}");
    for row in rows.iter().take(ROWS) {
        write!(
            text,
            "\n  {:>6}  {}",
            portion(row.weight, total),
            label(row, group, machines)
        )?;
    }
    if let Some(rest) = rows.get(ROWS..).filter(|rest| !rest.is_empty()) {
        let weight = rest
            .iter()
            .map(|row| row.weight)
            .fold(0, u64::saturating_add);
        write!(
            text,
            "\n  {:>6}  {} more",
            portion(weight, total),
            rest.len()
        )?;
    }
    Ok(text)
}

fn describe(
    provider: Provider,
    limits: &[Limit],
    machines: &[(&str, &History)],
    zone: &TimeZone,
) -> anyhow::Result<String> {
    let names: Vec<_> = machines.iter().map(|(name, _)| *name).collect();
    let limits: Vec<_> = limits
        .iter()
        .filter(|limit| limit.provider == provider)
        .collect();
    let mut parts = vec![if limits.is_empty() {
        "  No readings yet".to_owned()
    } else {
        readings(&limits, zone)?
    }];
    let mut groups = vec![
        ("Sessions", Group::Session),
        ("Projects", Group::Project),
        ("Models", Group::Model),
    ];
    if machines.len() > 1 {
        groups.push(("Machines", Group::Machine));
    }
    for (title, group) in groups {
        let spending = machines.iter().map(|(_, history)| &history.spending[..]);
        let rows = shares(spending, provider, group, (0, i64::MAX));
        if !rows.is_empty() {
            parts.push(table(title, &rows, group, &names)?);
        }
    }
    Ok(parts.join("\n\n"))
}

pub(crate) fn run(json: bool, days: u8) -> anyhow::Result<u8> {
    let directory = Link::local()?.directory()?;
    let answers = ask(&directory, days);
    let found: Vec<_> = answers
        .iter()
        .filter_map(|answer| Some((answer.machine, answer.result.as_ref().ok()?)))
        .collect();
    let limits = merge(found.iter().map(|(_, history)| *history));
    let failed = answers.iter().any(|answer| answer.result.is_err());
    let now = jiff::Timestamp::now().as_second();
    let data = json!({
        "from": (now - i64::from(days) * DAY).div_euclid(HOUR) * HOUR,
        "to": now,
        "limits": limits,
        "machines": answers.iter().map(|answer| match &answer.result {
            Ok(history) => json!({
                "machine": answer.machine,
                "key": answer.key,
                "importing": history.importing,
                "spending": history.spending,
            }),
            Err(error) => json!({
                "machine": answer.machine,
                "key": answer.key,
                "error": format!("{error:#}"),
            }),
        }).collect::<Vec<_>>(),
    });
    let zone = TimeZone::system();
    let mut text = Vec::new();
    for (name, provider) in PROVIDERS {
        text.push(format!(
            "{name}, last {days} days\n{}",
            describe(provider, &limits, &found, &zone)?
        ));
    }
    for answer in &answers {
        match &answer.result {
            Ok(history) if history.importing => text.push(format!(
                "{} is still reading older transcripts, so sessions can be missing.",
                answer.machine
            )),
            Ok(_) => {}
            Err(error) => text.push(format!("{} is missing: {error:#}", answer.machine)),
        }
    }
    emit(json, &data, text.join("\n\n"))?;
    Ok(u8::from(failed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::quota::{Reading, Spending};

    #[test]
    fn a_history_lists_daily_readings_and_the_largest_users() {
        let reading = |time, percent| Reading {
            time,
            percent,
            resets: None,
        };
        let limit = |label: &str, readings| Limit {
            provider: Provider::Claude,
            label: label.into(),
            readings,
        };
        let spending = |key: &str, title: Option<&str>, weight| Spending {
            provider: Provider::Claude,
            key: key.into(),
            title: title.map(str::to_owned),
            project: title.map(|_| "deck".into()),
            model: Some("claude-opus-5-6".into()),
            open: None,
            hours: vec![(0, weight)],
        };
        let history = History {
            importing: false,
            limits: vec![
                limit(
                    "Weekly",
                    vec![reading(0, 3), reading(HOUR, 5), reading(DAY, 9)],
                ),
                limit("Fable", vec![reading(DAY, 1)]),
            ],
            spending: vec![
                spending("claude:x", Some("Fix\nthe build"), 750),
                spending("claude:y", None, 250),
            ],
        };
        let text = describe(
            Provider::Claude,
            &history.limits,
            &[("desktop", &history)],
            &TimeZone::UTC,
        )
        .unwrap();
        assert_eq!(
            text,
            "                 Weekly    Fable
  Thu Jan 1          5%        -
  Fri Jan 2          9%       1%

  Sessions
   75.0%  Fix the build  deck/desktop  claude-opus-5-6
   25.0%  claude:y  general/desktop  claude-opus-5-6

  Projects
   75.0%  deck
   25.0%  general

  Models
  100.0%  claude-opus-5-6"
        );
    }
}

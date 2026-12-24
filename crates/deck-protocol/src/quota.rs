//! Where the plan limits went: readings of how much of each is used, and
//! what every conversation cost, by the hour. A host reports its own
//! machine. A viewer asks them all and merges the readings, since they share
//! the accounts signed in on them.
use crate::{SurfaceId, live::Provider};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const HOUR: i64 = 3600;
pub const DAY: i64 = 24 * HOUR;
/// How far back a viewer can ask, in days. Hosts keep a little more.
pub const MAX_DAYS: u8 = 28;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    /// Whether transcripts from before are still being read, so sessions can
    /// be missing.
    pub importing: bool,
    pub limits: Vec<Limit>,
    pub spending: Vec<Spending>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limit {
    pub provider: Provider,
    /// As in [`crate::control::UsageLimit`].
    pub label: String,
    /// Oldest first.
    pub readings: Vec<Reading>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reading {
    /// Unix seconds.
    pub time: i64,
    pub percent: u8,
    pub resets: Option<i64>,
}

/// What one conversation, its sub-agents included, used of one model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spending {
    pub provider: Provider,
    /// The agent's name and its conversation's ID, as in history.
    pub key: String,
    pub title: Option<String>,
    pub project: Option<String>,
    pub model: Option<String>,
    /// The tab it is open in.
    pub open: Option<SurfaceId>,
    /// Oldest first, only hours with use: when each starts in Unix seconds,
    /// and its tokens weighted by their API prices. Vendors do not say how
    /// tokens count toward a plan, so this only compares conversations.
    pub hours: Vec<(i64, u64)>,
}

impl Spending {
    /// What it used in the hours that start within `from..to`.
    #[must_use]
    pub fn within(&self, from: i64, to: i64) -> u64 {
        self.hours
            .iter()
            .filter(|(hour, _)| (from..to).contains(hour))
            .fold(0, |sum, (_, weight)| sum.saturating_add(*weight))
    }
}

/// Whether two readings are of the same window. Vendors report a window's
/// end with some jitter, and none before it is first used.
#[must_use]
pub fn same_window(a: &Reading, b: &Reading) -> bool {
    match (a.resets, b.resets) {
        (Some(a), Some(b)) => a.abs_diff(b) <= HOUR.unsigned_abs(),
        (None, None) => true,
        _ => false,
    }
}

/// One line per limit from every machine's readings.
#[must_use]
pub fn merge<'a>(histories: impl IntoIterator<Item = &'a History>) -> Vec<Limit> {
    let mut merged: Vec<Limit> = Vec::new();
    for limit in histories.into_iter().flat_map(|history| &history.limits) {
        if let Some(line) = merged
            .iter_mut()
            .find(|line| line.provider == limit.provider && line.label == limit.label)
        {
            line.readings.extend(&limit.readings);
        } else {
            merged.push(limit.clone());
        }
    }
    for line in &mut merged {
        line.readings.sort_by_key(|reading| reading.time);
        // Replies that overlap report slightly older percentages. A larger
        // fall is real: a vendor can reset a limit early.
        let mut last: Option<Reading> = None;
        for reading in &mut line.readings {
            if let Some(last) = last
                && same_window(&last, reading)
                && last.percent.saturating_sub(reading.percent) <= 2
            {
                reading.percent = reading.percent.max(last.percent);
            }
            last = Some(*reading);
        }
    }
    // The limit that matters most first, as the CLIs list them.
    merged.sort_by_key(|line| match line.label.as_str() {
        "Weekly" => 0,
        "5 hours" => 2,
        _ => 1,
    });
    merged
}

/// What a table of use has a row for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Session,
    Project,
    Model,
    Machine,
}

/// One row, with the parts it adds up. The largest part comes first.
#[derive(Clone, Debug)]
pub struct Share<'a> {
    pub weight: u64,
    pub parts: Vec<Part<'a>>,
}

#[derive(Clone, Copy, Debug)]
pub struct Part<'a> {
    /// Which of the given machines it is from.
    pub machine: usize,
    pub spending: &'a Spending,
    pub weight: u64,
}

/// Adds up the hours that start within `from..to`, the largest row first.
#[must_use]
pub fn shares<'a>(
    machines: impl IntoIterator<Item = &'a [Spending]>,
    provider: Provider,
    group: Group,
    (from, to): (i64, i64),
) -> Vec<Share<'a>> {
    let mut rows = BTreeMap::<(usize, Option<&str>), Share<'a>>::new();
    for (machine, spending) in machines.into_iter().enumerate() {
        for spending in spending.iter().filter(|row| row.provider == provider) {
            let weight = spending.within(from, to);
            if weight == 0 {
                continue;
            }
            let key = match group {
                Group::Session => (0, Some(spending.key.as_str())),
                Group::Project => (0, spending.project.as_deref()),
                Group::Model => (0, spending.model.as_deref()),
                Group::Machine => (machine, None),
            };
            let row = rows.entry(key).or_insert_with(|| Share {
                weight: 0,
                parts: Vec::new(),
            });
            row.weight = row.weight.saturating_add(weight);
            row.parts.push(Part {
                machine,
                spending,
                weight,
            });
        }
    }
    let mut rows: Vec<_> = rows.into_values().collect();
    for row in &mut rows {
        row.parts.sort_by_key(|part| std::cmp::Reverse(part.weight));
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.weight));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(readings: &[(i64, u8, Option<i64>)]) -> History {
        History {
            limits: vec![Limit {
                provider: Provider::Claude,
                label: "Weekly".into(),
                readings: readings
                    .iter()
                    .map(|&(time, percent, resets)| Reading {
                        time,
                        percent,
                        resets,
                    })
                    .collect(),
            }],
            ..History::default()
        }
    }

    #[test]
    fn machines_share_one_line_without_jitter_and_keep_real_resets() {
        let end = Some(100_000);
        let desktop = history(&[(10, 40, end), (30, 41, end), (50, 10, end)]);
        let laptop = history(&[(20, 42, Some(100_030)), (60, 0, Some(700_000))]);
        let merged = merge([&desktop, &laptop]);
        assert_eq!(merged.len(), 1);
        let line: Vec<_> = merged[0]
            .readings
            .iter()
            .map(|reading| (reading.time, reading.percent))
            .collect();
        assert_eq!(line, [(10, 40), (20, 42), (30, 42), (50, 10), (60, 0)]);
    }

    #[test]
    fn rows_add_up_the_hours_that_start_in_the_range() {
        let spending =
            |key: &str, project: Option<&str>, model: &str, weights: [u64; 3]| Spending {
                provider: Provider::Codex,
                key: key.into(),
                title: None,
                project: project.map(str::to_owned),
                model: Some(model.into()),
                open: None,
                hours: weights
                    .into_iter()
                    .zip(0..)
                    .map(|(weight, hour)| (hour * HOUR, weight))
                    .collect(),
            };
        let desktop = [
            spending("a", Some("deck"), "small", [1, 2, 4]),
            spending("a", Some("deck"), "large", [0, 9, 0]),
            spending("b", None, "small", [0, 5, 0]),
        ];
        let laptop = [spending("c", Some("deck"), "small", [100, 1, 100])];
        let weights = |group, range| -> Vec<u64> {
            shares([&desktop[..], &laptop[..]], Provider::Codex, group, range)
                .iter()
                .map(|row| row.weight)
                .collect()
        };
        let hour = (HOUR, 2 * HOUR);
        assert_eq!(weights(Group::Session, hour), [11, 5, 1]);
        assert_eq!(weights(Group::Project, hour), [12, 5]);
        assert_eq!(weights(Group::Model, hour), [9, 8]);
        assert_eq!(weights(Group::Machine, hour), [16, 1]);
        assert_eq!(weights(Group::Machine, (0, i64::MAX)), [201, 21]);
        let rows = shares([&desktop[..]], Provider::Codex, Group::Session, hour);
        assert_eq!(rows[0].parts[0].spending.model.as_deref(), Some("large"));
        assert!(shares([&desktop[..]], Provider::Claude, Group::Session, hour).is_empty());
    }
}

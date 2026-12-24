//! Where the plan limits went. One background thread saves a reading of each
//! limit every few minutes, since no vendor keeps them, and the tokens of
//! every reply in the agents' transcripts. It has a database of its own:
//! the history index can be gigabytes, and it skips Claude's sub-agents.
mod price;
mod transcript;

use super::{Host, Workbench, archive, lock};
use anyhow::{Context as _, ensure};
use deck_protocol::{
    control::UsageLimit,
    live::Provider,
    quota::{DAY, HOUR, History, Limit, MAX_DAYS, Reading, Spending},
};
use rusqlite::{Connection, OptionalExtension as _, params};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read as _, Seek as _, SeekFrom},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};
use transcript::{Entry, Reply};

const CHUNK: u64 = 4 * 1024 * 1024;
/// A few days more than a viewer can ask for.
const KEEP: i64 = (MAX_DAYS as i64 + 7) * DAY;
/// At most one reading of a limit is kept in each of these.
const SLOT: i64 = 5 * 60;
/// Longer than the usage cache keeps a reading, so each sample is new.
const SAMPLE: Duration = Duration::from_mins(12);
const REST: Duration = Duration::from_mins(1);

pub(super) struct Quota {
    path: PathBuf,
    /// The agents' transcript folders, by agent.
    roots: Vec<(&'static str, PathBuf)>,
    /// Whether transcripts from before this start are still being read.
    importing: AtomicBool,
}

fn name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
    }
}

fn provider(name: &str) -> Provider {
    if name == "codex" {
        Provider::Codex
    } else {
        Provider::Claude
    }
}

/// A transcript that changed recently enough to matter.
struct Source {
    provider: Provider,
    path: PathBuf,
    size: u64,
    created: SystemTime,
}

impl Quota {
    /// `folder` is the history folder, which only the owner can read.
    pub(super) fn new(folder: &Path, roots: Vec<(&'static str, PathBuf)>) -> Self {
        Self {
            path: folder.join("quota.sqlite3"),
            roots,
            importing: AtomicBool::new(true),
        }
    }

    fn connect(&self) -> anyhow::Result<Connection> {
        let db = Connection::open(&self.path)?;
        db.busy_timeout(Duration::from_secs(2))?;
        // A reply's ID is its key: transcripts repeat replies, and a file
        // that was rewritten is read again from its start.
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS files(
                path TEXT PRIMARY KEY, position INTEGER NOT NULL, tail BLOB NOT NULL,
                skipping INTEGER NOT NULL
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS replies(
                id TEXT PRIMARY KEY, provider TEXT NOT NULL, session TEXT NOT NULL, model TEXT,
                time INTEGER NOT NULL, input INTEGER NOT NULL, written INTEGER NOT NULL,
                written_hour INTEGER NOT NULL, cached INTEGER NOT NULL, output INTEGER NOT NULL,
                fast INTEGER NOT NULL
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS reply_times ON replies(time);
            CREATE TABLE IF NOT EXISTS readings(
                provider TEXT NOT NULL, label TEXT NOT NULL, slot INTEGER NOT NULL,
                time INTEGER NOT NULL, percent INTEGER NOT NULL, resets INTEGER,
                PRIMARY KEY(provider,label,slot)
            ) WITHOUT ROWID;",
        )?;
        Ok(db)
    }

    /// Transcripts touched since `cutoff`, in the order they were started. A
    /// Claude fork starts with copies of its parent's replies under its own
    /// session's ID, so the parent has to be read first to keep them.
    fn scan(&self, cutoff: SystemTime) -> Vec<Source> {
        let mut sources = Vec::new();
        for (agent, root) in &self.roots {
            if !root.is_dir() {
                continue;
            }
            // Claude's sub-agents write in folders below their session's.
            for item in walkdir::WalkDir::new(root).max_depth(8) {
                let entry = match item {
                    Ok(entry) => entry,
                    Err(error) => {
                        tracing::debug!(%error, "scanning transcripts for quota use");
                        continue;
                    }
                };
                if !entry.file_type().is_file()
                    || entry
                        .path()
                        .extension()
                        .is_none_or(|extension| extension != "jsonl")
                {
                    continue;
                }
                // A transcript can be deleted during the walk.
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                let Ok(modified) = metadata.modified() else {
                    continue;
                };
                if modified >= cutoff {
                    sources.push(Source {
                        provider: provider(agent),
                        path: entry.into_path(),
                        size: metadata.len(),
                        // Some file systems do not keep it.
                        created: metadata.created().unwrap_or(modified),
                    });
                }
            }
        }
        sources.sort_by_key(|source| source.created);
        sources
    }

    /// Whether every source was read to its end before `deadline`.
    fn collect(&self, now: i64, deadline: Instant, failed: &mut BTreeSet<PathBuf>) -> bool {
        let seconds = u64::try_from(now - KEEP).unwrap_or(0);
        let sources = self.scan(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds));
        let mut db = match self.connect() {
            Ok(db) => db,
            Err(error) => {
                if failed.insert(self.path.clone()) {
                    tracing::error!("opening the quota history: {error:#}");
                }
                return true;
            }
        };
        for source in sources {
            loop {
                match import(&mut db, &source, now) {
                    Ok(false) => break,
                    Ok(true) => {}
                    Err(error) => {
                        // It is tried again, but the log needs it once.
                        if failed.insert(source.path.clone()) {
                            tracing::warn!(
                                file = %source.path.display(),
                                "reading quota use: {error:#}"
                            );
                        }
                        break;
                    }
                }
                if Instant::now() >= deadline {
                    return false;
                }
            }
        }
        true
    }

    fn record(
        &self,
        provider: Provider,
        time: i64,
        limits: impl IntoIterator<Item = UsageLimit>,
    ) -> anyhow::Result<()> {
        let mut db = self.connect()?;
        let transaction = db.transaction()?;
        for limit in limits {
            let reading = Reading {
                time,
                percent: limit.percent,
                resets: limit.resets,
            };
            keep(&transaction, provider, &limit.label, reading)?;
        }
        transaction.commit()?;
        Ok(())
    }

    fn prune(&self, now: i64) -> anyhow::Result<()> {
        let db = self.connect()?;
        db.execute("DELETE FROM replies WHERE time<?1", [now - KEEP])?;
        db.execute("DELETE FROM readings WHERE time<?1", [now - KEEP])?;
        Ok(())
    }

    fn limits(&self, from: i64) -> anyhow::Result<Vec<Limit>> {
        let db = self.connect()?;
        let mut statement = db.prepare(
            "SELECT provider,label,time,percent,resets FROM readings WHERE time>=?1
            ORDER BY provider,label,time",
        )?;
        let mut rows = statement.query([from])?;
        let mut limits: Vec<Limit> = Vec::new();
        while let Some(row) = rows.next()? {
            let provider = provider(&row.get::<_, String>(0)?);
            let label: String = row.get(1)?;
            let reading = Reading {
                time: row.get(2)?,
                percent: row.get(3)?,
                resets: row.get(4)?,
            };
            match limits.last_mut() {
                Some(limit) if limit.provider == provider && limit.label == label => {
                    limit.readings.push(reading);
                }
                _ => limits.push(Limit {
                    provider,
                    label,
                    readings: vec![reading],
                }),
            }
        }
        Ok(limits)
    }

    /// Titles, projects and tabs are left for the caller to fill in.
    fn spending(&self, from: i64) -> anyhow::Result<Vec<Spending>> {
        let db = self.connect()?;
        // The size of a prompt sets some models' prices, so it cannot be
        // told from a sum.
        let mut statement = db.prepare(
            "SELECT provider,session,model,time/3600*3600 AS hour,fast,
            input+written+written_hour+cached>?2 AS long,
            sum(input),sum(written),sum(written_hour),sum(cached),sum(output)
            FROM replies WHERE time>=?1 GROUP BY provider,session,model,hour,fast,long",
        )?;
        let mut rows = statement.query(params![from, price::LONG_PROMPT])?;
        let mut spending =
            BTreeMap::<(String, Option<String>), (Provider, BTreeMap<i64, u64>)>::new();
        while let Some(row) = rows.next()? {
            let provider = provider(&row.get::<_, String>(0)?);
            let model: Option<String> = row.get(2)?;
            let tokens = transcript::Tokens {
                input: row.get(6)?,
                written: row.get(7)?,
                written_hour: row.get(8)?,
                cached: row.get(9)?,
                output: row.get(10)?,
            };
            let weight =
                price::weight(provider, model.as_deref(), tokens, row.get(4)?, row.get(5)?);
            let hours = &mut spending
                .entry((row.get(1)?, model))
                .or_insert_with(|| (provider, BTreeMap::new()))
                .1;
            let sum = hours.entry(row.get(3)?).or_default();
            *sum = sum.saturating_add(weight);
        }
        Ok(spending
            .into_iter()
            .map(|((key, model), (provider, hours))| Spending {
                provider,
                key,
                title: None,
                project: None,
                model,
                open: None,
                hours: hours.into_iter().collect(),
            })
            .collect())
    }
}

/// The latest reading in a slot wins, whichever order they are found in.
fn keep(db: &Connection, provider: Provider, label: &str, reading: Reading) -> anyhow::Result<()> {
    db.prepare_cached(
        "INSERT INTO readings(provider,label,slot,time,percent,resets) VALUES(?1,?2,?3,?4,?5,?6)
        ON CONFLICT DO UPDATE SET time=excluded.time,percent=excluded.percent,resets=excluded.resets
        WHERE excluded.time>time",
    )?
    .execute(params![
        name(provider),
        label,
        reading.time.div_euclid(SLOT),
        reading.time,
        reading.percent,
        reading.resets
    ])?;
    Ok(())
}

fn tail(file: &mut std::fs::File, position: u64) -> anyhow::Result<Vec<u8>> {
    let start = position.saturating_sub(256);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; usize::try_from(position - start)?];
    file.read_exact(&mut bytes)?;
    Ok(blake3::hash(&bytes).as_bytes().to_vec())
}

/// Reads one chunk of a transcript, and returns whether more is left. The
/// position and what was found before it are saved together, so a host that
/// stops here continues where it was.
fn import(db: &mut Connection, source: &Source, now: i64) -> anyhow::Result<bool> {
    let name = source.path.to_str().context("invalid transcript path")?;
    let saved = db
        .prepare_cached("SELECT position,tail,skipping FROM files WHERE path=?1")?
        .query_row([name], |row| {
            Ok((
                row.get::<_, u64>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })
        .optional()?;
    let (mut position, hash, mut skipping) = saved.unwrap_or_default();
    if position == source.size {
        return Ok(false);
    }
    let mut file = std::fs::File::open(&source.path)?;
    if position > 0 && (position > source.size || tail(&mut file, position)? != hash) {
        // The CLI rewrote its file.
        position = 0;
        skipping = false;
    }
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(position))?;
    (&mut file)
        .take((source.size - position).min(CHUNK))
        .read_to_end(&mut bytes)?;
    let end = bytes.iter().rposition(|byte| *byte == b'\n');
    let mut parser = transcript::Parser::new(source.provider, &source.path);
    let mut entries = Vec::new();
    let consumed = if let Some(end) = end {
        for line in bytes[..=end].split(|byte| *byte == b'\n') {
            // The rest of a line that did not fit in the chunk before.
            if !std::mem::take(&mut skipping) {
                entries.extend(parser.line(line));
            }
        }
        end + 1
    } else if u64::try_from(bytes.len())? == CHUNK {
        // An image or a giant tool result, never a reply's token count.
        skipping = true;
        bytes.len()
    } else {
        // The agent is still writing this line.
        return Ok(false);
    };
    let next = position + u64::try_from(consumed)?;
    let checksum = tail(&mut file, next)?;
    let kept = now - KEEP..now + DAY;
    let transaction = db.transaction()?;
    for entry in entries {
        match entry {
            Entry::Reply(reply) if kept.contains(&reply.time) => {
                insert(&transaction, source.provider, &reply)?;
            }
            Entry::Limit(label, reading) if kept.contains(&reading.time) => {
                keep(&transaction, source.provider, &label, reading)?;
            }
            _ => {}
        }
    }
    transaction
        .prepare_cached(
            "INSERT OR REPLACE INTO files(path,position,tail,skipping) VALUES(?1,?2,?3,?4)",
        )?
        .execute(params![name, next, checksum, skipping])?;
    transaction.commit()?;
    Ok(next < source.size)
}

fn insert(db: &Connection, provider: Provider, reply: &Reply) -> anyhow::Result<()> {
    let tokens = reply.tokens;
    db.prepare_cached(
        "INSERT OR IGNORE INTO replies(id,provider,session,model,time,input,written,written_hour,cached,output,fast)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
    )?
    .execute(params![
        reply.id,
        name(provider),
        format!("{}:{}", name(provider), reply.session),
        reply.model,
        reply.time,
        tokens.input,
        tokens.written,
        tokens.written_hour,
        tokens.cached,
        tokens.output,
        reply.fast
    ])?;
    Ok(())
}

impl Workbench {
    /// Asks the CLIs that are used on this machine.
    fn sample_quota(&self, errors: &mut BTreeMap<&'static str, String>) {
        for (agent, root) in &self.quota.roots {
            if !root.is_dir() {
                continue;
            }
            let provider = provider(agent);
            let result = self.usage.read(provider).and_then(|_| {
                // None while a viewer's query is running. The next sample
                // is soon enough.
                let Some((time, limits)) = self.usage.latest(provider) else {
                    return Ok(());
                };
                self.quota.record(provider, time, limits)
            });
            match result {
                Ok(()) => {
                    errors.remove(agent);
                }
                Err(error) => {
                    // A signed-out CLI fails every time.
                    let error = format!("{error:#}");
                    if errors.get(agent) != Some(&error) {
                        tracing::warn!(agent, "reading plan usage for its history: {error}");
                        errors.insert(agent, error);
                    }
                }
            }
        }
    }
}

pub(super) fn start(host: &std::sync::Arc<Host>) -> anyhow::Result<()> {
    if host.work.quota.roots.is_empty() {
        host.work.quota.importing.store(false, Ordering::Relaxed);
        return Ok(());
    }
    let host = std::sync::Arc::downgrade(host);
    std::thread::Builder::new()
        .name("quota-history".into())
        .spawn(move || {
            let mut sampled: Option<Instant> = None;
            let mut failed = BTreeSet::new();
            let mut errors = BTreeMap::new();
            loop {
                let Some(host) = host.upgrade() else { return };
                let quota = &host.work.quota;
                let now = jiff::Timestamp::now().as_second();
                // Readings cannot be recovered later. Transcripts can wait.
                if sampled.is_none_or(|time| time.elapsed() >= SAMPLE) {
                    sampled = Some(Instant::now());
                    // The owner's host already asks, and an isolated one
                    // must not start CLIs that nobody asked it for.
                    if !archive::isolated() {
                        host.work.sample_quota(&mut errors);
                    }
                    if let Err(error) = quota.prune(now) {
                        tracing::warn!("pruning the quota history: {error:#}");
                    }
                }
                let done = quota.collect(now, Instant::now() + Duration::from_secs(5), &mut failed);
                if done {
                    quota.importing.store(false, Ordering::Relaxed);
                }
                drop(host);
                if done {
                    std::thread::sleep(REST);
                }
            }
        })?;
    Ok(())
}

impl Host {
    pub(super) fn quota_history(&self, days: u8) -> anyhow::Result<History> {
        ensure!(
            (1..=MAX_DAYS).contains(&days),
            "quota history covers 1 to {MAX_DAYS} days"
        );
        let quota = &self.work.quota;
        let now = jiff::Timestamp::now().as_second();
        let from = (now - i64::from(days) * DAY).div_euclid(HOUR) * HOUR;
        let mut spending = quota.spending(from)?;
        let open: BTreeMap<_, _> = self
            .lock_saved()
            .surfaces
            .iter()
            .filter_map(|record| Some((archive::native(record)?.1, record.id)))
            .collect();
        let registry = lock(&self.work.registry).clone();
        let archive = self.work.archive.connect()?;
        for row in &mut spending {
            if let Some((title, directory)) = archive::label(&archive, &row.key)? {
                row.title = title;
                row.project =
                    directory.and_then(|path| Some(registry.project_in(&path)?.name.clone()));
            }
            row.open = open.get(&row.key).copied();
        }
        Ok(History {
            importing: quota.importing.load(Ordering::Relaxed),
            limits: quota.limits(from)?,
            spending,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    const NOW: i64 = 1_798_000_000;
    const PARENT: &str = "11111111-1111-4111-8111-111111111111";

    struct Fixture {
        folder: tempfile::TempDir,
        quota: Quota,
    }

    impl Fixture {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let quota = Quota::new(
                folder.path(),
                vec![
                    ("claude", folder.path().join("claude")),
                    ("codex", folder.path().join("codex")),
                ],
            );
            Self { folder, quota }
        }

        fn append(&self, path: &str, text: &str) {
            let path = self.folder.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            file.write_all(text.as_bytes()).unwrap();
        }

        fn collect(&self) {
            let mut failed = BTreeSet::new();
            let deadline = Instant::now() + Duration::from_secs(10);
            assert!(self.quota.collect(NOW, deadline, &mut failed));
            assert_eq!(failed, BTreeSet::new());
        }

        /// Each conversation's weight, by key and model.
        fn weights(&self) -> Vec<(String, u64)> {
            self.quota
                .spending(0)
                .unwrap()
                .iter()
                .map(|row| (row.key.clone(), row.within(0, i64::MAX)))
                .collect()
        }
    }

    fn stamp(time: i64) -> String {
        jiff::Timestamp::from_second(time).unwrap().to_string()
    }

    fn claude(id: &str, time: i64, output: u64) -> String {
        claude_in(PARENT, id, time, output)
    }

    fn claude_in(session: &str, id: &str, time: i64, output: u64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{}","sessionId":"{session}","message":{{"id":"{id}","model":"claude-opus-5-6","usage":{{"input_tokens":0,"output_tokens":{output}}}}}}}"#,
            stamp(time)
        ) + "\n"
    }

    fn limit_line(percent: u8) -> String {
        format!(
            r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":{percent}.0,"window_minutes":10080,"resets_at":{}}}}}}}}}"#,
            stamp(NOW - 60),
            NOW + DAY
        ) + "\n"
    }

    fn codex(thread: &str, session: &str, id: &str, output: u64, percent: u8) -> String {
        let time = stamp(NOW - 60);
        format!(
            r#"{{"timestamp":"{time}","type":"token_usage_record","payload":{{"thread_id":"{thread}","session_id":"{session}","response_id":"{id}","model":"gpt-6.3-astra","usage":{{"input_tokens":0,"output_tokens":{output}}}}}}}
{{"timestamp":"{time}","type":"response_item","payload":{{"type":"function_call_output"}}}}
"#
        ) + &limit_line(percent)
    }

    #[test]
    fn a_reply_counts_once_and_a_sub_agent_toward_its_session() {
        let fixture = Fixture::new();
        let main = format!("claude/project/{PARENT}.jsonl");
        fixture.append(&main, &claude("a", NOW - 100, 1000));
        fixture.append(&main, &claude("a", NOW - 100, 1000));
        fixture.append(&main, &claude("old", NOW - KEEP - 1, 1000));
        fixture.append(
            &format!("claude/project/{PARENT}/subagents/workflows/x/agent-1.jsonl"),
            &claude("b", NOW - 50, 500),
        );
        fixture.collect();
        // Output of this model costs $20 per million tokens.
        let key = format!("claude:{PARENT}");
        assert_eq!(fixture.weights(), [(key.clone(), 1500 * 20_000)]);

        // A line still being written waits until it is whole.
        let next = claude("c", NOW - 10, 100);
        let (start, end) = next.split_at(40);
        fixture.append(&main, start);
        fixture.collect();
        fixture.append(&main, end);
        fixture.collect();
        assert_eq!(fixture.weights(), [(key.clone(), 1600 * 20_000)]);

        // A rewritten file is read again without counting anything twice.
        let path = fixture.folder.path().join(&main);
        std::fs::write(
            &path,
            claude("d", NOW - 5, 100) + &claude("a", NOW - 100, 1000),
        )
        .unwrap();
        fixture.collect();
        assert_eq!(fixture.weights(), [(key, 1700 * 20_000)]);
    }

    #[test]
    fn a_claude_fork_leaves_its_parents_replies_to_the_parent() {
        let fixture = Fixture::new();
        let fork = "22222222-2222-4222-8222-222222222222";
        fixture.append(
            &format!("claude/project/{PARENT}.jsonl"),
            &claude("a", NOW - 100, 1000),
        );
        // Longer than the steps in which file systems keep times.
        std::thread::sleep(Duration::from_millis(20));
        fixture.append(
            &format!("claude/project/{fork}.jsonl"),
            &(claude_in(fork, "a", NOW - 100, 1000) + &claude_in(fork, "b", NOW - 50, 100)),
        );
        fixture.collect();
        assert_eq!(
            fixture.weights(),
            [
                (format!("claude:{PARENT}"), 1000 * 20_000),
                (format!("claude:{fork}"), 100 * 20_000)
            ]
        );
    }

    #[test]
    fn a_line_longer_than_a_chunk_hides_only_itself() {
        let fixture = Fixture::new();
        let main = format!("claude/project/{PARENT}.jsonl");
        let long = "x".repeat(usize::try_from(CHUNK).unwrap() * 2 + 10) + "\n";
        fixture.append(&main, &claude("a", NOW - 100, 1000));
        fixture.append(&main, &long);
        fixture.append(&main, &claude("b", NOW - 100, 1000));
        fixture.collect();
        assert_eq!(fixture.weights()[0].1, 2000 * 20_000);
    }

    #[test]
    fn a_codex_fork_leaves_its_parents_replies_and_readings_to_the_parent() {
        let fixture = Fixture::new();
        let parent = "22222222-2222-4222-8222-222222222222";
        let fork = "33333333-3333-4333-8333-333333333333";
        let child = "44444444-4444-4444-8444-444444444444";
        let file = |id: &str| format!("codex/2026/12/20/rollout-2026-12-20T00-00-00-{id}.jsonl");
        fixture.append(
            &file(fork),
            // A sub-agent's fork has the limits without the replies.
            &(limit_line(11)
                + &codex(parent, parent, "copy", 1000, 12)
                + &codex(fork, fork, "own", 100, 40)),
        );
        // A sub-agent's thread belongs to the session that started it.
        fixture.append(&file(child), &codex(child, fork, "child", 10, 40));
        fixture.collect();
        assert_eq!(fixture.weights(), [(format!("codex:{fork}"), 110 * 40_000)]);
        let limits = fixture.quota.limits(0).unwrap();
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].label, "Weekly");
        let percents: Vec<_> = limits[0].readings.iter().map(|r| r.percent).collect();
        assert_eq!(percents, [40]);
    }

    #[test]
    fn one_reading_is_kept_for_each_slot_until_it_is_too_old() {
        let fixture = Fixture::new();
        let limit = |percent| {
            [UsageLimit {
                label: "Weekly".into(),
                percent,
                resets: None,
            }]
        };
        let start = NOW.div_euclid(SLOT) * SLOT;
        for (time, percent) in [(start + 20, 3), (start + 10, 2), (start + SLOT, 4)] {
            fixture
                .quota
                .record(Provider::Claude, time, limit(percent))
                .unwrap();
        }
        let percents = || -> Vec<u8> {
            let limits = fixture.quota.limits(0).unwrap();
            limits
                .iter()
                .flat_map(|limit| &limit.readings)
                .map(|reading| reading.percent)
                .collect()
        };
        assert_eq!(percents(), [3, 4]);
        fixture.quota.prune(start + SLOT + KEEP).unwrap();
        assert_eq!(percents(), [4]);
    }
}

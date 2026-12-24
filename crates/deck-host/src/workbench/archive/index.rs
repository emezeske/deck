//! One background writer. A commit advances both the raw backup and the
//! searchable text. A killed process can continue at that byte on restart.
use super::{Archive, transcript::Batch};
use anyhow::{Context as _, ensure};
use rusqlite::{Connection, OptionalExtension as _, params};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, UNIX_EPOCH};

const CHUNK: usize = 4 * 1024 * 1024;

pub(super) fn schema(database: &Connection) -> anyhow::Result<()> {
    database.execute_batch("
    PRAGMA journal_mode=WAL;
    CREATE TABLE IF NOT EXISTS sessions(
        key TEXT PRIMARY KEY, agent TEXT NOT NULL, directory TEXT, title TEXT, first_prompt TEXT,
        name TEXT, tab INTEGER UNIQUE, updated INTEGER NOT NULL DEFAULT 0, closed INTEGER,
        parent TEXT, path TEXT, modified INTEGER, position INTEGER DEFAULT 0, revision INTEGER DEFAULT 0,
        tail BLOB, skipping INTEGER DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS recent ON sessions(updated DESC);
    CREATE INDEX IF NOT EXISTS branches ON sessions(parent);
    CREATE TABLE IF NOT EXISTS original(
        key TEXT, revision INTEGER, position INTEGER, compressed BLOB NOT NULL,
        PRIMARY KEY(key,revision,position)
    );
    CREATE TABLE IF NOT EXISTS messages(
        id INTEGER PRIMARY KEY, key TEXT NOT NULL, role TEXT NOT NULL, body TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS conversation ON messages(key,id);
    CREATE VIRTUAL TABLE IF NOT EXISTS words USING fts5(body,content='messages',content_rowid='id');
    CREATE TRIGGER IF NOT EXISTS insert_words AFTER INSERT ON messages BEGIN
        INSERT INTO words(rowid,body) VALUES(new.id,new.body);
    END;")?;
    Ok(())
}

struct Source {
    agent: &'static str,
    id: String,
    path: PathBuf,
    size: u64,
    modified: i64,
}
impl Source {
    fn read(agent: &'static str, path: &Path) -> Option<Self> {
        let name = path.file_stem()?.to_str()?;
        let id = if agent == "codex" {
            name.strip_prefix("rollout-")?;
            name.get(name.len().checked_sub(36)?..)?
        } else {
            name
        };
        if uuid::Uuid::parse_str(id).ok()?.to_string() != id || path.extension()? != "jsonl" {
            return None;
        }
        let metadata = path.symlink_metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        let modified = i64::try_from(
            metadata
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_nanos(),
        )
        .ok()?;
        Some(Self {
            agent,
            id: id.into(),
            path: path.to_owned(),
            size: metadata.len(),
            modified,
        })
    }
}

/// Whether this host runs beside the owner's, as a dev instance or a test's
/// does.
pub(in crate::workbench) fn isolated() -> bool {
    std::env::var_os("DECK_STATE_DIR").is_some()
}

pub(in crate::workbench) fn roots() -> Vec<(&'static str, PathBuf)> {
    // Isolated hosts never borrow the owner's history. Tests supply private homes.
    let isolated = isolated();
    let mut roots = Vec::new();
    if (!isolated || std::env::var_os("CLAUDE_CONFIG_DIR").is_some())
        && let Some(root) = crate::agents::claude_projects()
    {
        roots.push(("claude", root));
    }
    if (!isolated || std::env::var_os("CODEX_HOME").is_some())
        && let Some(root) = crate::agents::codex_sessions_dir()
    {
        roots.push(("codex", root));
    }
    roots
}

fn scan(roots: &[(&'static str, PathBuf)], errors: &mut usize) -> Vec<Source> {
    let mut sources = Vec::new();
    for (agent, root) in roots {
        if !root.is_dir() {
            continue;
        }
        let depth = if *agent == "claude" { 2 } else { 4 };
        for item in walkdir::WalkDir::new(root).max_depth(depth) {
            match item {
                Ok(entry) => {
                    if entry.file_type().is_file()
                        && let Some(source) = Source::read(agent, entry.path())
                    {
                        sources.push(source);
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "scanning agent history");
                    *errors += 1;
                }
            }
        }
    }
    // The CLI identifies a conversation by id alone. Alternating between
    // two copies on each pass would archive another revision every five
    // seconds, even when neither file has changed.
    sources.sort_unstable_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    let mut seen = std::collections::BTreeSet::new();
    sources.retain(|item| seen.insert((item.agent, item.id.clone())));
    sources
}

/// Finds a transcript by ID under one agent's root, without the index.
pub(super) fn locate_in(
    roots: &[(&'static str, PathBuf)],
    agent: &str,
    id: &str,
) -> Option<PathBuf> {
    let root = roots.iter().find(|(name, _)| *name == agent)?;
    scan(std::slice::from_ref(root), &mut 0)
        .into_iter()
        .find(|item| item.id == id)
        .map(|item| item.path)
}

impl Archive {
    // An agent can close or fork just after writing its first line, before
    // the indexer has seen the file. Only search the native history roots.
    pub(super) fn locate(&self, agent: &str, id: &str) -> Option<PathBuf> {
        locate_in(&self.roots, agent, id)
    }

    pub(crate) fn start(&self, host: std::sync::Weak<crate::Host>) -> anyhow::Result<()> {
        let archive = self.clone();
        let mut names = CodexNames::default();
        std::thread::Builder::new()
            .name("agent-history".into())
            .spawn(move || loop {
                let started = std::time::Instant::now();
                let mut errors = 0;
                let mut pending = scan(&archive.roots, &mut errors);
                match archive.connect() {
                    Ok(mut db) => {
                        if let Err(error) = backfill_subagent_titles(&mut db) {
                            errors += 1;
                            tracing::warn!(%error, "titling archived Codex sub-agents");
                        }
                        // Give every file a turn before going back for more.
                        // Rescan between rounds to pick up live conversations.
                        loop {
                            pending.retain(|source| match import(&mut db, source, &archive) {
                                Ok(more) => more,
                                Err(error) => {
                                    errors += 1;
                                    tracing::warn!(%error, file=%source.path.display(), "importing transcript");
                                    false
                                }
                            });
                            if pending.is_empty() || started.elapsed() >= Duration::from_secs(5) {
                                break;
                            }
                        }
                        let Some(host) = host.upgrade() else { return };
                        if let Err(error) = names.refresh(&archive.roots) {
                            tracing::warn!(%error, "reading Codex thread names");
                        }
                        if let Err(error) = refresh_titles(&host, &db, &names) {
                            errors += 1;
                            tracing::warn!(%error, "updating agent titles");
                        }
                    }
                    Err(error) => {
                        errors += 1;
                        tracing::error!(%error, "opening agent history");
                    }
                }
                archive.progress.errors.store(errors, Ordering::Relaxed);
                archive.progress.busy.store(!pending.is_empty(), Ordering::Relaxed);
                if pending.is_empty() || errors > 0 {
                    std::thread::sleep(Duration::from_secs(5));
                }
            })?;
        Ok(())
    }
}

#[derive(Default)]
struct CodexNames {
    stamp: Option<(u64, std::time::SystemTime)>,
    titles: std::collections::HashMap<String, String>,
}

impl CodexNames {
    fn refresh(&mut self, roots: &[(&str, PathBuf)]) -> anyhow::Result<()> {
        let Some(home) = roots
            .iter()
            .find(|(agent, _)| *agent == "codex")
            .and_then(|(_, root)| root.parent())
        else {
            return Ok(());
        };
        let path = home.join("session_index.jsonl");
        if !path.try_exists()? {
            *self = Self::default();
            return Ok(());
        }
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() {
            return Ok(());
        }
        let stamp = (metadata.len(), metadata.modified()?);
        if self.stamp == Some(stamp) {
            return Ok(());
        }
        // The index is append-only. Bound the scan and let the last name win.
        let mut file = std::fs::File::open(path)?;
        file.seek(SeekFrom::Start(stamp.0.saturating_sub(CHUNK as u64)))?;
        let mut bytes = Vec::new();
        file.take(CHUNK as u64).read_to_end(&mut bytes)?;
        self.titles.clear();
        for line in bytes.split(|byte| *byte == b'\n') {
            if let Ok(row) = serde_json::from_slice::<serde_json::Value>(line)
                && let Some(id) = row["id"].as_str()
                && uuid::Uuid::parse_str(id).is_ok()
                && let Some(name) = row["thread_name"].as_str()
            {
                self.titles
                    .insert(format!("codex:{id}"), super::transcript::short(name));
            }
        }
        self.stamp = Some(stamp);
        Ok(())
    }
}

fn prompt_label(prompt: String) -> String {
    let Some((end, _)) = prompt.char_indices().nth(36) else {
        return prompt;
    };
    let prefix = &prompt[..end];
    let words = prefix
        .rsplit_once(' ')
        .map(|(words, _)| words)
        .filter(|words| words.chars().count() >= 20)
        .unwrap_or(prefix);
    format!("{words}…")
}

fn refresh_titles(host: &crate::Host, db: &Connection, names: &CodexNames) -> anyhow::Result<()> {
    // Do not wait on SQLite under a surface lock. A restart or fork can
    // change a tab's conversation while its topic is being looked up.
    let tabs: Vec<_> = host
        .lock_saved()
        .surfaces
        .iter()
        .filter(|record| record.kind.native() && record.agent_session.is_some())
        .filter_map(|record| Some((record.id, super::native(record)?.1)))
        .collect();
    let mut lookup = db.prepare("SELECT title,first_prompt FROM sessions WHERE key=?1")?;
    for (id, key) in tabs {
        let Some((mut title, prompt)) = lookup
            .query_row([&key], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })
            .optional()?
        else {
            continue;
        };
        if let Some(name) = names.titles.get(&key)
            && title.as_ref() != Some(name)
        {
            db.execute(
                "UPDATE sessions SET title=?2 WHERE key=?1",
                params![key, name],
            )?;
            title = Some(name.clone());
        }
        let Some(topic) = title
            .filter(|value| !value.is_empty())
            .or_else(|| prompt.map(prompt_label))
        else {
            continue;
        };
        let mut saved = host.lock_saved();
        if let Some(record) = saved.surfaces.iter_mut().find(|record| record.id == id)
            && super::native(record).is_some_and(|(_, current)| current == key)
            && record.title != topic
        {
            record.title = topic;
            if record.custom_title.is_none() {
                let _sent = host
                    .events
                    .send(crate::surface::SurfaceEvent::Changed(id))
                    .is_ok();
            }
        }
    }
    Ok(())
}

/// Titles Codex sub-agents indexed before their rollout header was read for
/// one. The indexer never rereads consumed bytes, so their header is read
/// from the archived first chunk. Runs once per database: SQLite's
/// `user_version` marks it done, and older hosts ignore it.
fn backfill_subagent_titles(db: &mut Connection) -> anyhow::Result<()> {
    const DONE: i64 = 1;
    // A header with base instructions is tens of KiB; this bounds the read
    // without cutting any real one short.
    const HEADER_LIMIT: u64 = 1024 * 1024;
    let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version >= DONE {
        return Ok(());
    }
    let keys = db
        .prepare(
            "SELECT key FROM sessions WHERE agent='codex' AND coalesce(title,'')=''
            AND coalesce(first_prompt,'')=''",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    // Read and decode outside the write transaction, so a tab closing on
    // another thread never waits behind decompression.
    let mut titles = Vec::new();
    for key in keys {
        let Some(id) = key.strip_prefix("codex:") else {
            continue;
        };
        let Some(compressed) = db
            .query_row(
                "SELECT compressed FROM original WHERE key=?1 AND position=0 ORDER BY revision LIMIT 1",
                [&key],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?
        else {
            continue;
        };
        let mut header = Vec::new();
        let read = zstd::stream::read::Decoder::new(compressed.as_slice())
            .map(|decoder| std::io::BufReader::new(decoder.take(HEADER_LIMIT)))
            .and_then(|mut reader| {
                use std::io::BufRead as _;
                reader.read_until(b'\n', &mut header)
            });
        // One damaged archive must not keep every other title from landing.
        if let Err(error) = read {
            tracing::warn!(%error, key, "reading an archived Codex header");
            continue;
        }
        let mut batch = Batch::default();
        batch.record("codex", id, &header);
        if let Some(title) = batch.title {
            titles.push((key, title));
        }
    }
    let transaction = db.transaction()?;
    let mut titled = 0;
    for (key, title) in titles {
        // A title the indexer or Codex supplied meanwhile wins.
        titled += transaction.execute(
            "UPDATE sessions SET title=?2 WHERE key=?1 AND coalesce(title,'')=''",
            params![key, title],
        )?;
    }
    transaction.pragma_update(None, "user_version", DONE)?;
    transaction.commit()?;
    if titled > 0 {
        tracing::info!(titled, "titled archived Codex sub-agents");
    }
    Ok(())
}

fn tail(file: &mut std::fs::File, position: u64) -> anyhow::Result<Vec<u8>> {
    let start = position.saturating_sub(256);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; usize::try_from(position - start)?];
    file.read_exact(&mut bytes)?;
    Ok(blake3::hash(&bytes).as_bytes().to_vec())
}

fn import(db: &mut Connection, source: &Source, archive: &Archive) -> anyhow::Result<bool> {
    let Source {
        agent,
        id,
        path,
        size,
        modified,
    } = source;
    let key = format!("{agent}:{id}");
    let filename = path.to_str().context("invalid transcript path")?;
    let previous = db.query_row(
        "SELECT position,modified,tail,skipping,revision,path FROM sessions WHERE key=?1 AND modified IS NOT NULL",
        [&key],
        |row| Ok((row.get::<_,u64>(0)?,row.get::<_,i64>(1)?,row.get::<_,Vec<u8>>(2)?,
            row.get::<_,bool>(3)?,row.get::<_,u64>(4)?,row.get::<_,String>(5)?)),
    ).optional()?;
    if previous
        .as_ref()
        .is_some_and(|(pos, time, .., name)| pos == size && time == modified && name == filename)
    {
        return Ok(false);
    }
    let mut file = std::fs::File::open(path)?;
    let (mut position, _, hash, mut skipping, mut revision, _) = previous.unwrap_or_default();
    if position > 0 && (position > *size || tail(&mut file, position)? != hash) {
        // A CLI rewrote its file. Keep older bytes and indexed history.
        revision = revision.checked_add(1).context("too many versions")?;
        position = 0;
        skipping = false;
    }
    if position == *size && position > 0 {
        db.execute(
            "UPDATE sessions SET modified=?2,path=?3 WHERE key=?1",
            params![key, modified, filename],
        )?;
        return Ok(false);
    }
    if *size - position > u64::try_from(CHUNK)? {
        archive.progress.busy.store(true, Ordering::Relaxed);
    }
    for _ in 0..2 {
        if position >= *size {
            break;
        }
        file.seek(SeekFrom::Start(position))?;
        let mut bytes = vec![0; usize::try_from((*size - position).min(u64::try_from(CHUNK)?))?];
        file.read_exact(&mut bytes)?;
        let mut batch = Batch::default();
        let mut consumed = 0;
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            let complete = line.ends_with(b"\n");
            if !complete && consumed != 0 {
                break;
            }
            if !complete
                && line.len() < CHUNK
                && !skipping
                && serde_json::from_slice::<serde_json::Value>(line).is_err()
            {
                // The agent is still writing this line.
                return Ok(false);
            }
            if complete || line.len() < CHUNK {
                if !skipping {
                    batch.record(agent, id, line);
                }
                skipping = false;
            } else {
                // Preserve oversized records in full, without allocating an
                // unbounded JSON tree for an image or a giant tool result.
                skipping = true;
            }
            consumed += line.len();
        }
        ensure!(consumed != 0, "transcript reader stalled");
        let next = position + u64::try_from(consumed)?;
        let checksum = tail(&mut file, next)?;
        let compressed = zstd::bulk::compress(&bytes[..consumed], 1)?;
        let transaction = db.transaction()?;
        transaction.execute(
            "INSERT INTO sessions(key,agent) VALUES(?1,?2) ON CONFLICT DO NOTHING",
            params![key, agent],
        )?;
        transaction.execute("UPDATE sessions SET path=?2,modified=?3,position=?4,tail=?5,skipping=?6,revision=?7,
            updated=max(updated,?3/1000000000),directory=coalesce(directory,?8),title=coalesce(?9,title),
            first_prompt=coalesce(first_prompt,?10),parent=coalesce(parent,?11) WHERE key=?1",
            params![key,filename,modified,next,checksum,skipping,revision,batch.directory,batch.title,batch.first,batch.parent])?;
        transaction.execute(
            "INSERT INTO original VALUES(?1,?2,?3,?4)",
            params![key, revision, position, compressed],
        )?;
        {
            let mut insert = transaction
                .prepare_cached("INSERT INTO messages(key,role,body) VALUES(?1,?2,?3)")?;
            for (role, body) in batch.messages {
                insert.execute(params![key, role, body])?;
            }
        }
        transaction.commit()?;
        position = next;
    }
    Ok(position < *size)
}

#[cfg(test)]
mod tests {
    use super::super::{Active, Query, projects::Registry, read};
    use super::*;
    use std::io::Write as _;

    #[test]
    fn archived_codex_subagents_are_titled_once() {
        let root = tempfile::tempdir().unwrap();
        let archive = Archive::load(root.path()).unwrap();
        let mut db = archive.connect().unwrap();
        let subagent = "01a28faa-04cf-7440-82b4-ffbaeef225f1";
        let user = "01a28f62-5926-7ff2-8283-68ebbcebf41f";
        let named = "01a28f4a-1b1d-78a3-9573-e0a7beaebd9f";
        let spawned = serde_json::json!({"subagent": {"thread_spawn": {
            "agent_path": "/root/cpu_review", "agent_nickname": "Arendt"
        }}});
        for (id, source, title) in [
            (subagent, spawned.clone(), None),
            (user, serde_json::json!("vscode"), None),
            (named, spawned, Some("Renamed")),
        ] {
            let header = serde_json::json!({"type": "session_meta", "payload": {
                "id": id, "source": source, "base_instructions": "x".repeat(70_000)
            }});
            let mut bytes = serde_json::to_vec(&header).unwrap();
            bytes.extend_from_slice(b"\n{\"type\":\"event_msg\"}\n");
            let key = format!("codex:{id}");
            db.execute(
                "INSERT INTO sessions(key,agent,title) VALUES(?1,'codex',?2)",
                params![key, title],
            )
            .unwrap();
            db.execute(
                "INSERT INTO original VALUES(?1,0,0,?2)",
                params![key, zstd::bulk::compress(&bytes, 1).unwrap()],
            )
            .unwrap();
        }
        backfill_subagent_titles(&mut db).unwrap();
        let title = |db: &Connection, id: &str| -> Option<String> {
            db.query_row(
                "SELECT title FROM sessions WHERE key=?1",
                [format!("codex:{id}")],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(
            title(&db, subagent).as_deref(),
            Some("Sub-agent cpu review (Arendt)")
        );
        assert_eq!(title(&db, user), None);
        assert_eq!(title(&db, named).as_deref(), Some("Renamed"));
        // Marked done: a later run leaves a cleared title alone.
        db.execute("UPDATE sessions SET title=NULL", []).unwrap();
        backfill_subagent_titles(&mut db).unwrap();
        assert_eq!(title(&db, subagent), None);
    }

    #[test]
    fn search_reads_transcript_paths_only_for_candidates_that_need_them() {
        use deck_protocol::archive::{Filter, PAGE};
        let root = tempfile::tempdir().unwrap();
        let archive = Archive::load(root.path()).unwrap();
        let db = archive.connect().unwrap();
        // Reading the path column of an unrelated row would fail conversion.
        db.execute_batch(
            "INSERT INTO sessions(key,agent,path,updated) VALUES
            ('skip','codex',X'FF',4),('open','codex',X'FF',3),
            ('closed','codex',NULL,2),('other','claude',X'FF',1);",
        )
        .unwrap();
        let active = Active::from([("open".into(), deck_protocol::SurfaceId(1))]);
        let mut query = Query {
            offset: 1,
            agent: Some(deck_protocol::SurfaceIcon::Codex),
            state: Filter::Archived,
            ..Query::default()
        };
        let search = |query: &Query| {
            archive
                .search(&db, &active, &Registry::default(), query)
                .unwrap()
        };
        let results = search(&query);
        assert_eq!(results.rows.len(), 1);
        assert_eq!(results.rows[0].key, "closed");
        assert!(!results.more);
        for id in 0..PAGE {
            db.execute(
                "INSERT INTO sessions(key,agent,updated) VALUES (?1,'codex',5)",
                [id.to_string()],
            )
            .unwrap();
        }
        query.offset = 0;
        let results = search(&query);
        assert_eq!(results.rows.len(), PAGE);
        assert!(results.more);
    }

    #[test]
    fn a_busy_writer_does_not_wait_for_the_surface_lock() {
        use crate::{starter::ProgramStarter, tests::test_host};
        let root = tempfile::tempdir().unwrap();
        let (host, _events) = test_host(root.path(), ProgramStarter);
        let mut writer = host.work.archive.connect().unwrap();
        let _transaction = writer
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let mut reader = host.work.archive.connect().unwrap();
        reader.busy_timeout(Duration::ZERO).unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let surfaces = host.lock_surfaces();
            std::thread::Builder::new()
                .name("test-archive-lock-order".into())
                .spawn_scoped(scope, || {
                    sender.send(host.active_agents(&mut reader)).unwrap();
                })
                .unwrap();
            let result = receiver.recv_timeout(Duration::from_secs(2));
            drop(surfaces);
            let failure = result.unwrap().unwrap_err();
            assert_eq!(
                failure
                    .downcast_ref::<rusqlite::Error>()
                    .unwrap()
                    .sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
        });
    }

    #[test]
    fn copied_and_moved_transcripts_do_not_replay_on_every_scan() {
        let root = tempfile::tempdir().unwrap();
        let archive = Archive::load(root.path()).unwrap();
        let mut db = archive.connect().unwrap();
        let id = uuid::Uuid::new_v4();
        let projects = root.path().join("projects");
        let roots = [("claude", projects.clone())];
        for name in ["one", "two"] {
            let directory = projects.join(name);
            std::fs::create_dir_all(&directory).unwrap();
            let path = directory.join(format!("{id}.jsonl"));
            let prompt = serde_json::json!({"type":"user","sessionId":id.to_string(),
                "cwd":directory,"message":{"role":"user","content":name}});
            std::fs::write(&path, format!("{prompt}\n")).unwrap();
        }
        let mut sync = || {
            for source in scan(&roots, &mut 0) {
                import(&mut db, &source, &archive).unwrap();
            }
            let item = archive
                .search(&db, &Active::new(), &Registry::default(), &Query::default())
                .unwrap()
                .rows
                .pop()
                .unwrap();
            assert!(item.available);
            item.title
        };
        let title = sync();
        assert_eq!(sync(), title);
        let moved = projects.join("moved");
        std::fs::rename(projects.join(&title), moved).unwrap();
        let other = if title == "one" { "two" } else { "one" };
        std::fs::remove_file(projects.join(other).join(format!("{id}.jsonl"))).unwrap();
        assert_eq!(sync(), title);
        let count: usize = db
            .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn temporary_tab_labels_end_on_a_word_or_a_unicode_boundary() {
        assert_eq!(prompt_label("Review".into()), "Review");
        assert_eq!(
            prompt_label("Check the real-time audio engine performance".into()),
            "Check the real-time audio engine…"
        );
        assert_eq!(
            prompt_label("音".repeat(40)),
            format!("{}…", "音".repeat(36))
        );
    }

    #[test]
    fn codex_index_recovers_the_latest_name_for_reattached_sessions() {
        let root = tempfile::tempdir().unwrap();
        let roots = [("codex", root.path().join("sessions"))];
        let path = root.path().join("session_index.jsonl");
        let id = uuid::Uuid::new_v4();
        let entry = |name| serde_json::json!({"id":id.to_string(),"thread_name":name});
        let mut names = CodexNames::default();
        names.refresh(&roots).unwrap();
        std::fs::write(
            &path,
            format!("{}\nbad\n{}\n", entry("A"), entry("Audio\n tests")),
        )
        .unwrap();
        names.refresh(&roots).unwrap();
        assert_eq!(names.titles[&format!("codex:{id}")], "Audio tests");
        std::fs::write(&path, format!("{}\n", entry("Timing"))).unwrap();
        names.refresh(&roots).unwrap();
        assert_eq!(names.titles[&format!("codex:{id}")], "Timing");
    }

    #[test]
    fn imported_agent_closes_resumes_once_and_forks_under_a_separate_identity() {
        use crate::tests::{ExitsWhenTold, test_host};
        use deck_protocol::archive::{Filter, Request};
        use deck_protocol::control::{Command, Reply};
        let root = tempfile::tempdir().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let (mut host, _events) = test_host(root.path(), ExitsWhenTold(sender));
        host.work.archive.roots = vec![("claude", root.path().to_owned())];
        let id = uuid::Uuid::new_v4();
        let path = root.path().join(format!("{id}.jsonl"));
        let prompt = serde_json::json!({"type":"user","sessionId":id.to_string(),"cwd":root.path(),"message":{"role":"user","content":"Investigate signal routing"}});
        std::fs::write(&path, format!("{prompt}\n")).unwrap();
        let archive = &host.work.archive;
        let mut db = archive.connect().unwrap();
        import(&mut db, &Source::read("claude", &path).unwrap(), archive).unwrap();
        let key = format!("claude:{id}");
        let call = |request| host.command(None, Command::Archive(request));
        let resume = || {
            call(Request::Launch {
                key: key.clone(),
                fork: false,
                directory: None,
            })
        };
        let Reply::Opened(tab) = resume().unwrap() else {
            panic!("missing tab")
        };
        let first = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        let startup = |surface, fork| {
            let Reply::ArchiveStartup(Some(source)) = call(Request::Startup(surface)).unwrap()
            else {
                panic!("missing startup source")
            };
            assert_eq!(source.key, key);
            assert_eq!(source.fork, fork);
            assert!(source.bytes.is_some_and(|n| n > 0));
            let Reply::ArchiveRows(rows) = call(Request::Scrollback { key: source.key }).unwrap()
            else {
                panic!("missing cached conversation")
            };
            assert!(rows.iter().any(|m| m.text == "Investigate signal routing"));
        };
        startup(tab, false);
        assert_eq!(resume().unwrap(), Reply::Opened(tab));
        let title = || {
            refresh_titles(&host, &db, &CodexNames::default()).unwrap();
            host.info_of(host.surface(tab).unwrap().program.as_ref())
                .title
        };
        let topic = |db: &mut Connection, name| {
            let line = serde_json::json!({"type":"ai-title","aiTitle":name});
            writeln!(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap(),
                "{line}"
            )
            .unwrap();
            import(db, &Source::read("claude", &path).unwrap(), archive).unwrap();
        };
        assert_eq!(title(), "Investigate signal routing");
        topic(&mut archive.connect().unwrap(), "Audio paths");
        assert_eq!(title(), "Audio paths");
        host.rename(tab, "Manual").unwrap();
        topic(&mut archive.connect().unwrap(), "Mixing");
        assert_eq!(title(), "Manual");
        host.rename(tab, "").unwrap();
        assert_eq!(title(), "Mixing");
        host.rename(tab, "Routing").unwrap();
        host.close(tab).unwrap();
        let Reply::Search(recent) = call(Request::Search(Query {
            state: Filter::RecentlyClosed,
            ..Query::default()
        }))
        .unwrap() else {
            panic!("missing history")
        };
        assert_eq!(recent.rows.len(), 1);
        assert_eq!(recent.rows[0].title, "Routing");
        assert_eq!(recent.rows[0].open, None);
        assert_eq!(resume().unwrap(), Reply::Opened(tab));
        let resumed = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        host.save_output(tab, Some(&resumed.launch), "resumed");
        host.save_output(tab, Some(&first.launch), "old");
        assert_eq!(
            crate::state::load_output(root.path(), tab)
                .unwrap()
                .as_deref(),
            Some("resumed")
        );
        host.exited(tab, &first.launch);
        assert!(host.surface(tab).is_ok());
        let Reply::Opened(fork) = call(Request::Fork(tab)).unwrap() else {
            panic!("missing fork")
        };
        assert_ne!(fork, tab);
        startup(fork, true);
        let Reply::Conversation(page) = call(Request::Read {
            key: key.clone(),
            from: 0,
            backwards: false,
            tools: false,
        })
        .unwrap() else {
            panic!("missing conversation")
        };
        assert_eq!(page.children.len(), 1);
        assert_ne!(page.children[0], key);
        assert_eq!(page.messages[0].text, "Investigate signal routing");
        host.close(tab).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(resume().is_err());
        assert!(host.surface(fork).is_ok());
    }

    #[test]
    fn copied_codex_session_uses_the_first_native_directory() {
        let root = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let mut batch = Batch::default();
        let foreign = if cfg!(windows) {
            "/Users/owner/project"
        } else {
            r"C:\source\project"
        };
        for (kind, cwd) in [
            ("session_meta", std::path::Path::new(foreign)),
            ("turn_context", root.path()),
            ("turn_context", root.path().parent().unwrap()),
        ] {
            let record = serde_json::json!({"type":kind,"payload":{"id":id,"cwd":cwd}});
            batch.record("codex", &id, &serde_json::to_vec(&record).unwrap());
        }
        assert_eq!(batch.directory.as_deref(), root.path().to_str());
    }

    #[test]
    fn incremental_import_keeps_raw_bytes_and_searchable_messages_after_removal() {
        let root = tempfile::tempdir().unwrap();
        let archive = Archive::load(root.path()).unwrap();
        let mut db = archive.connect().unwrap();
        let id = uuid::Uuid::new_v4();
        let path = root.path().join(format!("rollout-2026-01-01-{id}.jsonl"));
        let header = serde_json::json!({"type":"session_meta","payload":{"id":id.to_string(),"cwd":root.path()}});
        let first = serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[
            {"type":"input_text","text":"Why is the oscillator clipping?"},
            {"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="}
        ]}});
        let second = serde_json::json!({"type":"response_item","payload":{"type":"function_call_output","output":"hidden-tool-word"}});
        let tail = serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Adjust the nonlinear gain."}]}});
        std::fs::write(&path, format!("{header}\n{first}\nmalformed\n{second}\n{{")).unwrap();
        let source = || Source::read("codex", &path).unwrap();
        import(&mut db, &source(), &archive).unwrap();
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap(),
            "{}",
            &tail.to_string()[1..]
        )
        .unwrap();
        import(&mut db, &source(), &archive).unwrap();
        import(&mut db, &source(), &archive).unwrap();
        let bytes = db
            .prepare("SELECT compressed FROM original ORDER BY position")
            .unwrap()
            .query_map([], |row| row.get::<_, Vec<u8>>(0))
            .unwrap()
            .flat_map(|data| zstd::bulk::decompress(&data.unwrap(), CHUNK).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(bytes, std::fs::read(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        let active = Active::new();
        let registry = Registry::default();
        let find = |text: &str, tools| {
            archive
                .search(
                    &db,
                    &active,
                    &registry,
                    &Query {
                        text: text.into(),
                        tools,
                        ..Query::default()
                    },
                )
                .unwrap()
                .rows
        };
        assert_eq!(find("", false).len(), 1);
        assert_eq!(find("oscill", false).len(), 1);
        assert_eq!(find("hidden-tool", false).len(), 0);
        assert_eq!(find("hidden-tool", true).len(), 1);
        let item = find("nonlinear gain", false).pop().unwrap();
        assert!(!item.available);
        assert!(item.excerpt.contains("nonlinear"));
        let view = read(&db, &active, &registry, &item.key, 0, false, false).unwrap();
        assert_eq!(view.messages.len(), 3);
        let hash = blake3::hash(b"\x89PNG\r\n\x1a\n").to_hex();
        assert_eq!(view.messages[1].role, "Image");
        assert_eq!(view.messages[1].text, hash.as_str());
        assert_eq!(find(hash.as_str(), true).len(), 0);
        assert_eq!(view.messages[2].id, item.hit);
        assert_eq!(view.summary.directory, root.path().to_str().unwrap());
        assert_eq!(view.summary.title, "Why is the oscillator clipping?");
    }
}

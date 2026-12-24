//! A sub-agent's recent conversation, read straight from its transcript so
//! a running one shows its latest turns without waiting for the indexer.
//! Both arguments are validated identifiers before they name a folder or
//! file, and the file is found under the root the agent's CLI writes to.
use super::{index::locate_in, transcript::Batch};
use anyhow::{Context as _, bail};
use deck_protocol::{
    SurfaceIcon,
    archive::{Conversation, Message, Summary},
};
use rusqlite::{Connection, OptionalExtension as _};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

/// Enough for many turns. A viewer polls this while the sub-agent runs, so
/// the read stays bounded however long the transcript grows.
const TAIL: u64 = 4 * 1024 * 1024;
const MAX_META_FILES: usize = 1024;

/// `roots` are where each agent's CLI writes transcripts.
pub(super) fn read(
    db: &Connection,
    roots: &[(&'static str, PathBuf)],
    parent: &str,
    agent: &str,
) -> anyhow::Result<Conversation> {
    // The same check a sub-agent tab passes. It admits only the canonical
    // hyphenated session ID, which becomes a path component below: the
    // other forms a UUID parser accepts, such as `urn:uuid:...`, carry a
    // colon, which Windows reads as an alternate data stream.
    deck_protocol::SurfaceKind::validate_subagent(parent, agent, "")?;
    let (provider, session) = parent.split_once(':').context("invalid conversation key")?;
    let (path, icon, title) = match provider {
        "claude" => {
            let (path, title) = claude_subagent(roots, session, agent)?;
            (path, SurfaceIcon::ClaudeCode, title)
        }
        "codex" => (codex_subagent(db, roots, agent)?, SurfaceIcon::Codex, None),
        _ => bail!("unknown agent"),
    };
    let mut batch = Batch {
        sidechain: true,
        ..Batch::default()
    };
    let (modified, ids) = tail(&path, provider, agent, &mut batch)?;
    let messages = batch
        .messages
        .into_iter()
        .zip(ids)
        .map(|((role, text), id)| Message {
            id,
            role: role.into(),
            text,
        })
        .collect();
    Ok(Conversation {
        messages,
        // The viewer cannot page through a file it reads directly.
        earlier: false,
        later: false,
        parent: Some(parent.to_owned()),
        children: Vec::new(),
        summary: Summary {
            key: format!("{parent}/{agent}"),
            title: title.or(batch.title).unwrap_or_else(|| "Sub-agent".into()),
            directory: batch.directory.unwrap_or_default(),
            project: None,
            icon,
            updated: modified,
            open: None,
            imported: false,
            available: true,
            excerpt: String::new(),
            hit: 0,
        },
        working: None,
    })
}

/// `agent` is the task ID, which names the transcript, or the Agent
/// tool call's ID, which only the transcript's metadata records.
fn claude_subagent(
    roots: &[(&'static str, PathBuf)],
    session: &str,
    agent: &str,
) -> anyhow::Result<(PathBuf, Option<String>)> {
    let root = root(roots, "claude")?;
    let folder = std::fs::read_dir(root)
        .with_context(|| format!("reading {}", root.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join(session).join("subagents"))
        .find(|path| path.is_dir())
        .context("Claude has not saved this sub-agent yet")?;
    let named = folder.join(format!("agent-{agent}.jsonl"));
    if named.is_file() {
        return Ok((
            named.clone(),
            description(&named.with_extension("meta.json")),
        ));
    }
    // A workflow's agents have a folder for each run.
    let runs = folder.join("workflows");
    if runs.is_dir() {
        let found = std::fs::read_dir(&runs)?
            .filter_map(Result::ok)
            .map(|run| run.path().join(format!("agent-{agent}.jsonl")))
            .find(|path| path.is_file());
        if let Some(path) = found {
            let title = description(&path.with_extension("meta.json"));
            return Ok((path, title));
        }
    }
    for entry in std::fs::read_dir(&folder)?
        .filter_map(Result::ok)
        .take(MAX_META_FILES)
    {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".meta.json") else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if meta["toolUseId"] == agent {
            let title = meta["description"].as_str().map(str::to_owned);
            return Ok((folder.join(format!("{stem}.jsonl")), title));
        }
    }
    bail!("Claude has not saved this sub-agent yet")
}

fn codex_subagent(
    db: &Connection,
    roots: &[(&'static str, PathBuf)],
    thread: &str,
) -> anyhow::Result<PathBuf> {
    uuid::Uuid::parse_str(thread).context("invalid Codex thread")?;
    let indexed: Option<String> = db
        .query_row(
            "SELECT path FROM sessions WHERE key=?1 AND path IS NOT NULL",
            [format!("codex:{thread}")],
            |row| row.get(0),
        )
        .optional()?;
    // The indexer can lag a sub-agent that has just started.
    indexed
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(|| locate_in(roots, "codex", thread))
        .context("Codex has not saved this sub-agent yet")
}

fn root<'a>(roots: &'a [(&'static str, PathBuf)], agent: &str) -> anyhow::Result<&'a Path> {
    roots
        .iter()
        .find(|(name, _)| *name == agent)
        .map(|(_, root)| root.as_path())
        .with_context(|| format!("no {agent} transcripts on this machine"))
}

fn description(meta: &Path) -> Option<String> {
    let text = std::fs::read_to_string(meta).ok()?;
    let meta: serde_json::Value = serde_json::from_str(&text).ok()?;
    meta["description"].as_str().map(str::to_owned)
}

/// Reads the last part of a transcript into `batch`. Returns the file's
/// modification time in Unix seconds and an ID for each message.
///
/// The viewer matches rows across polls by ID, so an ID derives from the
/// record's byte offset in the file: it stays the same as the file grows
/// and the tail window moves, where a position in the tail would not.
///
/// One record can yield several messages (a text and a tool call, or a
/// long text split into 8 KiB parts), numbered from the record's offset.
/// Each message comes from at least one byte of its record, so the numbers
/// stay below the next record's offset and never collide.
fn tail(path: &Path, agent: &str, id: &str, batch: &mut Batch) -> anyhow::Result<(u64, Vec<i64>)> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let metadata = file.metadata()?;
    let start = metadata.len().saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes)?;
    let mut ids = Vec::new();
    let mut offset = start;
    for (index, line) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
        let position = offset;
        offset += u64::try_from(line.len())?;
        // The seek cut the first line, and the last may still be written.
        if (index == 0 && start > 0) || !line.ends_with(b"\n") {
            continue;
        }
        let before = batch.messages.len();
        batch.record(agent, id, line);
        let base = i64::try_from(position)?;
        for part in 0..batch.messages.len() - before {
            ids.push(base.saturating_add(i64::try_from(part)?));
        }
    }
    let modified = metadata
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    Ok((modified, ids))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn sub_agents_are_read_by_task_or_tool_call_with_stable_ids() {
        let root = tempfile::tempdir().unwrap();
        let session = "11111111-2222-4333-8444-555555555555";
        let folder = root
            .path()
            .join("claude/project")
            .join(session)
            .join("subagents");
        std::fs::create_dir_all(&folder).unwrap();
        let transcript = folder.join("agent-a1b2.jsonl");
        let line = |kind: &str, text: &str| {
            format!(
                "{}\n",
                serde_json::json!({"type":kind,"isSidechain":true,"agentId":"a1b2",
                    "message":{"role":kind,"content":[{"type":"text","text":text}]}})
            )
        };
        std::fs::write(
            &transcript,
            line("user", "Review the parser") + &line("assistant", "Reading"),
        )
        .unwrap();
        std::fs::write(
            folder.join("agent-a1b2.meta.json"),
            r#"{"description":"Review parser","toolUseId":"toolu_1"}"#,
        )
        .unwrap();
        let codex = root.path().join("codex");
        let thread = "019a0000-0000-7000-8000-000000000001";
        std::fs::create_dir_all(codex.join("2026/12/21")).unwrap();
        let header = serde_json::json!({"type":"session_meta","payload":{"id":thread,
            "source":{"subagent":{"thread_spawn":{"agent_path":"/root/cpu_review","agent_nickname":"Arendt"}}}}});
        std::fs::write(
            codex.join(format!(
                "2026/12/21/rollout-2026-12-21T10-00-00-{thread}.jsonl"
            )),
            format!("{header}\n"),
        )
        .unwrap();
        let roots = vec![("claude", root.path().join("claude")), ("codex", codex)];
        let db = Connection::open_in_memory().unwrap();
        super::super::index::schema(&db).unwrap();
        let parent = format!("claude:{session}");
        let read = |parent: &str, agent: &str| read(&db, &roots, parent, agent);
        let by_task = read(&parent, "a1b2").unwrap();
        let roles: Vec<_> = by_task.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, ["You", "Agent"]);
        assert_eq!(by_task.summary.title, "Review parser");
        let by_call = read(&parent, "toolu_1").unwrap();
        assert_eq!(by_call.messages, by_task.messages);
        let run = folder.join("workflows/wf_1");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("agent-c3d4.jsonl"), line("user", "Tune the horn")).unwrap();
        std::fs::write(
            run.join("agent-c3d4.meta.json"),
            r#"{"description":"lane 1: Horn"}"#,
        )
        .unwrap();
        let by_workflow = read(&parent, "c3d4").unwrap();
        assert_eq!(by_workflow.summary.title, "lane 1: Horn");
        assert_eq!(by_workflow.messages[0].text, "Tune the horn");
        // A running sub-agent's next turn keeps the earlier rows' IDs.
        std::fs::File::options()
            .append(true)
            .open(&transcript)
            .unwrap()
            .write_all(line("assistant", "Done").as_bytes())
            .unwrap();
        let grown = read(&parent, "a1b2").unwrap();
        assert_eq!(grown.messages[..2], by_task.messages[..]);
        assert_eq!(grown.messages.len(), 3);
        let codex = read("codex:11111111-2222-4333-8444-555555555555", thread).unwrap();
        assert_eq!(codex.summary.title, "Sub-agent cpu review (Arendt)");
        assert!(read(&parent, "../a1b2").is_err());
        // Only the canonical session ID names a folder, though a UUID
        // parser also takes the braced, simple and `urn:uuid:` forms.
        let braced = format!("{{{session}}}");
        let other = root.path().join("claude/project").join(&braced);
        std::fs::create_dir_all(other.join("subagents")).unwrap();
        std::fs::copy(&transcript, other.join("subagents/agent-a1b2.jsonl")).unwrap();
        assert!(read(&format!("claude:{braced}"), "a1b2").is_err());
        assert!(read(&parent, "missing").is_err());
    }

    #[test]
    fn a_record_split_into_many_parts_keeps_every_id_distinct() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("agent-a1b2.jsonl");
        let line = |text: &str| {
            format!(
                "{}\n",
                serde_json::json!({"type":"assistant","isSidechain":true,
                    "message":{"role":"assistant","content":[{"type":"text","text":text}]}})
            )
        };
        // Past 256 parts of 8 KiB, then a short record right after it.
        let long = "x".repeat(300 * 8192);
        std::fs::write(&path, line(&long) + &line("next")).unwrap();
        let mut batch = Batch {
            sidechain: true,
            ..Batch::default()
        };
        let (_, ids) = tail(&path, "claude", "a1b2", &mut batch).unwrap();
        assert_eq!(ids.len(), 301);
        let mut distinct = ids.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct, ids);
    }
}

//! One snapshot supplies dialogue and a summary of each intervening tool run.
use anyhow::ensure;
use deck_protocol::{
    archive::{ACTIVITY, ACTIVITY_PAGE, Message},
    live::Transcript,
};
use rusqlite::{Connection, OptionalExtension as _, params};

#[derive(Default)]
struct Work {
    first: Option<i64>,
    commands: bool,
    edits: bool,
    chat: bool,
}

impl Work {
    fn include(&mut self, id: i64, prefix: &str) {
        // The index has no call IDs. Use recognizable call prefixes as
        // display hints only, never to pair a result with a command.
        self.first = Some(self.first.map_or(id, |first| first.min(id)));
        let Some((name, input)) = prefix.split_once(' ') else {
            return;
        };
        if matches!(
            name,
            "exec"
                | "functions.exec"
                | "exec_command"
                | "functions.exec_command"
                | "Bash"
                | "PowerShell"
        ) {
            self.chat |= input.contains("deck send ")
                || input.contains("deck --json send ")
                || input.contains("deck inbox --unread")
                || input.contains("deck --json inbox --unread");
        }
        // A result can start with ordinary prose like "Write failed".
        // Codex exec takes raw code and apply_patch takes a patch.
        match name {
            "exec" | "functions.exec" => self.commands = true,
            "exec_command" | "functions.exec_command" | "Bash" | "PowerShell"
                if input.starts_with('{') =>
            {
                self.commands = true;
            }
            "apply_patch" | "functions.apply_patch"
                if input.starts_with("*** Begin Patch") || input.starts_with('{') =>
            {
                self.edits = true;
            }
            "Edit" | "Write" | "NotebookEdit" if input.starts_with('{') => self.edits = true,
            _ => {}
        }
    }

    fn finish(self, rows: &mut Vec<Message>) {
        let Some(id) = self.first else { return };
        let label = match (self.commands, self.edits) {
            (true, true) => "Ran commands, File changes",
            (true, false) => "Ran commands",
            (false, true) => "File changes",
            (false, false) => "Tool activity",
        };
        rows.push(Message {
            id,
            role: ACTIVITY.into(),
            text: label.into(),
        });
    }
}

pub(super) fn recent(db: &mut Connection, key: &str) -> anyhow::Result<Vec<Message>> {
    // The dialogue and tool boundaries must agree even if the indexer
    // appends another turn between queries. A deferred reader works in WAL.
    let snapshot = db.transaction()?;
    let rows = read_recent(&snapshot, key, i64::MAX)?;
    snapshot.commit()?;
    Ok(rows)
}

pub(super) fn earlier(db: &mut Connection, key: &str, before: i64) -> anyhow::Result<Vec<Message>> {
    let snapshot = db.transaction()?;
    check_cursor(&snapshot, key, before)?;
    let rows = read_recent(&snapshot, key, before - 1)?;
    snapshot.commit()?;
    Ok(rows)
}

fn check_cursor(snapshot: &Connection, key: &str, before: i64) -> anyhow::Result<()> {
    ensure!(
        before > 0
            && snapshot.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE key=?1 AND id=?2)",
                params![key, before],
                |row| row.get::<_, bool>(0)
            )?,
        "Conversation changed. Reopen it to read earlier messages."
    );
    Ok(())
}

pub(super) fn adjacent(
    db: &mut Connection,
    key: &str,
    cursor: i64,
    backwards: bool,
) -> anyhow::Result<Vec<Message>> {
    let snapshot = db.transaction()?;
    check_cursor(&snapshot, key, cursor)?;
    let order = if backwards {
        "id<?2 ORDER BY id DESC"
    } else {
        "id>?2 ORDER BY id"
    };
    let message = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Message> {
        Ok(Message {
            id: row.get(0)?,
            role: row.get(1)?,
            text: row.get(2)?,
        })
    };
    let query = "SELECT id,role,body FROM messages WHERE key=?1 AND";
    let mut rows = snapshot
        .prepare(&format!("{query} {order} LIMIT 24"))?
        .query_map(params![key, cursor], message)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if backwards {
        rows.reverse();
    }
    // A page of tools occupies a single collapsed line. Skip to the
    // adjacent dialogue instead of repeatedly auto-fetching output.
    if rows.len() == 24 && rows.iter().all(|m| m.role == "Tool") {
        let dialogue = snapshot
            .query_row(
                &format!("{query} role!='Tool' AND {order} LIMIT 1"),
                params![key, cursor],
                message,
            )
            .optional()?;
        let mut work = Work::default();
        for row in &rows {
            work.include(row.id, &row.text);
        }
        if backwards {
            work.first = snapshot.query_row(
                "SELECT min(id) FROM messages WHERE key=?1 AND id>?2 AND id<?3",
                params![key, dialogue.as_ref().map_or(0, |m| m.id), cursor],
                |row| row.get(0),
            )?;
        }
        rows.clear();
        work.finish(&mut rows);
        if let Some(dialogue) = dialogue {
            if backwards {
                rows.insert(0, dialogue);
            } else {
                rows.push(dialogue);
            }
        }
    }
    snapshot.commit()?;
    Ok(rows)
}

fn read_recent(db: &Connection, key: &str, mut upper: i64) -> anyhow::Result<Vec<Message>> {
    // Filtering on role lets SQLite skip overflow pages of tool results.
    // Even substr(body, ...) reads those pages. Sample only the ends of
    // each run for hints, always keeping its first ID for paging.
    let mut statement = db.prepare(
        "SELECT id,role,body FROM messages
        WHERE key=?1 AND id<=?3 AND role!='Tool' ORDER BY id DESC LIMIT ?2",
    )?;
    let mut cursor = statement.query(params![key, Transcript::OLDER_ROWS, upper])?;
    let mut samples = db.prepare(
        "SELECT * FROM (SELECT id,substr(body,1,256) FROM messages
            WHERE key=?1 AND id>?2 AND id<=?3 ORDER BY id LIMIT 8)
         UNION ALL
         SELECT * FROM (SELECT id,substr(body,1,256) FROM messages
            WHERE key=?1 AND id>?2 AND id<=?3 ORDER BY id DESC LIMIT 8)",
    )?;
    let mut rows = Vec::new();
    let mut bytes = Transcript::OLDER_BYTES;
    // A bounded second budget keeps chat receipts from displacing dialogue.
    // Preserve only complete runs. Mixed and long runs must stay pageable.
    let mut chat_bytes = Transcript::OLDER_BYTES;
    let mut chat_records = Transcript::OLDER_ROWS;
    for _ in 0..Transcript::OLDER_ROWS {
        let row = cursor.next()?;
        // SQLite assigns positive IDs. Before the oldest chat, include
        // tools back to the start, even in a tools-only transcript.
        let id = row
            .map(|row| row.get::<_, i64>(0))
            .transpose()?
            .unwrap_or(0);
        let mut work = Work::default();
        let mut tools = samples.query(params![key, id, upper])?;
        while let Some(tool) = tools.next()? {
            work.include(tool.get(0)?, tool.get_ref(1)?.as_str()?);
        }
        if work.chat
            && chat_records > 0
            && chat_bytes > 0
            && let Some(first) = work.first
        {
            let activity = page(db, key, first, false)?;
            let size: usize = activity.iter().map(|row| row.text.len()).sum();
            if activity.len() <= ACTIVITY_PAGE.min(chat_records)
                && size <= chat_bytes
                && activity.last().is_some_and(|row| row.id <= upper)
            {
                chat_bytes -= size;
                chat_records -= activity.len();
                rows.extend(activity.into_iter().rev());
            } else {
                work.finish(&mut rows);
            }
        } else {
            work.finish(&mut rows);
        }
        let Some(row) = row else { break };
        ensure!(id > 0, "invalid dialogue position");
        upper = id - 1;
        let role = row.get(1)?;
        let text: String = row.get(2)?;
        let Some(left) = bytes.checked_sub(text.len()) else {
            break;
        };
        bytes = left;
        rows.push(Message { id, role, text });
    }
    rows.reverse();
    Ok(rows)
}

pub(super) fn page(
    db: &Connection,
    key: &str,
    from: i64,
    backwards: bool,
) -> anyhow::Result<Vec<Message>> {
    ensure!(from > 0, "invalid activity position");
    // Never filter out intervening chat: it marks the end of this run.
    let order = if backwards {
        "id<?2 ORDER BY id DESC"
    } else {
        "id>=?2 ORDER BY id"
    };
    let mut statement = db.prepare(&format!(
        "SELECT id,role,body FROM messages WHERE key=?1 AND {order} LIMIT ?3"
    ))?;
    let mut cursor = statement.query(params![key, from, ACTIVITY_PAGE + 1])?;
    let mut rows = Vec::new();
    while let Some(row) = cursor.next()? {
        let role: String = row.get(1)?;
        if role != "Tool" {
            break;
        }
        rows.push(Message {
            id: row.get(0)?,
            role,
            text: row.get(2)?,
        });
    }
    if backwards {
        rows.reverse();
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_directions_cross_a_long_tool_run_with_one_read() {
        let mut db = Connection::open_in_memory().unwrap();
        super::super::index::schema(&db).unwrap();
        db.execute_batch(
            "INSERT INTO messages(key,role,body) VALUES ('a','You','start');
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2400)
            INSERT INTO messages(key,role,body) SELECT 'a','Tool','exec build' FROM n;
            INSERT INTO messages(key,role,body) VALUES ('a','Agent','end');",
        )
        .unwrap();
        let forward = adjacent(&mut db, "a", 1, false).unwrap();
        let backward = adjacent(&mut db, "a", 2402, true).unwrap();
        assert_eq!(forward.len(), 2);
        assert_eq!(backward.len(), 2);
        assert_eq!(forward[0], backward[1]);
        assert_eq!(forward[0].id, 2);
        assert_eq!(forward[0].role, ACTIVITY);
        assert_eq!(backward[0].text, "start");
        assert_eq!(forward[1].text, "end");
    }

    #[test]
    fn a_short_inbox_run_keeps_its_result_in_order_and_long_runs_remain_pageable() {
        let mut db = Connection::open_in_memory().unwrap();
        super::super::index::schema(&db).unwrap();
        db.execute_batch("INSERT INTO messages(key,role,body) VALUES
        ('a','You','wake'),('a','Tool','exec deck inbox --unread'), ('a','Tool','reply'), ('a','Agent','done'),
        ('a','Tool','exec deck send laptop/12 answer')").unwrap();
        for _ in 0..ACTIVITY_PAGE {
            db.execute(
                "INSERT INTO messages(key,role,body) VALUES ('a','Tool','extra')",
                [],
            )
            .unwrap();
        }
        let rows = recent(&mut db, "a").unwrap();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[1].role, "Tool");
        assert_eq!(rows[2].text, "reply");
        assert_eq!(rows[4].role, ACTIVITY);
        assert_eq!(earlier(&mut db, "a", rows[3].id).unwrap(), rows[..3]);
        // A cursor inside the run must not pull in the reply at the cursor.
        let partial = earlier(&mut db, "a", rows[2].id).unwrap();
        assert_eq!(partial.len(), 2);
        assert_eq!(partial[1].id, rows[1].id);
        assert_eq!(partial[1].role, ACTIVITY);
    }

    #[test]
    fn activity_preserves_the_dialogue_budget() {
        let mut db = Connection::open_in_memory().unwrap();
        super::super::index::schema(&db).unwrap();
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1)
            INSERT INTO messages(key,role,body)
            SELECT 'a',CASE WHEN i%2=0 THEN 'Tool' ELSE 'You' END,'text' FROM n",
            [2 * (Transcript::OLDER_ROWS + 1)],
        )
        .unwrap();
        let rows = recent(&mut db, "a").unwrap();
        assert_eq!(rows.len(), 2 * Transcript::OLDER_ROWS);
        assert_eq!(rows[0].id, 3);
        assert_eq!(rows[0].role, "You");
        assert_eq!(rows[1].role, ACTIVITY);
        let first = earlier(&mut db, "a", rows[0].id).unwrap();
        assert_eq!(first.iter().map(|row| row.id).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(earlier(&mut db, "a", 1).unwrap(), Vec::<Message>::new());
        assert!(earlier(&mut db, "b", 3).is_err());
        assert!(earlier(&mut db, "a", i64::MIN).is_err());
    }

    #[test]
    fn output_prose_does_not_claim_edits_or_commands() {
        let mut db = Connection::open_in_memory().unwrap();
        super::super::index::schema(&db).unwrap();
        db.execute_batch(
            "INSERT INTO messages(key,role,body) VALUES
            ('a','Tool','Write failed'),('a','Tool','Bash exited'),
            ('b','Tool','Edit {}'),('b','Agent','done')",
        )
        .unwrap();
        let rows = recent(&mut db, "a").unwrap();
        assert_eq!(
            rows,
            [Message {
                id: 1,
                role: ACTIVITY.into(),
                text: "Tool activity".into()
            }]
        );
        assert_eq!(recent(&mut db, "b").unwrap()[0].text, "File changes");
    }

    #[test]
    fn summaries_skip_output_and_pages_never_cross_a_reply_or_session() {
        let mut db = Connection::open_in_memory().unwrap();
        super::super::index::schema(&db).unwrap();
        let insert = |key: &str, role: &str, text: &str| {
            db.execute(
                "INSERT INTO messages(key,role,body) VALUES(?1,?2,?3)",
                params![key, role, text],
            )
            .unwrap();
            db.last_insert_rowid()
        };
        insert("a", "Agent", "before");
        let first = insert("a", "Tool", "exec do_work()");
        insert("b", "Agent", "unrelated");
        for _ in 0..100 {
            insert("a", "Tool", "long result");
        }
        let last = insert("a", "Tool", "apply_patch *** Begin Patch");
        insert("a", "Agent", "after");
        insert("a", "Tool", "Bash {}");
        let rows = recent(&mut db, "a").unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].id, first);
        assert_eq!(rows[1].text, "Ran commands, File changes");
        assert_eq!(rows[3].text, "Ran commands");
        let front = page(&db, "a", first, false).unwrap();
        assert_eq!(front.len(), ACTIVITY_PAGE + 1);
        assert_eq!(
            page(&db, "a", front[ACTIVITY_PAGE].id, true).unwrap(),
            front[..ACTIVITY_PAGE]
        );
        assert_eq!(page(&db, "a", last, false).unwrap().len(), 1);
        assert_eq!(page(&db, "a", first, true).unwrap(), Vec::<Message>::new());
    }
}

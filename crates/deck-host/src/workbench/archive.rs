//! Local agent history is independent of live surfaces and Deck chat.
//! The CLI still owns resumption. No request supplies executable arguments
//! or a transcript filename.
mod index;
pub(super) use index::{isolated, roots};
mod scrollback;
mod subagent;
pub(crate) mod transcript;
use super::{Host, lock, projects};
use crate::{
    Agent, agent_of, agents,
    state::{CodexLink, SavedSurface},
};
use anyhow::{Context as _, ensure};
use deck_protocol::{
    SurfaceIcon, SurfaceId, SurfaceKind,
    archive::{Conversation, Filter, GENERAL, Message, PAGE, Query, Request, Results, Summary},
    control::Reply,
};
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[derive(Clone)]
pub(crate) struct Archive {
    path: PathBuf,
    roots: Vec<(&'static str, PathBuf)>,
    progress: Arc<Progress>,
}
struct Progress {
    busy: AtomicBool,
    errors: AtomicUsize,
}

/// A tab's agent and its conversation's key.
pub(super) fn native(record: &SavedSurface) -> Option<(&'static str, String)> {
    let agent = match agent_of(&record.kind)? {
        Agent::Claude => "claude",
        Agent::Codex => "codex",
    };
    Some((
        agent,
        record.agent_session.as_ref().map_or_else(
            || format!("pending:{}", record.id.0),
            |id| format!("{agent}:{id}"),
        ),
    ))
}

impl Archive {
    pub(super) fn load(folder: &Path) -> anyhow::Result<Self> {
        let directory = folder.join("history");
        std::fs::create_dir_all(&directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
        }
        let archive = Self {
            path: directory.join("agents.sqlite3"),
            roots: index::roots(),
            progress: Arc::new(Progress {
                busy: AtomicBool::new(true),
                errors: AtomicUsize::new(0),
            }),
        };
        index::schema(&archive.connect()?)?;
        Ok(archive)
    }

    pub(crate) fn connect(&self) -> anyhow::Result<Connection> {
        let db = Connection::open(&self.path)?;
        db.busy_timeout(std::time::Duration::from_millis(800))?;
        Ok(db)
    }

    pub(crate) fn closed(
        &self,
        transaction: Transaction<'_>,
        record: &SavedSurface,
        title: Option<&str>,
    ) -> anyhow::Result<()> {
        let Some((agent, key)) = native(record) else {
            return Ok(());
        };
        let path = if let Some(id) = &record.agent_session
            && !transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE key=?1 AND path IS NOT NULL)",
                [&key],
                |row| row.get::<_, bool>(0),
            )? {
            self.locate(agent, id)
        } else {
            None
        };
        Self::remember(
            &transaction,
            record,
            title,
            Some(jiff::Timestamp::now().as_millisecond()),
        )?;
        if let Some(path) = path {
            transaction.execute(
                "UPDATE sessions SET path=?2 WHERE key=?1 AND path IS NULL",
                params![key, path.to_str().context("invalid transcript path")?],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    fn remember(
        db: &Connection,
        record: &SavedSurface,
        title: Option<&str>,
        closed: Option<i64>,
    ) -> anyhow::Result<()> {
        let Some((agent, key)) = native(record) else {
            return Ok(());
        };
        // Persist name overrides on resume, leaving automatic topics free to change.
        let name = record
            .custom_title
            .as_deref()
            .or_else(|| (!record.kind.native()).then(|| title.unwrap_or(&record.title)));
        if agent == "codex" {
            // An unused tab can acquire several thread IDs across restarts.
            // History may have observed any of them, or the pending tab in
            // between. Retire only empty placeholders. If a transcript has
            // appeared independently, keep it available as imported history.
            db.execute(
                "DELETE FROM sessions WHERE tab=?1 AND key!=?2 AND agent='codex'
                 AND closed IS NULL AND path IS NULL AND modified IS NULL",
                params![record.id.0, key],
            )?;
            db.execute(
                "UPDATE sessions SET tab=NULL WHERE tab=?1 AND key!=?2 AND agent='codex'
                 AND closed IS NULL",
                params![record.id.0, key],
            )?;
        } else if record.agent_session.is_some() {
            db.execute(
                "DELETE FROM sessions WHERE key=?1",
                [format!("pending:{}", record.id.0)],
            )?;
        }
        db.execute(
            "INSERT INTO sessions(key,agent,tab,directory,name,updated,closed,parent)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
            ON CONFLICT(key) DO UPDATE SET tab=excluded.tab,directory=excluded.directory,
            name=excluded.name,updated=max(updated,excluded.updated),closed=excluded.closed,
            parent=coalesce(excluded.parent,parent)
            WHERE tab IS NOT excluded.tab OR directory IS NOT excluded.directory OR name IS NOT excluded.name
            OR closed IS NOT excluded.closed OR updated < excluded.updated OR (excluded.parent IS NOT NULL AND parent IS NOT excluded.parent)",
            params![
                key,
                agent,
                record.id.0,
                record.directory,
                name,
                if closed.is_some() {
                    agents::now()
                } else {
                    record.opened_at
                },
                closed,
                record.forked_from
            ],
        )?;
        Ok(())
    }
}

type Active = BTreeMap<String, SurfaceId>;

impl Host {
    fn active_agents(&self, db: &mut Connection) -> anyhow::Result<Active> {
        // As in close(), wait for the indexer before locking the terminals.
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let surfaces = self.lock_surfaces();
        let saved = self.lock_saved();
        let mut active = BTreeMap::new();
        for record in &saved.surfaces {
            if let Some((_, key)) = native(record) {
                let title = surfaces
                    .get(&record.id)
                    .map(|surface| surface.program.info().title);
                Archive::remember(&transaction, record, title.as_deref(), None)?;
                active.insert(key, record.id);
            }
        }
        transaction.commit()?;
        Ok(active)
    }

    /// Seconds a sub-agent has been at work, from the session that runs it.
    /// Its transcript cannot tell a running one from one that was stopped.
    pub(super) fn subagent_working(&self, parent: &str, agent: &str) -> Option<u64> {
        let (id, conversation) = self.lock_saved().surfaces.iter().find_map(|record| {
            let (_, key) = native(record)?;
            (key == parent).then_some((record.id, record.agent_session.clone()?))
        })?;
        let surface = self.lock_surfaces().get(&id)?.clone();
        let status = super::upgrade::read_status(|action| {
            surface.program.live(
                conversation.clone(),
                Box::new(deck_protocol::live::Request {
                    version: deck_protocol::live::STATUS_VERSION,
                    action,
                }),
            )
        });
        let status = match status {
            Ok(status) => status?,
            Err(error) => {
                // The transcript is still worth showing.
                tracing::warn!(session = id.0, "reading sub-agent status: {error:#}");
                return None;
            }
        };
        let work = status
            .subagents
            .iter()
            .find(|work| work.id == agent && work.running)?;
        Some(
            work.started
                .map_or(0, |started| super::now().saturating_sub(started)),
        )
    }

    pub(super) fn archive_request(&self, request: Request) -> anyhow::Result<Reply> {
        if matches!(
            request,
            Request::Launch { .. } | Request::Fork(_) | Request::ForkInto { .. }
        ) {
            crate::claim_codex_sessions(self);
        }
        let mut db = self.work.archive.connect()?;
        // Scrollback needs neither live tab reconciliation nor a write
        // transaction. Keep these reads independent of the index writer.
        match request {
            Request::Startup(surface) => {
                let record = self
                    .lock_saved()
                    .surfaces
                    .iter()
                    .find(|s| s.id == surface)
                    .cloned()
                    .context("session closed")?;
                let (_, key) = native(&record).context("expected an agent")?;
                // A fresh Codex fork has no ID yet. Claude reserves its ID
                // before writing a transcript. Prefer the child's own index
                // once it exists, including after restarting a fork.
                let indexed = |key: &str| {
                    db.query_row(
                        "SELECT position FROM sessions WHERE key=?1 AND modified IS NOT NULL",
                        [key],
                        |row| row.get::<_, u64>(0),
                    )
                    .optional()
                };
                let bytes = indexed(&key)?;
                let source = if bytes.is_none()
                    && !record.resumed
                    && let Some(parent) = record.forked_from
                {
                    Some(deck_protocol::archive::Startup {
                        bytes: indexed(&parent)?,
                        key: parent,
                        fork: true,
                    })
                } else if record.agent_session.is_some() && (bytes.is_some() || record.resumed) {
                    Some(deck_protocol::archive::Startup {
                        key,
                        bytes,
                        fork: false,
                    })
                } else {
                    None
                };
                Ok(Reply::ArchiveStartup(source))
            }
            Request::Scrollback { key } => {
                Ok(Reply::ArchiveRows(scrollback::recent(&mut db, &key)?))
            }
            Request::Subagent { parent, agent } => {
                // A live agent writes where its CLI is configured to, even
                // on a host whose history index is isolated, as a dev
                // instance's is. Read the sub-agent from there.
                let roots: Vec<(&'static str, PathBuf)> = [
                    ("claude", agents::claude_projects()),
                    ("codex", agents::codex_sessions_dir()),
                ]
                .into_iter()
                .filter_map(|(name, root)| Some((name, root?)))
                .collect();
                let mut view = subagent::read(&db, &roots, &parent, &agent)?;
                view.working = self.subagent_working(&parent, &agent);
                Ok(Reply::Conversation(Box::new(view)))
            }
            Request::Earlier { key, before } => Ok(Reply::ArchiveRows(scrollback::earlier(
                &mut db, &key, before,
            )?)),
            Request::Adjacent {
                key,
                cursor,
                backwards,
            } => Ok(Reply::ArchiveRows(scrollback::adjacent(
                &mut db, &key, cursor, backwards,
            )?)),
            Request::Activity {
                key,
                from,
                backwards,
            } => Ok(Reply::ArchiveRows(scrollback::page(
                &db, &key, from, backwards,
            )?)),
            Request::Search(query) => {
                let active = self.active_agents(&mut db)?;
                let registry = lock(&self.work.registry).clone();
                Ok(Reply::Search(
                    self.work.archive.search(&db, &active, &registry, &query)?,
                ))
            }
            Request::Read {
                key,
                from,
                backwards,
                tools,
            } => {
                let active = self.active_agents(&mut db)?;
                let registry = lock(&self.work.registry).clone();
                let view = read(&db, &active, &registry, &key, from, backwards, tools)?;
                Ok(Reply::Conversation(Box::new(view)))
            }
            Request::Launch {
                key,
                fork,
                directory,
            } => {
                self.active_agents(&mut db)?;
                self.launch_agent(&db, &key, fork, directory)
            }
            Request::Fork(id) | Request::ForkInto { surface: id, .. } => {
                let directory = if let Request::ForkInto { project, .. } = request {
                    Some(self.work.checkout(&project)?.path)
                } else {
                    None
                };
                let active = self.active_agents(&mut db)?;
                let key = active
                    .iter()
                    .find(|(_, tab)| **tab == id)
                    .context("agent is no longer open")?
                    .0;
                self.launch_agent(&db, key, true, directory)
            }
        }
    }

    fn launch_agent(
        &self,
        db: &Connection,
        key: &str,
        fork: bool,
        directory: Option<String>,
    ) -> anyhow::Result<Reply> {
        let mut surfaces = self.lock_surfaces();
        let saved = self.lock_saved();
        let existing = saved
            .surfaces
            .iter()
            .find(|record| native(record).is_some_and(|(_, id)| id == key));
        if !fork && let Some(existing) = existing {
            ensure!(
                surfaces.contains_key(&existing.id),
                "agent has ended; close its tab before resuming"
            );
            return Ok(Reply::Opened(existing.id));
        }
        let (agent, id) = key.split_once(':').context("invalid session")?;
        ensure!(
            matches!(agent, "codex" | "claude")
                && uuid::Uuid::parse_str(id).is_ok_and(|value| value.to_string() == id),
            "agent has no linked transcript yet"
        );
        let (tab, cwd, path, name, topic) = db
            .query_row(
                "SELECT tab,directory,path,name,title FROM sessions WHERE key=?1",
                [key],
                |row| {
                    Ok((
                        row.get::<_, Option<u64>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?
            .context("unknown conversation")?;
        ensure!(
            path.is_some_and(|p| native_file(&p)) || self.work.archive.locate(agent, id).is_some(),
            "native transcript unavailable; the indexed copy is still readable"
        );
        // An explicit destination identifies a checkout fork. Snapshot its
        // source tab's visible name before starting a new provider session.
        let custom_title = if !fork {
            name
        } else if directory.is_none() {
            None
        } else if let Some(source) = existing {
            let live = surfaces.get(&source.id).map(|s| s.program.info().title);
            Some(source.display_title(live.unwrap_or_default()))
        } else {
            name.or(topic)
        };
        let directory = directory.or(cwd).context("missing working directory")?;
        ensure!(
            Path::new(&directory).is_absolute() && Path::new(&directory).is_dir(),
            "Working directory missing: {directory}"
        );
        let number = tab
            .filter(|_| !fork)
            .unwrap_or_else(|| saved.next_surface.max(1));
        let surface = SurfaceId(number);
        // Close acknowledges the stop request before the detached process
        // has released its socket, writer and thread lock. Resume reuses
        // this tab number and must never attach to that retiring owner.
        if tab == Some(number) && !fork {
            ensure!(
                !saved.surfaces.iter().any(|s| s.id == surface),
                "archived tab number already in use"
            );
            crate::session::wait_for_stop(&self.folder, surface)?;
        }
        let record = SavedSurface {
            id: surface,
            kind: if agent == "codex" {
                SurfaceKind::Codex
            } else {
                SurfaceKind::Claude
            },
            scope: Some(self.work.launch_scope(&directory)?),
            directory,
            title: String::new(),
            custom_title: custom_title.filter(|name| !name.is_empty()),
            agent_session: if !fork {
                Some(id.into())
            } else if agent == "claude" {
                Agent::Claude.new_session()
            } else {
                None
            },
            codex_link: (fork && agent == "codex").then_some(CodexLink::Waiting),
            opened_at: agents::now(),
            ended_at: None,
            forked_from: fork.then(|| key.into()),
            resumed: !fork,
        };
        self.start_and_announce(&mut surfaces, saved, &record)
            .map(Reply::Opened)
    }
}

fn terms(text: &str) -> anyhow::Result<String> {
    ensure!(text.len() <= 512, "Search is limited to 512 bytes");
    Ok(text
        .split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .map(|w| format!("\"{}\"*", w.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND "))
}

const FIELDS: &str = "s.key,s.agent,s.directory,coalesce(nullif(s.name,''),nullif(s.title,''),s.first_prompt,s.agent),s.updated,s.tab,s.path,s.closed";

/// A conversation's title and folder, if it is indexed.
pub(super) fn label(
    db: &Connection,
    key: &str,
) -> anyhow::Result<Option<(Option<String>, Option<String>)>> {
    Ok(db
        .prepare_cached(
            "SELECT coalesce(nullif(name,''),nullif(title,''),nullif(first_prompt,'')),directory
            FROM sessions WHERE key=?1",
        )?
        .query_row([key], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?)
}

fn native_file(path: &str) -> bool {
    Path::new(path)
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file())
}

fn transcript_available(row: &rusqlite::Row<'_>) -> rusqlite::Result<bool> {
    Ok(row
        .get::<_, Option<String>>(6)?
        .is_some_and(|path| native_file(&path)))
}

// Keep filtering independent of the filesystem. Only the recently closed
// filter needs to inspect native files before pagination.
fn indexed_summary(
    row: &rusqlite::Row<'_>,
    active: &Active,
    registry: &projects::Registry,
) -> rusqlite::Result<Summary> {
    let key: String = row.get(0)?;
    let directory = row.get::<_, Option<String>>(2)?.unwrap_or_default();
    let project = registry.project_in(&directory).map(|p| p.id.clone());
    Ok(Summary {
        open: active.get(&key).copied(),
        key,
        icon: if row.get::<_, String>(1)? == "claude" {
            SurfaceIcon::ClaudeCode
        } else {
            SurfaceIcon::Codex
        },
        title: row.get(3)?,
        directory,
        project,
        updated: row.get(4)?,
        imported: row.get::<_, Option<u64>>(5)?.is_none(),
        available: false,
        excerpt: String::new(),
        hit: 0,
    })
}

impl Archive {
    fn search(
        &self,
        db: &Connection,
        active: &Active,
        registry: &projects::Registry,
        query: &Query,
    ) -> anyhow::Result<Results> {
        let expression = terms(&query.text)?;
        let mut statement=db.prepare(&format!("WITH hits AS (
            SELECT m.key,max(m.id) AS hit FROM words JOIN messages m ON m.id=words.rowid
            WHERE words MATCH ?1 AND m.role!='Image' AND (?2 OR m.role!='Tool') GROUP BY m.key)
            SELECT {FIELDS},coalesce(h.hit,0) FROM sessions s LEFT JOIN hits h ON h.key=s.key
            WHERE (?3='' OR h.hit IS NOT NULL OR instr(lower(coalesce(s.name,'')||' '||coalesce(s.title,'')||' '||coalesce(s.first_prompt,'')||' '||s.key),lower(?3))>0)
            ORDER BY CASE WHEN ?4 THEN s.closed ELSE s.updated END DESC,s.key"))?;
        let recent = query.state == Filter::RecentlyClosed;
        let mut matches = statement.query(params![
            if expression.is_empty() {
                "\"\""
            } else {
                &expression
            },
            query.tools,
            query.text.trim(),
            recent
        ])?;
        let mut skip = query.offset;
        let mut rows = Vec::new();
        let mut more = false;
        while let Some(row) = matches.next()? {
            let mut item = indexed_summary(row, active, registry)?;
            if query
                .project
                .as_deref()
                .is_some_and(|scope| scope != item.project.as_deref().unwrap_or(GENERAL))
                || query.agent.is_some_and(|icon| icon != item.icon)
            {
                continue;
            }
            match query.state {
                Filter::Open if item.open.is_none() => continue,
                Filter::Archived | Filter::RecentlyClosed if item.open.is_some() => continue,
                Filter::RecentlyClosed => {
                    let Some(closed) = row.get::<_, Option<u64>>(7)? else {
                        continue;
                    };
                    if !transcript_available(row)? {
                        continue;
                    }
                    item.updated = closed;
                }
                _ => {}
            }
            if skip != 0 {
                skip -= 1;
                continue;
            }
            if rows.len() == PAGE {
                more = true;
                break;
            }
            item.available = recent || transcript_available(row)?;
            item.hit = row.get(8)?;
            if item.hit != 0 {
                item.excerpt=db.query_row("SELECT snippet(words,0,char(1),char(2),'...',18) FROM words WHERE rowid=?1 AND words MATCH ?2",params![item.hit,expression],|row|row.get(0))?;
            }
            rows.push(item);
        }
        Ok(Results {
            rows,
            more,
            indexing: self.progress.busy.load(Ordering::Relaxed),
            errors: self.progress.errors.load(Ordering::Relaxed),
        })
    }
}

fn read(
    db: &Connection,
    active: &Active,
    registry: &projects::Registry,
    key: &str,
    from: i64,
    backwards: bool,
    tools: bool,
) -> anyhow::Result<Conversation> {
    let (summary, parent) = db.query_row(
        &format!("SELECT {FIELDS},s.parent FROM sessions s WHERE key=?1"),
        [key],
        |row| {
            let mut summary = indexed_summary(row, active, registry)?;
            summary.available = transcript_available(row)?;
            Ok((summary, row.get(8)?))
        },
    )?;
    let mut branches =
        db.prepare("SELECT key FROM sessions WHERE parent=?1 ORDER BY updated DESC LIMIT 50")?;
    let children = branches
        .query_map([key], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let order = if backwards {
        "id<?2 ORDER BY id DESC"
    } else {
        "id>=?2 ORDER BY id"
    };
    let mut statement=db.prepare(&format!("SELECT id,role,body FROM messages WHERE key=?1 AND (?3 OR role!='Tool') AND {order} LIMIT 24"))?;
    let mut messages = statement
        .query_map(params![key, from, tools], |row| {
            Ok(Message {
                id: row.get(0)?,
                role: row.get(1)?,
                text: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if backwards {
        messages.reverse();
    }
    let exists = |id: i64, operator: &str| {
        db.query_row(&format!("SELECT EXISTS(SELECT 1 FROM messages WHERE key=?1 AND (?3 OR role!='Tool') AND id{operator}?2)"),params![key,id,tools],|row|row.get::<_,bool>(0))
    };
    let earlier = messages
        .first()
        .map(|m| exists(m.id, "<"))
        .transpose()?
        .unwrap_or(false);
    let later = messages
        .last()
        .map(|m| exists(m.id, ">"))
        .transpose()?
        .unwrap_or(false);
    Ok(Conversation {
        summary,
        messages,
        earlier,
        later,
        parent,
        children,
        working: None,
    })
}

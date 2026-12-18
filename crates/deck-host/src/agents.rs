//! What the host knows about each agent CLI it runs in a terminal: its
//! name, where its program is, and how to start a session so that a restart
//! resumes it.
//!
//! Claude Code takes a session id at start (`--session-id`), so the host
//! picks one and resumes it with `--resume`. Codex picks its own; the host
//! matches the id in its terminal title to a session file in the same
//! working folder and resumes it with `codex resume`.

use std::io::{BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::state::CodexLink;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Agent {
    Claude,
    Codex,
}

impl Agent {
    /// The agent a terminal's program is, by its name alone.
    pub(crate) fn of(program: &str) -> Option<Self> {
        let stem = Path::new(program).file_stem()?.to_str()?;
        if stem.eq_ignore_ascii_case("claude") {
            Some(Self::Claude)
        } else if stem.eq_ignore_ascii_case("codex") {
            Some(Self::Codex)
        } else {
            None
        }
    }

    /// The session id to record when the surface opens, for an agent that
    /// takes one at start.
    pub(crate) fn new_session(self) -> Option<String> {
        match self {
            Self::Claude => Some(uuid::Uuid::new_v4().to_string()),
            Self::Codex => None,
        }
    }

    /// The arguments that start or resume the session, after the surface's
    /// own arguments for Claude Code and before them for Codex, whose
    /// `resume` is a subcommand.
    pub(crate) fn session_arguments(
        self,
        session: Option<&str>,
        restoring: bool,
    ) -> SessionArguments {
        match (self, session) {
            (Self::Claude, Some(session)) => {
                // A session never sent a message has no transcript, and
                // --resume would refuse it; it starts again under its id.
                let flag = if restoring && claude_session_exists(session) {
                    "--resume"
                } else {
                    "--session-id"
                };
                SessionArguments::After(vec![flag.to_owned(), session.to_owned()])
            }
            (Self::Codex, Some(session)) if restoring => {
                SessionArguments::Before(vec!["resume".to_owned(), session.to_owned()])
            }
            // A per-invocation setting leaves every other Codex untouched.
            // Single quotes in TOML survive a Windows .cmd launcher.
            (Self::Codex, None) => SessionArguments::Before(vec![
                "-c".to_owned(),
                "tui.terminal_title=['spinner','thread-name','thread-id']".to_owned(),
            ]),
            _ => SessionArguments::After(Vec::new()),
        }
    }
}

/// A Codex title starts with the id alone, then has a spinner and
/// eventually a task name before it. The TUI shortens UUIDs to 29
/// characters and three dots. Never use a shorter arbitrary suffix.
pub(crate) fn codex_title(title: &str) -> Option<(&str, &str)> {
    let (label, token) = title.rsplit_once(' ').unwrap_or(("", title));
    let prefix = token.strip_suffix("...").unwrap_or(token);
    if !valid_prefix(prefix) {
        return None;
    }
    Some((label.trim_end_matches(" |"), prefix))
}

fn valid_prefix(prefix: &str) -> bool {
    (29..=36).contains(&prefix.len())
        && prefix.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

pub(crate) enum SessionArguments {
    Before(Vec<String>),
    After(Vec<String>),
}

/// Whether Claude Code has a transcript for a session, which `--resume`
/// needs.
pub(crate) fn claude_session_exists(session: &str) -> bool {
    let Some(projects) = claude_projects() else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(&projects) else {
        return false;
    };
    let file_name = format!("{session}.jsonl");
    entries
        .filter_map(Result::ok)
        .any(|entry| entry.path().join(&file_name).is_file())
}

pub(crate) fn claude_projects() -> Option<PathBuf> {
    home_folder("CLAUDE_CONFIG_DIR", ".claude").map(|dir| dir.join("projects"))
}

/// Codex's session files: under `CODEX_HOME` when set, else `~/.codex`.
pub(crate) fn codex_sessions_dir() -> Option<PathBuf> {
    home_folder("CODEX_HOME", ".codex").map(|dir| dir.join("sessions"))
}

/// A resumed conversation may have started long before this tab opened.
/// Check its UUID across all days without parsing unrelated transcripts.
pub(crate) fn codex_session_exists(root: &Path, session: &str) -> bool {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .any(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().is_some_and(|ext| ext == "jsonl")
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.contains(session))
        })
}

fn home_folder(override_variable: &str, default_name: &str) -> Option<PathBuf> {
    std::env::var_os(override_variable)
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|home| Path::new(&home).join(default_name))
        })
}

/// How long after a Codex tab's program starts its session may start: Codex
/// records the session when the program starts, measured at 1.7 s after the
/// tab opened on macOS; the rest is room for a slow machine. A session that
/// starts later (one from `/new`, or a `codex` run from a shell) is not the
/// tab's.
const SESSION_START_WINDOW_MS: u64 = 10_000;

/// A Codex tab that has no session yet, as `link_codex_sessions` sees it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UnlinkedCodexTab<'a> {
    pub(crate) directory: &'a str,
    pub(crate) link: Option<&'a CodexLink>,
    /// When its program started, in Unix seconds.
    pub(crate) opened_at: u64,
    /// When its program exited, if it has.
    pub(crate) ended_at: Option<u64>,
}

/// Which Codex session belongs to each of `tabs`, in their order, among the
/// sessions in `sessions` that `claimed` does not hold.
///
/// A session must match the tab's folder and thread id prefix. Only legacy
/// state without a title link uses start time instead. Such a session must
/// start within `SESSION_START_WINDOW_MS` of the program and before it ends. A
/// tab is linked only to a session that no other tab here could own, and only
/// when it has exactly one such session; linking one tab can settle another,
/// so this repeats until nothing changes. Nothing is linked among tabs and
/// sessions that fit one another when they hold more sessions than tabs,
/// since one of those sessions is no tab's (`groups_with_strays`).
/// Everything else stays unlinked: two tabs opened in one folder moments
/// apart, whose sessions both fit both, are not guessed at, and keep looking
/// as more sessions appear.
///
/// Codex files sessions by day (`sessions/YYYY/MM/DD/rollout-*.jsonl`), and
/// each file's first line is a `session_meta` record with the session's id,
/// folder and start time. The file itself appears only at the session's
/// first message, so its own times say nothing about when the session
/// started.
pub(crate) fn link_codex_sessions(
    sessions: &Path,
    tabs: &[UnlinkedCodexTab<'_>],
    claimed: &[String],
) -> Vec<Option<String>> {
    let mut links = vec![None; tabs.len()];
    // Until a title arrives, a scan cannot link these tabs. Avoid walking
    // the transcript tree under the saved-state lock on every saver tick.
    if tabs
        .iter()
        .all(|tab| matches!(tab.link, Some(CodexLink::Waiting)))
    {
        return links;
    }
    let metas: Vec<CodexSessionMeta> = session_files_near(sessions, tabs)
        .into_iter()
        // New tabs know the start of the UUID in rollout-...-<id>.jsonl.
        // Do not open every other session in the folder on each save.
        .filter(|path| tabs.iter().any(|tab| match tab.link {
            None => true,
            Some(CodexLink::Waiting) => false,
            Some(CodexLink::Prefix(prefix)) => path.file_name().and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(prefix)),
        }))
        .filter_map(|path| read_codex_session_meta(&path))
        .filter(|meta| !claimed.contains(&meta.id))
        .collect();
    let fits = |tab: &UnlinkedCodexTab<'_>, meta: &CodexSessionMeta| {
        // The title can arrive after the first search. Until then no
        // session is evidence for this tab, even if it is the only one.
        match tab.link {
            Some(CodexLink::Waiting) => return false,
            Some(CodexLink::Prefix(prefix)) => {
                return valid_prefix(prefix)
                    && meta.id.starts_with(prefix)
                    && uuid::Uuid::try_parse(&meta.id).is_ok()
                    && same_folder(&meta.directory, tab.directory);
            }
            None => {} // Legacy state only.
        }
        // Saturating: the times come from the saved state, a file on disk.
        let opened_ms = tab.opened_at.saturating_mul(1000);
        // `opened_at` is truncated to the second, so the program started
        // within the second after it; the session no earlier than that.
        let latest = opened_ms.saturating_add(1000 + SESSION_START_WINDOW_MS);
        let latest = tab.ended_at.map_or(latest, |ended_at| {
            latest.min(ended_at.saturating_mul(1000).saturating_add(999))
        });
        same_folder(&meta.directory, tab.directory)
            && meta.started_at_ms >= opened_ms
            && meta.started_at_ms <= latest
    };
    let fit: Vec<Vec<bool>> = tabs
        .iter()
        .map(|tab| metas.iter().map(|meta| fits(tab, meta)).collect())
        .collect();
    let blocked = groups_with_strays(&fit, metas.len());
    let mut taken = vec![false; metas.len()];
    loop {
        // Every link of a pass is decided from the state at its start, so
        // the order the tabs come in never changes the result. Links made in
        // one pass cannot collide: a session exclusive to a tab fits no other
        // unlinked tab.
        let mut found = Vec::new();
        for (tab_index, tab_fit) in fit.iter().enumerate() {
            if links[tab_index].is_some() || blocked[tab_index] {
                continue;
            }
            // The sessions only this tab, of the tabs still unlinked, could own.
            let exclusive: Vec<usize> = (0..metas.len())
                .filter(|&meta_index| !taken[meta_index] && tab_fit[meta_index])
                .filter(|&meta_index| {
                    fit.iter().enumerate().all(|(other_index, other_fit)| {
                        other_index == tab_index
                            || links[other_index].is_some()
                            || !other_fit[meta_index]
                    })
                })
                .collect();
            if let [only] = exclusive[..] {
                found.push((tab_index, only));
            }
        }
        if found.is_empty() {
            return links;
        }
        for (tab_index, meta_index) in found {
            taken[meta_index] = true;
            links[tab_index] = Some(metas[meta_index].id.clone());
        }
    }
}

/// Which tabs (rows of `fit`, a column per session) belong to a group that
/// holds more sessions than tabs. A group is the tabs and sessions joined by
/// fitting one another; with more sessions than tabs, at least one of its
/// sessions was started by no tab here (a `codex` run from a shell, a
/// `/new`), and there is no telling which, so nothing in it may be linked:
/// linking by exclusion assumes every session belongs to some tab.
fn groups_with_strays(fit: &[Vec<bool>], sessions: usize) -> Vec<bool> {
    // Union-find over tabs (0..tabs) and sessions (tabs..tabs + sessions).
    fn root(parent: &mut [usize], mut node: usize) -> usize {
        while parent[node] != node {
            parent[node] = parent[parent[node]];
            node = parent[node];
        }
        node
    }
    let tabs = fit.len();
    let mut parent: Vec<usize> = (0..tabs + sessions).collect();
    for (tab, row) in fit.iter().enumerate() {
        for (session, &fits) in row.iter().enumerate() {
            if fits {
                let (a, b) = (root(&mut parent, tab), root(&mut parent, tabs + session));
                parent[a] = b;
            }
        }
    }
    let mut tab_count = vec![0_usize; tabs + sessions];
    let mut session_count = vec![0_usize; tabs + sessions];
    for node in 0..tabs + sessions {
        let group = root(&mut parent, node);
        if node < tabs {
            tab_count[group] += 1;
        } else {
            session_count[group] += 1;
        }
    }
    (0..tabs)
        .map(|tab| {
            let group = root(&mut parent, tab);
            session_count[group] > tab_count[group]
        })
        .collect()
}

/// The session files in the day folders that can hold a session one of
/// `tabs` started: Codex files a session under the day it started, and a
/// tab's starts within seconds of its opening, so only the days around each
/// opening are read, never every day since. That keeps the cost flat while
/// a tab stays unlinked for weeks: the saver runs this every few seconds,
/// and each file's first line is tens of kilobytes.
///
/// Folders are chosen by their names (`YYYY/MM/DD`), never their
/// modification times: a folder's time changes only when its own entries
/// do, so a year folder keeps the time its first month was made. The day
/// on each side covers Codex naming folders by local date and `opened_at`
/// being UTC.
fn session_files_near(sessions: &Path, tabs: &[UnlinkedCodexTab<'_>]) -> Vec<PathBuf> {
    const DAY: u64 = 24 * 60 * 60;
    let latest_start = SESSION_START_WINDOW_MS.div_ceil(1000) + 1;
    // The first and last day (year, month, day) each tab's session can be
    // filed under.
    let ranges: Vec<_> = tabs
        .iter()
        .map(|tab| {
            (
                civil_date(tab.opened_at.saturating_sub(DAY)),
                civil_date(tab.opened_at.saturating_add(latest_start + DAY)),
            )
        })
        .collect();
    let mut files = Vec::new();
    for (year, year_path) in numbered_folders(sessions) {
        if !ranges
            .iter()
            .any(|(first, last)| (first.0..=last.0).contains(&year))
        {
            continue;
        }
        for (month, month_path) in numbered_folders(&year_path) {
            if !ranges.iter().any(|(first, last)| {
                ((first.0, first.1)..=(last.0, last.1)).contains(&(year, month))
            }) {
                continue;
            }
            for (day, day_path) in numbered_folders(&month_path) {
                if !ranges
                    .iter()
                    .any(|(first, last)| (*first..=*last).contains(&(year, month, day)))
                {
                    continue;
                }
                let Ok(entries) = std::fs::read_dir(&day_path) else {
                    continue;
                };
                files.extend(
                    entries
                        .filter_map(Result::ok)
                        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                        .map(|entry| entry.path())
                        .filter(|path| {
                            path.extension()
                                .is_some_and(|extension| extension == "jsonl")
                        }),
                );
            }
        }
    }
    files
}

/// The subfolders whose names are numbers, with those numbers.
fn numbered_folders(folder: &Path) -> Vec<(u32, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let number = entry.file_name().to_str()?.parse().ok()?;
            Some((number, entry.path()))
        })
        .collect()
}

/// The UTC calendar date of a Unix time, as (year, month, day): Howard
/// Hinnant's `civil_from_days`.
pub(crate) fn civil_date(seconds: u64) -> (u32, u32, u32) {
    let days = i64::try_from(seconds / 86_400).unwrap_or(0) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let to_u32 = |value: i64| u32::try_from(value).unwrap_or(0);
    (to_u32(year), to_u32(month), to_u32(day))
}

struct CodexSessionMeta {
    id: String,
    directory: String,
    /// When the session started, from its own record, in Unix milliseconds.
    started_at_ms: u64,
}

/// A session file's `session_meta`, or `None` for a file that is not one or
/// lacks a field it needs (a Codex that writes another layout): such a
/// session is never linked, which loses the link, never the session.
fn read_codex_session_meta(path: &Path) -> Option<CodexSessionMeta> {
    // Match the archive's record limit. Read one extra byte so an oversized
    // line that happens to start with valid JSON is still rejected.
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    let file = std::fs::File::open(path).ok()?;
    let mut first_line = String::new();
    BufReader::new(file.take(MAX_BYTES + 1))
        .read_line(&mut first_line)
        .ok()?;
    if first_line.len() as u64 > MAX_BYTES {
        return None;
    }
    let record: serde_json::Value = serde_json::from_str(&first_line).ok()?;
    if record.get("type")?.as_str()? != "session_meta" {
        return None;
    }
    let payload = record.get("payload")?;
    // The payload's timestamp is when the session started; the record's own
    // is when the file was written, at the first message.
    let started_at_ms = payload
        .get("timestamp")
        .and_then(serde_json::Value::as_str)
        .and_then(utc_timestamp_ms);
    let Some(started_at_ms) = started_at_ms else {
        // Once per host run: a Codex that writes another layout would stop
        // every Codex tab resuming, and the saver reads these every few
        // seconds.
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(
                file = %path.display(),
                "a Codex session file has no start time Deck can read, so Codex tabs will not be linked to such sessions or resumed"
            );
        }
        return None;
    };
    Some(CodexSessionMeta {
        id: payload.get("id")?.as_str()?.to_owned(),
        directory: payload.get("cwd")?.as_str()?.to_owned(),
        started_at_ms,
    })
}

/// An RFC 3339 UTC time as Codex writes it (`2026-12-17T01:51:16.724Z`), in
/// Unix milliseconds. Only the `Z` form: anything else is `None`.
fn utc_timestamp_ms(text: &str) -> Option<u64> {
    let text = text.strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut date = date.splitn(3, '-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let (time, fraction) = time.split_once('.').unwrap_or((time, ""));
    let mut time = time.splitn(3, ':').map(str::parse::<u64>);
    let (hour, minute, second) = (time.next()?.ok()?, time.next()?.ok()?, time.next()?.ok()?);
    // RFC 3339's four-digit years: the bound also keeps the arithmetic
    // below from overflowing on a hostile file.
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    // Milliseconds: the first three digits of the fraction, padded.
    let milliseconds = if fraction.is_empty() {
        0
    } else {
        if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        format!("{fraction:0<3}")[..3].parse::<u64>().ok()?
    };
    let days = u64::try_from(days_from_civil(year, month, day)).ok()?;
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) * 1000 + milliseconds)
}

/// Days since 1970-01-01 of a calendar date: Howard Hinnant's
/// `days_from_civil`, the inverse of `civil_date`.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Whether two folder paths name the same folder, ignoring case and
/// separator spelling on Windows, where Codex may report `c:\` for `C:\`.
fn same_folder(first: &str, second: &str) -> bool {
    let normalize = |path: &str| {
        let trimmed = path.trim_end_matches(['\\', '/']);
        if cfg!(windows) {
            // Registered projects use canonical paths. The CLI can omit
            // the extended path prefix when reporting its working folder.
            deck_protocol::paths::display_path(trimmed)
                .replace('/', "\\")
                .to_lowercase()
        } else {
            trimmed.to_owned()
        }
    };
    normalize(first) == normalize(second)
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn restart_requires_the_linked_codex_transcript_even_outside_the_current_day() {
        let folder = tempfile::tempdir().unwrap();
        let day = folder.path().join("2025/12/31");
        std::fs::create_dir_all(&day).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        std::fs::write(day.join(format!("rollout-test-{id}.jsonl")), "").unwrap();
        assert!(codex_session_exists(folder.path(), &id));
        assert!(!codex_session_exists(
            folder.path(),
            &uuid::Uuid::new_v4().to_string()
        ));
    }

    #[test]
    fn of_matches_the_program_by_name_only() {
        assert_eq!(Agent::of("claude"), Some(Agent::Claude));
        // A backslash separates folders only on Windows.
        let installed = if cfg!(windows) {
            r"C:\Users\someone\.local\bin\claude.exe"
        } else {
            "/home/someone/.local/bin/claude"
        };
        assert_eq!(Agent::of(installed), Some(Agent::Claude));
        assert_eq!(Agent::of("CODEX.EXE"), Some(Agent::Codex));
        assert_eq!(Agent::of("claude-desktop"), None);
        assert_eq!(Agent::of("powershell.exe"), None);
    }

    /// A Unix time in milliseconds as Codex writes it:
    /// `2026-12-17T01:51:16.724Z`.
    fn codex_timestamp(ms: u64) -> String {
        let seconds = ms / 1000;
        let (year, month, day) = civil_date(seconds);
        let of_day = seconds % 86_400;
        format!(
            "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
            of_day / 3600,
            of_day / 60 % 60,
            of_day % 60,
            ms % 1000
        )
    }

    /// A Codex session file as Codex writes it, for a session that started
    /// at `started_at_ms` and was written now, at its first message.
    pub(crate) fn write_session(sessions: &Path, id: &str, directory: &str, started_at_ms: u64) {
        let (year, month, day) = civil_date(started_at_ms / 1000);
        let day = sessions
            .join(year.to_string())
            .join(format!("{month:02}"))
            .join(format!("{day:02}"));
        std::fs::create_dir_all(&day).unwrap();
        let record = serde_json::json!({
            "timestamp": codex_timestamp(now() * 1000),
            "type": "session_meta",
            "payload": { "id": id, "cwd": directory, "timestamp": codex_timestamp(started_at_ms) },
        });
        std::fs::write(
            day.join(format!("rollout-{id}.jsonl")),
            format!("{record}\n"),
        )
        .unwrap();
    }

    fn tab(directory: &str, opened_at: u64) -> UnlinkedCodexTab<'_> {
        UnlinkedCodexTab {
            directory,
            link: None,
            opened_at,
            ended_at: None,
        }
    }

    #[test]
    fn utc_timestamp_ms_reads_codex_timestamps_only() {
        // The session in a real rollout: its tab opened at 1_797_472_275.
        assert_eq!(
            utc_timestamp_ms("2026-12-17T01:51:16.724Z"),
            Some(1_797_472_276_724)
        );
        assert_eq!(utc_timestamp_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            utc_timestamp_ms("2000-02-29T12:00:00.5Z"),
            Some(951_825_600_500)
        );
        for refused in [
            "2026-12-17T01:51:16.724+01:00",
            "2026-12-17 01:51:16Z",
            "2026-13-01T00:00:00Z",
            "2026-12-17T01:51:16.7x4Z",
            "1969-12-31T23:59:59Z",
            // Years past RFC 3339's four digits: the first overflows the
            // millisecond arithmetic.
            "9999999999999999-01-01T00:00:00Z",
            "584554051-01-01T00:00:00Z",
            "",
        ] {
            assert_eq!(utc_timestamp_ms(refused), None, "{refused}");
        }
        assert_eq!(
            codex_timestamp(1_797_472_276_724),
            "2026-12-17T01:51:16.724Z"
        );
    }

    #[test]
    fn a_tab_takes_the_session_that_started_with_it_in_its_folder() {
        let sessions = tempfile::tempdir().unwrap();
        let opened_at = now().saturating_sub(60);
        let start = opened_at * 1000 + 1700;
        let folder = if cfg!(windows) {
            r"\\?\C:\work\deck"
        } else {
            "/work/deck"
        };
        let reported = if cfg!(windows) {
            r"c:\work\deck\"
        } else {
            "/work/deck/"
        };
        write_session(sessions.path(), "other-folder", "/elsewhere", start);
        write_session(sessions.path(), "claimed", folder, start);
        write_session(sessions.path(), "before", folder, opened_at * 1000 - 1);
        // A `/new`, or a `codex` run from a shell, half a minute later.
        write_session(sessions.path(), "later", folder, start + 30_000);
        write_session(sessions.path(), "mine", reported, start);
        let links = link_codex_sessions(
            sessions.path(),
            &[tab(folder, opened_at)],
            &["claimed".to_owned()],
        );
        assert_eq!(links, vec![Some("mine".to_owned())]);
    }

    #[test]
    fn two_tabs_opened_moments_apart_wait_until_each_session_is_theirs_alone() {
        // Tabs A and B opened two seconds apart in one folder; each Codex
        // starts its session 1.7 s after its tab opened. B's session fits
        // both tabs' start windows, A's fits only A's.
        let sessions = tempfile::tempdir().unwrap();
        let a_opened = now().saturating_sub(60);
        let b_opened = a_opened + 2;
        let tabs = [tab("/work/deck", a_opened), tab("/work/deck", b_opened)];
        write_session(
            sessions.path(),
            "b-session",
            "/work/deck",
            b_opened * 1000 + 1700,
        );
        // Only B has written its session yet: it could be A's as well, so
        // neither is linked, rather than giving A the wrong conversation.
        assert_eq!(
            link_codex_sessions(sessions.path(), &tabs, &[]),
            vec![None, None]
        );
        write_session(
            sessions.path(),
            "a-session",
            "/work/deck",
            a_opened * 1000 + 1700,
        );
        // A's session can only be A's; with it linked, B's is B's alone.
        assert_eq!(
            link_codex_sessions(sessions.path(), &tabs, &[]),
            vec![Some("a-session".to_owned()), Some("b-session".to_owned())]
        );
        // Also when B comes first, which A's link settles only on a later
        // pass.
        assert_eq!(
            link_codex_sessions(sessions.path(), &[tabs[1], tabs[0]], &[]),
            vec![Some("b-session".to_owned()), Some("a-session".to_owned())]
        );
    }

    #[test]
    fn a_session_fits_from_the_tabs_opening_second_to_eleven_seconds_on() {
        // `opened_at` is truncated, so the program started up to a second
        // later, and its session within the window after that.
        let sessions = tempfile::tempdir().unwrap();
        let opened_at = now().saturating_sub(60);
        let opened_ms = opened_at * 1000;
        write_session(sessions.path(), "at-open", "/work/deck", opened_ms);
        write_session(sessions.path(), "at-end", "/work/deck", opened_ms + 11_000);
        write_session(
            sessions.path(),
            "past-end",
            "/work/deck",
            opened_ms + 11_001,
        );
        let tabs = [tab("/work/deck", opened_at)];
        let link =
            |claimed: &str| link_codex_sessions(sessions.path(), &tabs, &[claimed.to_owned()]);
        assert_eq!(link("at-end"), vec![Some("at-open".to_owned())]);
        assert_eq!(link("at-open"), vec![Some("at-end".to_owned())]);
    }

    #[test]
    fn saved_times_far_off_do_not_overflow() {
        // The tabs' times come from the saved state, a file on disk.
        let sessions = tempfile::tempdir().unwrap();
        let opened_at = now().saturating_sub(60);
        write_session(
            sessions.path(),
            "mine",
            "/work/deck",
            opened_at * 1000 + 1700,
        );
        let tabs = [
            tab("/work/deck", opened_at),
            UnlinkedCodexTab {
                link: None,
                directory: "/work/deck",
                opened_at: u64::MAX,
                ended_at: Some(u64::MAX),
            },
        ];
        assert_eq!(
            link_codex_sessions(sessions.path(), &tabs, &[]),
            vec![Some("mine".to_owned()), None]
        );
    }

    #[test]
    fn only_the_days_around_each_tabs_opening_are_read() {
        let sessions = tempfile::tempdir().unwrap();
        let day = 24 * 60 * 60;
        // Noon UTC, so the window after it stays in its own day.
        let opened_at = (now() / day - 40) * day + day / 2;
        let mut expected = Vec::new();
        for offset in [-2_i64, -1, 0, 1, 2, 30] {
            let at = opened_at.saturating_add_signed(offset * i64::try_from(day).unwrap());
            let id = format!("day{offset}");
            write_session(sessions.path(), &id, "/work/deck", at * 1000);
            if (-1..=1).contains(&offset) {
                expected.push(format!("rollout-{id}.jsonl"));
            }
        }
        let mut read: Vec<String> =
            session_files_near(sessions.path(), &[tab("/work/deck", opened_at)])
                .iter()
                .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
        read.sort();
        expected.sort();
        assert_eq!(read, expected);
    }

    #[test]
    fn a_stray_session_among_the_tabs_links_nothing_whatever_their_order() {
        // A opens at 0 s and B at 5 s in one folder. s1 (1.7 s) fits only A,
        // s2 (6.7 s) both, s3 (14 s) only B: three sessions for two tabs, so
        // one is a shell's `codex` or a `/new`, and which one is unknowable.
        // Linking by exclusion would give A s1 or B s3 depending on which tab
        // came first.
        let sessions = tempfile::tempdir().unwrap();
        let a_opened = now().saturating_sub(60);
        let b_opened = a_opened + 5;
        let a = tab("/work/deck", a_opened);
        let b = tab("/work/deck", b_opened);
        write_session(sessions.path(), "s1", "/work/deck", a_opened * 1000 + 1700);
        write_session(sessions.path(), "s2", "/work/deck", b_opened * 1000 + 1700);
        write_session(
            sessions.path(),
            "s3",
            "/work/deck",
            a_opened * 1000 + 14_000,
        );
        assert_eq!(
            link_codex_sessions(sessions.path(), &[a, b], &[]),
            vec![None, None]
        );
        assert_eq!(
            link_codex_sessions(sessions.path(), &[b, a], &[]),
            vec![None, None]
        );
        // A tab in another folder is not held back by the stray.
        let other = tab("/work/other", a_opened);
        write_session(
            sessions.path(),
            "other",
            "/work/other",
            a_opened * 1000 + 1700,
        );
        assert_eq!(
            link_codex_sessions(sessions.path(), &[a, other, b], &[]),
            vec![None, Some("other".to_owned()), None]
        );
    }

    #[test]
    fn two_tabs_opened_in_the_same_second_stay_unlinked() {
        // Both sessions fit both tabs: there is no telling them apart.
        let sessions = tempfile::tempdir().unwrap();
        let opened_at = now().saturating_sub(60);
        let tabs = [tab("/work/deck", opened_at), tab("/work/deck", opened_at)];
        write_session(
            sessions.path(),
            "first",
            "/work/deck",
            opened_at * 1000 + 1200,
        );
        write_session(
            sessions.path(),
            "second",
            "/work/deck",
            opened_at * 1000 + 1600,
        );
        assert_eq!(
            link_codex_sessions(sessions.path(), &tabs, &[]),
            vec![None, None]
        );
    }

    #[test]
    fn tabs_in_different_folders_never_compete() {
        let sessions = tempfile::tempdir().unwrap();
        let opened_at = now().saturating_sub(60);
        let tabs = [tab("/work/one", opened_at), tab("/work/two", opened_at)];
        write_session(sessions.path(), "two", "/work/two", opened_at * 1000 + 1000);
        write_session(sessions.path(), "one", "/work/one", opened_at * 1000 + 1000);
        assert_eq!(
            link_codex_sessions(sessions.path(), &tabs, &[]),
            vec![Some("one".to_owned()), Some("two".to_owned())]
        );
    }

    #[test]
    fn oversized_metadata_never_claims_a_session() {
        let sessions = tempfile::tempdir().unwrap();
        let path = sessions.path().join("rollout.jsonl");
        let record = r#"{"type":"session_meta","payload":{"id":"mine","cwd":"/work","timestamp":"2026-12-17T01:51:16.724Z"}}"#;
        let mut bytes = record.as_bytes().to_vec();
        bytes.resize(4 * 1024 * 1024 + 1, b' ');
        std::fs::write(&path, &bytes).unwrap();
        assert!(read_codex_session_meta(&path).is_none());
        bytes[record.len()] = b'\n';
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(read_codex_session_meta(&path).unwrap().id, "mine");
    }

    #[test]
    fn a_session_without_a_start_time_is_never_linked() {
        // A Codex that writes another layout loses the link, not the session.
        let sessions = tempfile::tempdir().unwrap();
        let opened_at = now().saturating_sub(60);
        let (year, month, day) = civil_date(opened_at);
        let folder = sessions
            .path()
            .join(year.to_string())
            .join(format!("{month:02}"))
            .join(format!("{day:02}"));
        std::fs::create_dir_all(&folder).unwrap();
        let record = serde_json::json!({
            "type": "session_meta",
            "payload": { "id": "untimed", "cwd": "/work/deck" },
        });
        std::fs::write(folder.join("rollout-untimed.jsonl"), format!("{record}\n")).unwrap();
        assert_eq!(
            link_codex_sessions(sessions.path(), &[tab("/work/deck", opened_at)], &[]),
            vec![None]
        );
    }

    #[test]
    fn civil_date_matches_known_dates() {
        assert_eq!(civil_date(0), (1970, 1, 1));
        assert_eq!(civil_date(951_782_400), (2000, 2, 29));
        // 2026-12-16T22:54:32Z, when this was written.
        assert_eq!(civil_date(1_797_461_672), (2026, 12, 16));
    }

    #[test]
    fn link_codex_sessions_looks_inside_folders_with_old_times() {
        // The year and month folders keep the time they were made, long
        // before the session: the scan must not judge them by it.
        let sessions = tempfile::tempdir().unwrap();
        let opened_at = now().saturating_sub(5);
        write_session(
            sessions.path(),
            "today",
            "/work/deck",
            opened_at * 1000 + 1000,
        );
        let (year, month, _) = civil_date(opened_at);
        let year_folder = sessions.path().join(year.to_string());
        let old = std::time::SystemTime::now() - std::time::Duration::from_hours(30 * 24);
        for path in [year_folder.clone(), year_folder.join(format!("{month:02}"))] {
            std::fs::set_times(&path, std::fs::FileTimes::new().set_modified(old)).unwrap();
        }
        assert_eq!(
            link_codex_sessions(sessions.path(), &[tab("/work/deck", opened_at)], &[]),
            vec![Some("today".to_owned())]
        );
    }
}

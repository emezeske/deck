//! What the host knows about each agent CLI it runs in a terminal: its
//! name, where its program is, and how to start a session so that a restart
//! resumes it.
//!
//! Claude Code takes a session id at start (`--session-id`), so the host
//! picks one and resumes it with `--resume`. Codex picks its own; the host
//! finds it afterwards in Codex's session files, the first one started in
//! the surface's folder after the surface opened, and resumes it with
//! `codex resume`.

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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
            _ => SessionArguments::After(Vec::new()),
        }
    }
}

pub(crate) enum SessionArguments {
    Before(Vec<String>),
    After(Vec<String>),
}

/// Whether Claude Code has a transcript for a session, which `--resume`
/// needs.
fn claude_session_exists(session: &str) -> bool {
    let Some(projects) =
        home_folder("CLAUDE_CONFIG_DIR", ".claude").map(|dir| dir.join("projects"))
    else {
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

/// Codex's session files: under `CODEX_HOME` when set, else `~/.codex`.
pub(crate) fn codex_sessions_dir() -> Option<PathBuf> {
    home_folder("CODEX_HOME", ".codex").map(|dir| dir.join("sessions"))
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

/// The Codex session started in `directory` at or after `opened_at` (Unix
/// seconds), and no later than `ended_at` for a surface whose program has
/// exited, skipping sessions other surfaces have claimed: the earliest,
/// since the surface's own Codex starts its session first.
///
/// Codex files sessions by day (`sessions/YYYY/MM/DD/rollout-*.jsonl`), and
/// each file's first line is a `session_meta` record with the session's id,
/// folder and start time.
pub(crate) fn find_codex_session(
    sessions: &Path,
    directory: &str,
    opened_at: u64,
    ended_at: Option<u64>,
    claimed: &[String],
) -> Option<String> {
    let mut candidates: Vec<(u64, String)> = recent_session_files(sessions, opened_at)
        .into_iter()
        .filter_map(|path| read_codex_session_meta(&path))
        .filter(|meta| {
            meta.started_at + 1 >= opened_at
                && ended_at.is_none_or(|ended_at| meta.started_at <= ended_at)
                && same_folder(&meta.directory, directory)
                && !claimed.contains(&meta.id)
        })
        .map(|meta| (meta.started_at, meta.id))
        .collect();
    candidates.sort();
    candidates.into_iter().next().map(|(_, id)| id)
}

/// The session files in the day folders from the day before `since` on.
/// Folders are chosen by their names (`YYYY/MM/DD`), never their
/// modification times: a folder's time changes only when its own entries
/// do, so a year folder keeps the time its first month was made. The extra
/// day covers Codex naming folders by local date and `since` being UTC.
fn recent_session_files(sessions: &Path, since: u64) -> Vec<PathBuf> {
    let first_day = civil_date(since.saturating_sub(24 * 60 * 60));
    let mut files = Vec::new();
    for (year, year_path) in numbered_folders(sessions) {
        if year < first_day.0 {
            continue;
        }
        for (month, month_path) in numbered_folders(&year_path) {
            if (year, month) < (first_day.0, first_day.1) {
                continue;
            }
            for (day, day_path) in numbered_folders(&month_path) {
                if (year, month, day) < first_day {
                    continue;
                }
                let Ok(entries) = std::fs::read_dir(&day_path) else {
                    continue;
                };
                files.extend(
                    entries
                        .filter_map(Result::ok)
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
        .filter(|entry| entry.path().is_dir())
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
    started_at: u64,
}

fn read_codex_session_meta(path: &Path) -> Option<CodexSessionMeta> {
    let file = std::fs::File::open(path).ok()?;
    let mut first_line = String::new();
    BufReader::new(file).read_line(&mut first_line).ok()?;
    let record: serde_json::Value = serde_json::from_str(&first_line).ok()?;
    if record.get("type")?.as_str()? != "session_meta" {
        return None;
    }
    let payload = record.get("payload")?;
    let started_at = std::fs::metadata(path)
        .ok()?
        .created()
        .unwrap_or(SystemTime::UNIX_EPOCH)
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(CodexSessionMeta {
        id: payload.get("id")?.as_str()?.to_owned(),
        directory: payload.get("cwd")?.as_str()?.to_owned(),
        started_at,
    })
}

/// Whether two folder paths name the same folder, ignoring case and
/// separator spelling on Windows, where Codex may report `c:\` for `C:\`.
fn same_folder(first: &str, second: &str) -> bool {
    let normalize = |path: &str| {
        let trimmed = path.trim_end_matches(['\\', '/']);
        if cfg!(windows) {
            trimmed.replace('/', "\\").to_lowercase()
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

    /// A Codex session file as Codex writes it, started now.
    pub(crate) fn write_session(sessions: &Path, id: &str, directory: &str) {
        let (year, month, day) = civil_date(now());
        let day = sessions
            .join(year.to_string())
            .join(format!("{month:02}"))
            .join(format!("{day:02}"));
        std::fs::create_dir_all(&day).unwrap();
        let record = serde_json::json!({
            "timestamp": "2026-12-16T20:39:03.312Z",
            "type": "session_meta",
            "payload": { "id": id, "cwd": directory },
        });
        std::fs::write(
            day.join(format!("rollout-{id}.jsonl")),
            format!("{record}\n"),
        )
        .unwrap();
    }

    #[test]
    fn find_codex_session_takes_the_unclaimed_session_in_the_folder() {
        let sessions = tempfile::tempdir().unwrap();
        let opened_at = now().saturating_sub(5);
        let folder = if cfg!(windows) {
            r"C:\work\deck"
        } else {
            "/work/deck"
        };
        let reported = if cfg!(windows) {
            r"c:\work\deck\"
        } else {
            "/work/deck/"
        };
        write_session(sessions.path(), "other-folder", "/elsewhere");
        write_session(sessions.path(), "claimed", folder);
        write_session(sessions.path(), "mine", reported);
        let found = find_codex_session(
            sessions.path(),
            folder,
            opened_at,
            None,
            &["claimed".to_owned()],
        );
        assert_eq!(found.as_deref(), Some("mine"));
    }

    #[test]
    fn civil_date_matches_known_dates() {
        assert_eq!(civil_date(0), (1970, 1, 1));
        assert_eq!(civil_date(951_782_400), (2000, 2, 29));
        // 2026-12-16T22:54:32Z, when this was written.
        assert_eq!(civil_date(1_797_461_672), (2026, 12, 16));
    }

    #[test]
    fn find_codex_session_looks_inside_folders_with_old_times() {
        // The year and month folders keep the time they were made, long
        // before the session: the scan must not judge them by it.
        let sessions = tempfile::tempdir().unwrap();
        let (year, month, day) = civil_date(now());
        let folder = sessions
            .path()
            .join(year.to_string())
            .join(format!("{month:02}"))
            .join(format!("{day:02}"));
        std::fs::create_dir_all(&folder).unwrap();
        let record = serde_json::json!({
            "type": "session_meta",
            "payload": { "id": "today", "cwd": "/work/deck" },
        });
        std::fs::write(folder.join("rollout-today.jsonl"), format!("{record}\n")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_hours(30 * 24);
        for path in [
            sessions.path().join(year.to_string()),
            folder.parent().unwrap().to_path_buf(),
        ] {
            std::fs::set_times(&path, std::fs::FileTimes::new().set_modified(old)).unwrap();
        }
        let found = find_codex_session(
            sessions.path(),
            "/work/deck",
            now().saturating_sub(5),
            None,
            &[],
        );
        assert_eq!(found.as_deref(), Some("today"));
    }

    #[test]
    fn find_codex_session_ignores_sessions_from_before_the_surface() {
        let sessions = tempfile::tempdir().unwrap();
        write_session(sessions.path(), "old", "/work/deck");
        let later = now() + 3600;
        assert_eq!(
            find_codex_session(sessions.path(), "/work/deck", later, None, &[]),
            None
        );
    }
}

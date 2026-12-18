//! Read-only diagnostics. A local CLI can read them even with its host down.
//! A paired machine can request bounded text, never a dump or arbitrary path.
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    List,
    Report { id: String, stack: bool },
    Log { host: bool, previous: bool },
}

pub const TEXT_LIMIT: usize = 128 * 1024;
pub const KEEP: usize = 32;

#[must_use]
pub fn valid_id(id: &str) -> bool {
    let mut parts = id.split('-');
    parts
        .next()
        .is_some_and(|n| n.len() == 19 && n.bytes().all(|b| b.is_ascii_digit()))
        && matches!(parts.next(), Some("client" | "host" | "probe" | "test"))
        && parts.next().is_some_and(|n| {
            n.len() <= 10 && n.parse::<u32>().is_ok() && n.bytes().all(|b| b.is_ascii_digit())
        })
        && parts.next().is_none()
}

fn read(path: &Path, limit: usize, tail: bool) -> Result<String> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "expected regular diagnostic file"
    );
    let mut file = File::open(path)?;
    if tail {
        let start = file.metadata()?.len().saturating_sub(limit as u64);
        file.seek(SeekFrom::Start(start))?;
    }
    let mut bytes = Vec::new();
    file.take(limit as u64).read_to_end(&mut bytes)?;
    // Seeking or rotating can split a character. Replacement characters
    // can expand the result beyond the wire limit, so bound it as UTF-8.
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if tail {
        text.drain(..text.ceil_char_boundary(text.len().saturating_sub(limit)));
    } else {
        text.truncate(text.floor_char_boundary(limit));
    }
    Ok(text)
}

impl Request {
    pub fn run(&self) -> Result<String> {
        self.at(&crate::paths::state_dir()?)
    }

    pub fn at(&self, root: &Path) -> Result<String> {
        let directory = match self {
            Self::Log { host: true, .. } => "host",
            Self::Log { host: false, .. } => "client",
            Self::List | Self::Report { .. } => "crashes",
        };
        let folder = root.join(directory);
        if folder.try_exists()? {
            ensure!(
                folder.symlink_metadata()?.is_dir(),
                "expected diagnostic directory"
            );
        }
        match self {
            Self::List => {
                let mut ids = Vec::new();
                if folder.try_exists()? {
                    for entry in fs::read_dir(&folder)? {
                        let file = entry?;
                        let name = file.file_name();
                        if let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".txt"))
                            && valid_id(id)
                            && file.file_type()?.is_file()
                        {
                            ids.push(id.to_owned());
                        }
                    }
                }
                ids.sort_unstable();
                let mut rows = Vec::new();
                for id in ids.iter().rev().take(KEEP) {
                    let path = folder.join(format!("{id}.txt"));
                    let report = match read(&path, 512, false) {
                        Ok(text) => text,
                        Err(_) if !path.try_exists()? => continue,
                        Err(error) => return Err(error),
                    };
                    let mut lines = report.lines();
                    let title = lines.next().unwrap_or("Empty report");
                    let info = lines.next().unwrap_or_default();
                    rows.push(format!("{id}  {title}  {info}"));
                }
                Ok(rows.join("\n"))
            }
            Self::Report { id, stack } => {
                ensure!(valid_id(id), "invalid report id");
                let text = read(&folder.join(format!("{id}.txt")), TEXT_LIMIT, false)
                    .with_context(|| format!("reading report {id}"))?;
                if *stack {
                    let (_, frames) = text
                        .rsplit_once("\nStack\n")
                        .context("no captured stack for this event")?;
                    return Ok(frames.to_owned());
                }
                Ok(text)
            }
            Self::Log { previous, .. } => {
                let role = directory;
                let suffix = if *previous { "previous.log" } else { "log" };
                let name = format!("{role}.{suffix}");
                read(&folder.join(&name), TEXT_LIMIT, true)
                    .with_context(|| format!("reading {name}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_return_only_the_requested_tail() {
        let state = tempfile::tempdir().unwrap();
        let folder = state.path().join("host");
        fs::create_dir(&folder).unwrap();
        let contents = format!("omitted{}", "x".repeat(TEXT_LIMIT));
        fs::write(folder.join("host.previous.log"), contents).unwrap();
        let request = Request::Log {
            host: true,
            previous: true,
        };
        assert_eq!(request.at(state.path()).unwrap(), "x".repeat(TEXT_LIMIT));
        let contents = format!("é{}", "x".repeat(TEXT_LIMIT - 1));
        fs::write(folder.join("host.previous.log"), contents).unwrap();
        let tail = request.at(state.path()).unwrap();
        assert!(tail.len() <= TEXT_LIMIT && tail.ends_with(&"x".repeat(TEXT_LIMIT - 1)));
        #[cfg(unix)]
        {
            let client = state.path().join("client");
            std::os::unix::fs::symlink(&folder, client).unwrap();
            fs::write(folder.join("client.log"), "private").unwrap();
            assert!(
                Request::Log {
                    host: false,
                    previous: false
                }
                .at(state.path())
                .is_err()
            );
        }
    }

    #[test]
    fn only_report_text_is_addressable() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("crashes");
        fs::create_dir(&folder).unwrap();
        let id = "1797571893298029000-client-56";
        fs::write(
            folder.join(format!("{id}.txt")),
            "Native crash\ntime\nStack\ntrace",
        )
        .unwrap();
        fs::write(folder.join(format!("{id}.dmp")), "private").unwrap();
        let stack = |id: &str| {
            Request::Report {
                id: id.into(),
                stack: true,
            }
            .at(root.path())
        };
        assert_eq!(stack(id).unwrap(), "trace");
        for invalid in [
            "../identity.key",
            "x:stream",
            "..\\host",
            &format!("{id}.dmp"),
            &format!("{id}/../{id}"),
        ] {
            assert!(stack(invalid).is_err());
        }
        assert_eq!(
            Request::List.at(root.path()).unwrap(),
            format!("{id}  Native crash  time")
        );
    }
}

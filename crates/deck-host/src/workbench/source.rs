//! A bounded slice of a checkout walk per request. There is no worker
//! left running when a client changes the query or closes the window.
use anyhow::{Context as _, ensure};
use deck_protocol::source::{Hit, Page, Query};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::{Walk, WalkBuilder};
use regex::{Regex, RegexBuilder};
use std::{
    io::Read as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const FILE_LIMIT: u64 = 4 * 1024 * 1024;

fn globs(patterns: &str) -> anyhow::Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        set.add(GlobBuilder::new(pattern).literal_separator(true).build()?);
        if !pattern.contains('/') {
            set.add(
                GlobBuilder::new(&format!("**/{pattern}"))
                    .literal_separator(true)
                    .build()?,
            );
        }
    }
    Ok(set.build()?)
}

pub(super) struct Search {
    root: PathBuf,
    walk: Walk,
    include: GlobSet,
    exclude: GlobSet,
    pattern: Regex,
    file: Option<SourceFile>,
    started: Instant,
}

struct SourceFile {
    path: String,
    text: String,
    offset: usize,
    line: u32,
    previous: String,
}

fn short(text: &str) -> String {
    text[..text.floor_char_boundary(512.min(text.len()))].to_owned()
}

impl SourceFile {
    fn next(&mut self, pattern: &Regex) -> Option<Hit> {
        let rest = &self.text[self.offset..];
        let (line, after) = rest.split_once('\n').unwrap_or((rest, ""));
        self.offset = self.text.len() - after.len();
        self.line += 1;
        let line = line.trim_end_matches('\r');
        let found = pattern.find(line).map(|m| {
            let left = line.floor_char_boundary(m.start().saturating_sub(120));
            let text = short(&line[left..]);
            Hit {
                path: self.path.clone(),
                line: self.line,
                column: u32::try_from(m.start() + 1).expect("file size is bounded"),
                start: m.start() - left,
                end: (m.end() - left).min(text.len()),
                text,
                before: self.previous.clone(),
                after: short(after.lines().next().unwrap_or_default()),
            }
        });
        self.previous = short(line);
        found
    }
}

impl Search {
    pub(super) fn new(root: &Path, q: &Query) -> anyhow::Result<Self> {
        ensure!(
            !q.text.is_empty() && q.text.len() + q.include.len() + q.exclude.len() <= 4096,
            "enter a query and filters under 4096 bytes"
        );
        let mut expression = if q.regex {
            q.text.clone()
        } else {
            regex::escape(&q.text)
        };
        if q.word {
            expression = format!(r"\b(?:{expression})\b");
        }
        let pattern = RegexBuilder::new(&expression)
            .case_insensitive(!q.case)
            .size_limit(2_000_000)
            .build()
            .context("invalid regular expression")?;
        let walk = WalkBuilder::new(root)
            .standard_filters(false)
            .require_git(false)
            .git_ignore(!q.ignored)
            .git_exclude(!q.ignored)
            .git_global(!q.ignored)
            .follow_links(false)
            .filter_entry(|e| !e.file_name().eq_ignore_ascii_case(".git"))
            .build();
        Ok(Self {
            root: root.into(),
            walk,
            include: globs(&q.include)?,
            exclude: globs(&q.exclude)?,
            pattern,
            file: None,
            started: Instant::now(),
        })
    }

    fn load(&self, path: &Path) -> anyhow::Result<Option<SourceFile>> {
        let relative = path.strip_prefix(&self.root)?;
        if (!self.include.is_empty() && !self.include.is_match(relative))
            || self.exclude.is_match(relative)
        {
            return Ok(None);
        }
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= FILE_LIMIT,
            "not a small regular file"
        );
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(FILE_LIMIT + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= FILE_LIMIT, "file grew");
        if bytes.contains(&0) {
            return Ok(None);
        }
        let Ok(text) = String::from_utf8(bytes) else {
            return Ok(None);
        };
        Ok(Some(SourceFile {
            path: relative.to_str().context("non-UTF-8 name")?.to_owned(),
            text,
            offset: 0,
            line: 0,
            previous: String::new(),
        }))
    }

    pub(super) fn page(&mut self) -> anyhow::Result<Page> {
        ensure!(
            self.started.elapsed() < Duration::from_secs(90),
            "search timed out, narrow the filters"
        );
        let mut page = Page::default();
        let start = Instant::now();
        while page.hits.len() < 64 && start.elapsed() < Duration::from_millis(90) {
            if let Some(file) = &mut self.file
                && file.offset < file.text.len()
            {
                if let Some(hit) = file.next(&self.pattern) {
                    page.hits.push(hit);
                }
                continue;
            }
            self.file = None;
            let Some(entry) = self.walk.next() else {
                return Ok(page);
            };
            match entry {
                Ok(e) if e.file_type().is_some_and(|kind| kind.is_file()) => {
                    match self.load(e.path()) {
                        Ok(file) => self.file = file,
                        Err(error) => {
                            tracing::debug!(%error,"skipped source");
                            page.skipped += 1;
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(%error,"walking source");
                    page.skipped += 1;
                }
                Ok(_) => {}
            }
        }
        page.more = true;
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_filters_columns_and_continuations() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for dir in [".git", ".github", "sub"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        for path in [
            ".git/no.rs",
            ".github/yes.rs",
            "ignored.rs",
            "sub/test.rs",
            "sub/work.rs",
            "other.h",
        ] {
            std::fs::write(root.join(path), "a\r\n\té TeSt tests\r\nb").unwrap();
        }
        std::fs::write(root.join(".gitignore"), "ignored.rs").unwrap();
        std::fs::write(root.join("x.rs"), "test\0").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("other.h"), root.join("link.rs")).unwrap();
        let mut query = Query {
            text: "test".into(),
            include: "*.rs".into(),
            exclude: "sub/test.rs".into(),
            word: true,
            ..Query::default()
        };
        let hits = |q: &Query| {
            let mut search = Search::new(root, q).unwrap();
            let mut hits = Vec::new();
            loop {
                let page = search.page().unwrap();
                hits.extend(page.hits);
                if !page.more {
                    return hits;
                }
            }
        };
        let found = hits(&query);
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|h| h.column == 5
            && h.line == 2
            && h.before == "a"
            && h.after == "b"
            && &h.text[h.start..h.end] == "TeSt"));
        query.ignored = true;
        assert_eq!(hits(&query).len(), 3);
        query.case = true;
        assert_eq!(hits(&query), Vec::new());
        query.regex = true;
        query.text = "T.St".into();
        std::fs::write(root.join("many.rs"), "TeSt\n".repeat(170)).unwrap();
        assert_eq!(hits(&query).len(), 173);
        query.text = "[".into();
        assert!(Search::new(root, &query).is_err());
    }
}

//! Plan every page before publishing any file. A retry scans both sides
//! again and skips files whose verified bytes already match.
use super::{C, Directory, Link, Reply, control, copy_path, emit};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::files::{
    CHUNK, COPY_FILES, COPY_PAGE, COPY_PATH_BYTES, CopyEntry, FileCommand as F,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

fn done(link: &mut Link, action: F) -> anyhow::Result<()> {
    ensure!(
        matches!(link.call(C::File(action))?, Reply::Done),
        "expected copy acknowledgment"
    );
    Ok(())
}

fn reserve_path(seen: &mut BTreeSet<String>, path: &str) -> anyhow::Result<()> {
    let folded = path.to_lowercase();
    // A file and a folder can collide on another filesystem. Pages can
    // deliver either one first, and a dry run must catch both orders.
    let parent_is_file = folded
        .match_indices('/')
        .any(|(end, _)| seen.contains(&folded[..end]));
    let has_children = seen
        .range(format!("{folded}/")..)
        .next()
        .is_some_and(|next| {
            next.strip_prefix(&folded)
                .is_some_and(|suffix| suffix.starts_with('/'))
        });
    ensure!(
        !parent_is_file && !has_children && seen.insert(folded),
        "duplicate or case-conflicting path {path}"
    );
    Ok(())
}

fn send(
    source: &mut Link,
    destination: &mut Link,
    input: CopyEntry,
    output: CopyEntry,
) -> anyhow::Result<()> {
    let mut remaining = input.size;
    done(source, F::CopyRead(input))?;
    done(destination, F::CopyWrite(output))?;
    loop {
        let Reply::Chunk(bytes) = source.call(C::File(F::Next))? else {
            bail!("expected file data")
        };
        ensure!(
            bytes.len() as u64 == remaining.min(CHUNK as u64),
            "invalid chunk size"
        );
        remaining -= bytes.len() as u64;
        if !bytes.is_empty() {
            done(destination, F::Append(bytes))?;
        }
        if remaining == 0 {
            break;
        }
    }
    done(destination, F::Finish)
}

pub(super) fn run(
    json: bool,
    directory: &Directory,
    default: impl Fn() -> anyhow::Result<String>,
    from: &str,
    to: &str,
    dry_run: bool,
) -> anyhow::Result<()> {
    let endpoint = |arg: &str| -> anyhow::Result<_> {
        let (machine, path) = arg.split_once(':').unwrap_or(("local", arg));
        let (root, path) = copy_path(path);
        let project = match root {
            Some(id) => control::copy_folder(id).context("invalid copy root")?,
            None => directory.project(&default()?)?.clone(),
        };
        let path = path
            .trim_start_matches("./")
            .trim_end_matches('/')
            .replace('\\', "/");
        ensure!(!path.is_empty(), "expected a path inside the copy root");
        Ok((machine.to_owned(), project, path))
    };
    let (from, src, input) = endpoint(from)?;
    let (to, dst, output) = endpoint(to)?;
    ensure!(from == "local" || to == "local", "one side must be local");
    let mut source = Link::target(directory, &from)?;
    let mut destination = Link::target(directory, &to)?;
    done(
        &mut source,
        F::CopyStart {
            project: src,
            source: Some(input.clone()),
        },
    )?;
    done(
        &mut destination,
        F::CopyStart {
            project: dst,
            source: None,
        },
    )?;
    let mut seen = BTreeSet::new();
    let mut path_bytes = 0;
    let mut todo = Vec::new();
    loop {
        let Reply::Copies { entries, more } = source.call(C::File(F::CopyPage))? else {
            bail!("expected copy page")
        };
        ensure!(
            !entries.is_empty() && entries.len() <= COPY_PAGE,
            "invalid copy page"
        );
        let mut originals = BTreeMap::new();
        let mut page = Vec::new();
        for entry in entries {
            let suffix = entry
                .path
                .strip_prefix(&input)
                .filter(|s| s.is_empty() || s.starts_with('/'))
                .context("unexpected source path")?;
            let path = format!("{output}{suffix}");
            reserve_path(&mut seen, &path)?;
            path_bytes += path.len() + entry.path.len();
            ensure!(
                seen.len() <= COPY_FILES && path_bytes <= 2 * COPY_PATH_BYTES,
                "copy manifest too large"
            );
            page.push(CopyEntry {
                path: path.clone(),
                ..entry.clone()
            });
            originals.insert(path, entry);
        }
        let Reply::Copies {
            entries,
            more: false,
        } = destination.call(C::File(F::CopyPlan(page)))?
        else {
            bail!("expected copy plan")
        };
        for output in entries {
            let input = originals
                .remove(&output.path)
                .context("unexpected copy target")?;
            ensure!(
                input.digest == output.digest
                    && input.size == output.size
                    && input.executable == output.executable,
                "copy plan changed"
            );
            todo.push((input, output));
        }
        if !more {
            break;
        }
    }
    let mut lines = Vec::new();
    for (input, output) in todo {
        let path = output.path.clone();
        if !dry_run {
            send(&mut source, &mut destination, input, output)
                .with_context(|| format!("copying {path}, retry to skip matching files"))?;
        }
        lines.push(format!("write {path}"));
    }
    emit(
        json,
        &json!({"changes":lines,"dry_run":dry_run}),
        if lines.is_empty() {
            "No changes".into()
        } else {
            lines.join("\n")
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_and_folder_collisions_fail_in_either_page_order() {
        for (first, second) in [("Foo", "foo/item"), ("foo/item", "Foo"), ("Foo", "FOO")] {
            let mut paths = BTreeSet::new();
            reserve_path(&mut paths, first).unwrap();
            reserve_path(&mut paths, "foo.txt").unwrap();
            reserve_path(&mut paths, "foobar").unwrap();
            assert!(reserve_path(&mut paths, second).is_err());
        }
    }
}

//! Resolve the selected sides here, on the machine that owns the editor.
use super::{Host, Range, SurfaceId, SurfaceKind, git, git_path, object};
use crate::workbench::file_stream::FileStream;
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{control::Reply, files::FileCommand};
use std::path::Path;

// A missing side of an addition/deletion differs from an empty blob.
// A failed Git command is never a missing side.
fn snapshot(root: &Path, tree: Option<&str>, name: &str) -> anyhow::Result<Option<String>> {
    git_path(root, name)?;
    let entries = if let Some(tree) = tree {
        git(
            root,
            &[
                "--literal-pathspecs",
                "ls-tree",
                "-z",
                object(tree)?,
                "--",
                name,
            ],
        )?
    } else {
        git(
            root,
            &[
                "--literal-pathspecs",
                "ls-files",
                "--stage",
                "-z",
                "--",
                name,
            ],
        )?
    };
    if entries.is_empty() {
        return Ok(None);
    }
    let (meta, path) = std::str::from_utf8(&entries)?
        .split_once('\t')
        .context("invalid Git entry")?;
    ensure!(
        path.strip_suffix('\0') == Some(name),
        "select a single, resolved file"
    );
    let fields: Vec<_> = meta.split_whitespace().collect();
    let id = match fields.as_slice() {
        ["100644" | "100755", "blob", id] | ["100644" | "100755", id, "0"] => object(id)?,
        _ => bail!("select a regular file without conflicts"),
    };
    let size = super::text(root, &["cat-file", "-s", id])?.parse::<u64>()?;
    ensure!(size <= 2_000_000, "diff side exceeds 2 MB");
    let data = git(root, &["cat-file", "blob", id])?;
    ensure!(!data.contains(&0), "cannot edit a binary diff");
    Ok(Some(
        String::from_utf8(data).context("Git snapshot is not UTF-8")?,
    ))
}

fn staged(root: &Path, old: &str, path: &str) -> anyhow::Result<(Option<String>, Option<String>)> {
    // An unborn branch has no HEAD. Resolving just that revision avoids
    // hashing unrelated working files or enforcing the mutation budget.
    let head = super::text(root, &["rev-parse", "--revs-only", "HEAD"])?;
    let left = if head.is_empty() {
        None
    } else {
        snapshot(root, Some(&head), old)?
    };
    let right = snapshot(root, None, path)?;
    ensure!(left.is_some() || right.is_some(), "file no longer staged");
    Ok((left, Some(right.unwrap_or_default())))
}

pub(super) fn open(
    host: &Host,
    root: &Path,
    range: &Range,
    path: &str,
    original: Option<&str>,
) -> anyhow::Result<SurfaceId> {
    let absolute = git_path(root, path)?;
    let old = original.unwrap_or(path);
    let (left, mut right) = match range {
        Range::Work => (snapshot(root, None, path)?, None),
        Range::Untracked => (None, None),
        Range::Since(base) => (snapshot(root, Some(base), old)?, None),
        Range::Index => staged(root, old, path)?,
        Range::Trees { base, head } => {
            let left = match base {
                Some(base) => snapshot(root, Some(base), old)?,
                None => None,
            };
            let right = snapshot(root, Some(head), path)?;
            ensure!(
                left.is_some() || right.is_some(),
                "file missing from both revisions"
            );
            (left, Some(right.unwrap_or_default()))
        }
    };
    if right.is_none() && !absolute.try_exists()? {
        ensure!(left.is_some(), "file no longer exists");
        right = Some(String::new());
    }
    let path = dunce::simplified(&absolute)
        .to_str()
        .context("path is not UTF-8")?;
    let id = if right.is_some() {
        host.open(
            &SurfaceKind::Neovim,
            dunce::simplified(root).display().to_string(),
        )?
    } else {
        let meta = absolute.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= 2_000_000,
            "select a regular text file up to 2 MB"
        );
        // Reuse the real buffer, including unsaved work in another pane.
        let Reply::Opened(id) = FileStream::default().run(
            host,
            FileCommand::Edit {
                path: path.to_owned(),
                line: 1,
                column: 1,
            },
        )?
        else {
            bail!("missing working editor")
        };
        id
    };
    host.surface(id)?
        .program
        .git_diff(path, left.unwrap_or_default(), right)?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn staged_snapshots_use_only_the_selected_path_and_preserve_empty_blobs() {
        let directory = tempfile::tempdir().unwrap();
        let root = &directory.path().canonicalize().unwrap();
        git(root, &["init", "-q"]).unwrap();
        fs::File::create(root.join("unrelated"))
            .unwrap()
            .set_len((256 << 20) + 1)
            .unwrap();
        fs::write(root.join("[a]"), "").unwrap();
        fs::write(root.join("a"), "other").unwrap();
        git(root, &["add", "--all", "--", "a", ":(literal)[a]"]).unwrap();
        fs::write(root.join("[a]"), "working").unwrap();
        assert_eq!(
            staged(root, "[a]", "[a]").unwrap(),
            (None, Some(String::new()))
        );
        assert!(staged(root, "missing", "missing").is_err());
        assert!(snapshot(root, Some("--help"), "a").is_err());
    }
}

//! Copying a folder that Deck itself assembled.
use anyhow::{Context as _, ensure};
use std::{fs, path::Path};

/// Copies a file or a whole folder into a place that does not exist yet, or
/// over a file. Links are refused: a package has none.
pub fn copy(source: &Path, target: &Path) -> anyhow::Result<()> {
    let kind = source
        .symlink_metadata()
        .with_context(|| format!("reading {}", source.display()))?
        .file_type();
    if kind.is_file() {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(source, target)
            .with_context(|| format!("copying {} to {}", source.display(), target.display()))?;
        return Ok(());
    }
    ensure!(kind.is_dir(), "unexpected link {}", source.display());
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        // macOS adds these to drives without its own file system, and they
        // would invalidate a bundle's signature.
        if entry.file_name().as_encoded_bytes().starts_with(b"._") {
            continue;
        }
        copy(&entry.path(), &target.join(entry.file_name()))?;
    }
    Ok(())
}

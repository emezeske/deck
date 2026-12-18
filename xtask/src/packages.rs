//! Which workspace packages a set of changed files belongs to, for the
//! commands that run per package (clippy and tests work on crates, not files).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{UsageError, cargo, repo_root};

/// The files whose change affects every package: workspace-wide lint, build
/// and toolchain settings.
const WORKSPACE_FILES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "clippy.toml",
    "rust-toolchain.toml",
    ".cargo/config.toml",
];

/// The pathspecs of every file that can change a package's lint or test
/// results.
pub(crate) const PACKAGE_PATHSPECS: &[&str] = &[
    ":(glob)**/*.rs",
    ":(glob)**/*.lua",
    ":(glob)**/Cargo.toml",
    "Cargo.lock",
    "clippy.toml",
    "rust-toolchain.toml",
    ".cargo/config.toml",
];

struct Package {
    name: String,
    /// Relative to the workspace root.
    directory: PathBuf,
}

/// The names of the packages the files belong to, or of every package when a
/// workspace-wide file is among them. Files outside every package (docs, the
/// repo's own settings) belong to none.
pub(crate) fn containing(files: &[String]) -> Result<Vec<String>, UsageError> {
    let packages = workspace_packages()?;
    if files
        .iter()
        .any(|file| WORKSPACE_FILES.contains(&file.as_str()))
    {
        return Ok(packages.into_iter().map(|package| package.name).collect());
    }
    let mut names: Vec<String> = files
        .iter()
        .filter_map(|file| {
            // The innermost package wins, should one ever be nested in another.
            packages
                .iter()
                .filter(|package| Path::new(file).starts_with(&package.directory))
                .max_by_key(|package| package.directory.components().count())
                .map(|package| package.name.clone())
        })
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

fn workspace_packages() -> Result<Vec<Package>, UsageError> {
    let output = Command::new(cargo())
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(repo_root())
        .output()
        .map_err(|error| UsageError(format!("could not run cargo metadata: {error}")))?;
    if !output.status.success() {
        return Err(UsageError(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| UsageError(format!("cargo metadata printed invalid JSON: {error}")))?;
    // Package directories are made relative to cargo's own workspace root,
    // never to this crate's path: the two can spell the same folder
    // differently (a drive letter's case on Windows).
    let workspace_root = metadata["workspace_root"]
        .as_str()
        .ok_or_else(|| UsageError("cargo metadata has no workspace_root".to_owned()))?;
    let packages = metadata["packages"]
        .as_array()
        .ok_or_else(|| UsageError("cargo metadata has no packages".to_owned()))?;
    packages
        .iter()
        .map(|package| {
            let name = package["name"].as_str();
            let manifest = package["manifest_path"].as_str();
            let (Some(name), Some(manifest)) = (name, manifest) else {
                return Err(UsageError(
                    "cargo metadata lists a package without a name or manifest".to_owned(),
                ));
            };
            let directory = Path::new(manifest)
                .parent()
                .and_then(|directory| directory.strip_prefix(workspace_root).ok())
                .ok_or_else(|| {
                    UsageError(format!("package {name} is outside the workspace root"))
                })?;
            Ok(Package {
                // A workspace patch can share a name with its upstream dependency.
                name: format!(
                    "{name}@{}",
                    package["version"]
                        .as_str()
                        .ok_or_else(|| UsageError(format!("missing version for {name}")))?
                ),
                directory: directory.to_path_buf(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_checks_include_the_embedded_editor_script() {
        let files = crate::files::select(crate::Scope::All, PACKAGE_PATHSPECS).unwrap();
        assert!(
            files
                .iter()
                .any(|path| path == "crates/deck-host/src/recovery.lua")
        );
    }
}

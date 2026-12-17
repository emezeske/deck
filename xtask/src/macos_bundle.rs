//! The installed Deck as a macOS app: `Deck.app` in the state folder's
//! `bin/`, so the Dock, the app switcher and notifications know it by name
//! and show its icon (`assets/app-icon/deck.icns`). Both executables live in
//! `Contents/MacOS`: the client starts the host from beside itself.
//!
//! A running Deck keeps working through an install: the new bundle is
//! assembled beside the old one and swapped in by renaming, and the old one
//! moves aside to `Deck.app.old`, where its running processes carry on. A
//! later install deletes it; macOS lets a running executable's file be
//! deleted, so that always succeeds.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{UsageError, repo_root};

/// The bundle's name in `bin/`.
const BUNDLE: &str = "Deck.app";

/// The bundle id macOS knows the app by (notifications, permissions), in
/// the owner's own reverse-DNS space.
const BUNDLE_ID: &str = "io.github.emezeske.deck";

/// The folder the installed client and host run from.
pub(crate) fn executables(bin: &Path) -> PathBuf {
    bin.join(BUNDLE).join("Contents").join("MacOS")
}

/// Builds `Deck.app` in `bin` from the release executables in `built`,
/// replacing the one there.
pub(crate) fn install(built: &Path, bin: &Path) -> Result<(), UsageError> {
    let bundle = bin.join(BUNDLE);
    let fresh = bin.join(format!("{BUNDLE}.new"));
    let aside = bin.join(format!("{BUNDLE}.old"));
    // Left by an install that failed partway.
    remove_if_present(&fresh)?;
    let macos = fresh.join("Contents").join("MacOS");
    let resources = fresh.join("Contents").join("Resources");
    for folder in [&macos, &resources] {
        std::fs::create_dir_all(folder).map_err(|error| {
            UsageError(format!("could not create {}: {error}", folder.display()))
        })?;
    }
    for name in ["deck-client", "deck-host"] {
        copy(&built.join(name), &macos.join(name))?;
    }
    copy(
        &repo_root()
            .join("assets")
            .join("app-icon")
            .join("deck.icns"),
        &resources.join("deck.icns"),
    )?;
    let plist = fresh.join("Contents").join("Info.plist");
    std::fs::write(&plist, info_plist())
        .map_err(|error| UsageError(format!("could not write {}: {error}", plist.display())))?;
    // Signed ad hoc, host first: a bundle's signature seals its Info.plist
    // and resources, and the second executable must carry its own. Cargo's
    // linker signature covers a bare executable only.
    sign(&macos.join("deck-host"))?;
    sign(&fresh)?;
    remove_if_present(&aside)?;
    if bundle.exists() {
        rename(&bundle, &aside)?;
    }
    rename(&fresh, &bundle)
}

/// The bundle's `Info.plist`: its executable, icon and id.
fn info_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key>
	<string>Deck</string>
	<key>CFBundleDisplayName</key>
	<string>Deck</string>
	<key>CFBundleIdentifier</key>
	<string>{BUNDLE_ID}</string>
	<key>CFBundleExecutable</key>
	<string>deck-client</string>
	<key>CFBundleIconFile</key>
	<string>deck</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
	<key>CFBundleVersion</key>
	<string>{version}</string>
	<key>LSApplicationCategoryType</key>
	<string>public.app-category.developer-tools</string>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
"#,
        version = env!("CARGO_PKG_VERSION"),
    )
}

fn sign(path: &Path) -> Result<(), UsageError> {
    let status = Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(path)
        .status()
        .map_err(|error| UsageError(format!("could not run codesign: {error}")))?;
    if !status.success() {
        return Err(UsageError(format!(
            "codesign could not sign {} ({status})",
            path.display()
        )));
    }
    Ok(())
}

fn copy(source: &Path, target: &Path) -> Result<(), UsageError> {
    std::fs::copy(source, target).map_err(|error| {
        UsageError(format!(
            "could not copy {} to {}: {error}",
            source.display(),
            target.display()
        ))
    })?;
    Ok(())
}

fn rename(source: &Path, target: &Path) -> Result<(), UsageError> {
    std::fs::rename(source, target).map_err(|error| {
        UsageError(format!(
            "could not move {} to {}: {error}",
            source.display(),
            target.display()
        ))
    })
}

fn remove_if_present(folder: &Path) -> Result<(), UsageError> {
    match std::fs::remove_dir_all(folder) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(UsageError(format!(
            "could not remove {}: {error}",
            folder.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_plist_names_the_client_the_icon_and_the_id() {
        let plist = info_plist();
        for expected in [
            "<string>deck-client</string>",
            "<string>deck</string>",
            &format!("<string>{BUNDLE_ID}</string>"),
        ] {
            assert!(plist.contains(expected), "{expected} missing from {plist}");
        }
        // plutil is the system's own plist checker.
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("Info.plist");
        std::fs::write(&path, &plist).unwrap();
        let status = Command::new("plutil").arg("-lint").arg(&path).status();
        assert!(status.unwrap().success());
    }
}

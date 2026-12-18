//! The installed Deck as a macOS app: `~/Applications/Deck.app`, so
//! Spotlight and Launchpad find it, and the Dock, the app switcher and
//! notifications know it by name and show its icon
//! (`assets/app-icon/deck.icns`). All three executables live in `Contents/MacOS`:
//! the client starts the host beside it, and the host adds that directory
//! to PATH for the CLI. The bundle itself is
//! there, not a link to it: Spotlight and Launchpad ignore a symlink.
//!
//! A running Deck keeps working through an install: the new bundle is
//! assembled in the state folder's `bin/` and swapped in by renaming, and the
//! old one moves aside to `bin/Deck.app.old`, where its running processes
//! carry on. A later install deletes it; macOS lets a running executable's
//! file be deleted, so that always succeeds. Both stay out of
//! `~/Applications` and lack the `.app` extension, so Launchpad and
//! Spotlight never offer a half-built or an old Deck.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{UsageError, repo_root};

/// The bundle's name.
const BUNDLE: &str = "Deck.app";

/// The bundle id macOS knows the app by (notifications, permissions), in
/// the owner's own reverse-DNS space.
const BUNDLE_ID: &str = "io.github.emezeske.deck";

/// Where the installed bundle lives: the user's own Applications folder.
fn installed_bundle() -> Result<PathBuf, UsageError> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .ok_or_else(|| UsageError("HOME is not set".to_owned()))?;
    Ok(PathBuf::from(home).join("Applications").join(BUNDLE))
}

/// The folder the installed client and host run from.
pub(crate) fn executables() -> Result<PathBuf, UsageError> {
    Ok(installed_bundle()?.join("Contents").join("MacOS"))
}

/// Builds `Deck.app` from the release executables in `built`, assembling it
/// in `bin` and moving it into `~/Applications` in place of the one there.
pub(crate) fn install(built: &Path, bin: &Path) -> Result<(), UsageError> {
    assemble(built, bin, &installed_bundle()?)
}

pub(super) fn assemble(built: &Path, bin: &Path, bundle: &Path) -> Result<(), UsageError> {
    let fresh = bin.join(format!("{BUNDLE}.new"));
    let aside = bin.join(format!("{BUNDLE}.old"));
    // Left by an install that failed partway.
    remove_if_present(&fresh)?;
    // Where an earlier install put the bundle, before it moved to
    // ~/Applications; Spotlight would offer it as a second Deck.
    remove_if_present(&bin.join(BUNDLE))?;
    let macos = fresh.join("Contents").join("MacOS");
    let resources = fresh.join("Contents").join("Resources");
    for folder in [&macos, &resources] {
        std::fs::create_dir_all(folder).map_err(|error| {
            UsageError(format!("could not create {}: {error}", folder.display()))
        })?;
    }
    for name in ["deck-client", "deck-host", "deck"] {
        copy(&built.join(name), &macos.join(name))?;
    }
    // backtrace resolves Mach-O UUIDs against dSYMs beside the executable.
    for name in ["deck-client", "deck-host"] {
        let status = Command::new("dsymutil")
            .arg(built.join(name))
            .arg("-o")
            .arg(macos.join(format!("{name}.dSYM")))
            .status()
            .map_err(|error| UsageError(format!("running dsymutil for {name}: {error}")))?;
        if !status.success() {
            return Err(UsageError(format!("dsymutil failed for {name} ({status})")));
        }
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
    // Sign the CLI and host before the bundle. Its signature seals the
    // Info.plist and resources, and each extra executable needs its own. Cargo's
    // linker signature covers a bare executable only.
    sign(&macos.join("deck"))?;
    sign(&macos.join("deck-host"))?;
    sign(&fresh)?;
    remove_if_present(&aside)?;
    if bundle.exists() {
        rename(bundle, &aside)?;
    } else if let Some(applications) = bundle.parent() {
        std::fs::create_dir_all(applications).map_err(|error| {
            UsageError(format!(
                "could not create {}: {error}",
                applications.display()
            ))
        })?;
    }
    rename(&fresh, bundle)?;
    println!("install: Deck.app is in {}", bundle.display());
    Ok(())
}

/// The bundle's `Info.plist`: its executable, icon and id, and the reason
/// macOS gives when it asks the owner to allow local network access.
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
	<key>NSLocalNetworkUsageDescription</key>
	<string>Deck connects to Deck on your other machines and finds them on your network.</string>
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
            // The reason macOS shows when it asks to allow local network
            // access, which the host's LAN listener and discovery need.
            "<key>NSLocalNetworkUsageDescription</key>",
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

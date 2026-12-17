//! The installed Deck's place on a Linux desktop: a desktop entry, so it
//! appears among the applications, and the app icon in the hicolor theme.
//! The desktop shows that icon for Deck's window by matching the window's
//! app id (`deck_protocol::paths::APP_ID`, Wayland app id and X11
//! `WM_CLASS`) to the entry's name and `StartupWMClass`.

use std::path::{Path, PathBuf};

use deck_protocol::paths::APP_ID;

use crate::{UsageError, repo_root};

/// Writes the desktop entry, starting `client`, and copies every icon size
/// in `assets/app-icon/linux` (`deck-<size>.png`) into the hicolor theme.
pub(crate) fn install(client: &Path) -> Result<(), UsageError> {
    let data = data_home()?;
    let icons = repo_root().join("assets").join("app-icon").join("linux");
    let sizes = icon_sizes(&icons)?;
    for size in &sizes {
        let folder = data
            .join("icons")
            .join("hicolor")
            .join(format!("{size}x{size}"))
            .join("apps");
        create_dir(&folder)?;
        let source = icons.join(format!("deck-{size}.png"));
        let target = folder.join(format!("{APP_ID}.png"));
        std::fs::copy(&source, &target).map_err(|error| {
            UsageError(format!(
                "could not copy {} to {}: {error}",
                source.display(),
                target.display()
            ))
        })?;
    }
    let applications = data.join("applications");
    create_dir(&applications)?;
    let entry = applications.join(format!("{APP_ID}.desktop"));
    deck_protocol::paths::write_atomically(&entry, desktop_entry(client)?.as_bytes())
        .map_err(|error| UsageError(format!("{error:#}")))?;
    println!(
        "install: desktop entry {} and {} icon sizes",
        entry.display(),
        sizes.len()
    );
    Ok(())
}

/// `$XDG_DATA_HOME`, or `~/.local/share`.
fn data_home() -> Result<PathBuf, UsageError> {
    if let Some(data) = std::env::var_os("XDG_DATA_HOME").filter(|data| !data.is_empty()) {
        return Ok(PathBuf::from(data));
    }
    let home = std::env::var_os("HOME")
        .ok_or_else(|| UsageError("neither XDG_DATA_HOME nor HOME is set".to_owned()))?;
    Ok(PathBuf::from(home).join(".local").join("share"))
}

fn create_dir(folder: &Path) -> Result<(), UsageError> {
    std::fs::create_dir_all(folder)
        .map_err(|error| UsageError(format!("could not create {}: {error}", folder.display())))
}

/// The sizes of the `deck-<size>.png` icons in a folder, smallest first.
fn icon_sizes(folder: &Path) -> Result<Vec<u32>, UsageError> {
    let entries = std::fs::read_dir(folder)
        .map_err(|error| UsageError(format!("could not list {}: {error}", folder.display())))?;
    let mut sizes = Vec::new();
    for entry in entries {
        let name = entry
            .map_err(|error| UsageError(format!("could not list {}: {error}", folder.display())))?
            .file_name();
        let size = name.to_str().and_then(|name| {
            name.strip_prefix("deck-")?
                .strip_suffix(".png")?
                .parse::<u32>()
                .ok()
        });
        sizes.extend(size);
    }
    if sizes.is_empty() {
        return Err(UsageError(format!(
            "no deck-<size>.png icons in {}",
            folder.display()
        )));
    }
    sizes.sort_unstable();
    Ok(sizes)
}

fn desktop_entry(client: &Path) -> Result<String, UsageError> {
    let client = client.to_str().ok_or_else(|| {
        UsageError(format!(
            "{} is not valid UTF-8, which a desktop entry needs",
            client.display()
        ))
    })?;
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Deck\n\
         Comment=A workbench for software development through AI agents\n\
         Exec={}\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         Categories=Development;\n\
         StartupWMClass={APP_ID}\n",
        exec_quoted(client)
    ))
}

/// A path as one argument of a desktop entry's `Exec`: in double quotes,
/// with the characters the specification reserves inside them escaped, and
/// `%` doubled, since a lone one starts a field code. The entry's own
/// backslash escaping then doubles every backslash once more.
fn exec_quoted(path: &str) -> String {
    let mut quoted = String::from("\"");
    for character in path.chars() {
        match character {
            '"' | '`' | '$' => {
                quoted.push_str("\\\\");
                quoted.push(character);
            }
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_quoted_escapes_what_the_specification_reserves() {
        assert_eq!(
            exec_quoted("/home/a b/.local/state/deck/bin/deck-client"),
            "\"/home/a b/.local/state/deck/bin/deck-client\""
        );
        assert_eq!(exec_quoted(r#"/x"$`\%"#), r#""/x\\"\\$\\`\\\\%%""#);
    }

    #[test]
    fn icon_sizes_reads_the_size_from_each_name() {
        let folder = tempfile::tempdir().unwrap();
        for name in ["deck-256.png", "deck-16.png", "deck.ico", "other-32.png"] {
            std::fs::write(folder.path().join(name), b"").unwrap();
        }
        assert_eq!(icon_sizes(folder.path()).unwrap(), vec![16, 256]);
        let empty = tempfile::tempdir().unwrap();
        assert!(icon_sizes(empty.path()).is_err());
    }
}

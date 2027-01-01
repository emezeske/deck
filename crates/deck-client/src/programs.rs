//! Open a linked file by what it is: run a program on the viewing machine,
//! edit text, browse a folder.
use crate::workspace::Target;
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    SurfaceId,
    control::{Command, Reply},
    files::{FileCommand, Kind},
};
use gpui_kit::App;
use std::path::{Path, PathBuf};

/// Whether `system`, as `std::env::consts::OS` names it, runs or installs
/// this file when it is opened. Scripts are source to read and edit.
fn runs_on(path: &str, system: &str) -> bool {
    let extensions: &[&str] = match system {
        "windows" => &["exe", "msi"],
        "macos" => &["app", "pkg", "dmg"],
        _ => &[],
    };
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        extensions
            .iter()
            .any(|program| extension.eq_ignore_ascii_case(program))
    })
}

pub(crate) fn is_program(path: &str) -> bool {
    runs_on(path, std::env::consts::OS)
}

enum Opened {
    Tab(Target, SurfaceId),
    Program(PathBuf),
}

/// `path` is absolute on `target`.
pub(crate) fn open(target: Target, path: String, line: u32, column: u32, cx: &mut App) {
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move { resolve(target, path, line, column) })
            .await;
        cx.update(|cx| match result {
            Ok(Opened::Tab(target, id)) => crate::open_at(target, Some(id), cx),
            Ok(Opened::Program(path)) => run(path, cx),
            Err(error) => crate::show_error("Cannot open file", &error, cx),
        });
    })
    .detach();
}

fn resolve(target: Target, path: String, line: u32, column: u32) -> anyhow::Result<Opened> {
    let mut link = target.connect()?;
    let Reply::Resolved { path, entry } = link.call(Command::File(FileCommand::Resolve {
        directory: String::new(),
        path,
    }))?
    else {
        bail!("expected a file or folder")
    };
    let local = matches!(target, Target::Local);
    if local && is_program(&path) {
        return Ok(Opened::Program(path.into()));
    }
    let action = tab(path, entry.kind, local, (line, column))?;
    let Reply::Opened(id) = link.call(Command::File(action))? else {
        bail!("no tab returned")
    };
    Ok(Opened::Tab(target, id))
}

/// The tab that shows a file which does not run here.
fn tab(
    path: String,
    kind: Kind,
    local: bool,
    (line, column): (u32, u32),
) -> anyhow::Result<FileCommand> {
    Ok(match kind {
        Kind::Folder => FileCommand::Browse {
            path,
            terminal: false,
        },
        Kind::Text => FileCommand::Edit { path, line, column },
        _ if !local && (runs_on(&path, "windows") || runs_on(&path, "macos")) => {
            bail!("{path} is a program on another machine. Run it there.")
        }
        _ => bail!("{path} is not a text file. Right-click the link to show it in its folder."),
    })
}

pub(crate) fn run(path: PathBuf, cx: &mut App) {
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move { launch(&path) })
            .await;
        if let Err(error) = result {
            cx.update(|cx| crate::show_error("Cannot run program", &error, cx));
        }
    })
    .detach();
}

/// Through the shell, like a double-click in Explorer, so that an installer
/// can ask for administrator rights and a download gets its security check.
#[cfg(windows)]
fn launch(path: &Path) -> anyhow::Result<()> {
    use windows::{
        Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        core::{HSTRING, w},
    };
    check(path)?;
    // Programs expect to start beside their own files.
    let folder = HSTRING::from(path.parent().context("missing program folder")?);
    let file = HSTRING::from(path);
    // SAFETY: Every string is terminated and outlives the synchronous call.
    let result = unsafe { ShellExecuteW(None, w!("open"), &file, None, &folder, SW_SHOWNORMAL) };
    // Values up to 32 are error codes.
    if result.0 as usize <= 32 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("running {}", path.display()));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn launch(path: &Path) -> anyhow::Result<()> {
    check(path)?;
    let status = std::process::Command::new("/usr/bin/open")
        .arg(path)
        .status()
        .context("running open")?;
    ensure!(status.success(), "macOS could not open {}", path.display());
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn launch(path: &Path) -> anyhow::Result<()> {
    check(path)?;
    bail!("{} does not run on this system", path.display())
}

/// A link's text can hide where it leads. Never run a program from a network
/// share, which someone else may control.
fn check(path: &Path) -> anyhow::Result<()> {
    let text = path.to_str().context("the path is not UTF-8")?;
    ensure!(path.is_absolute(), "expected an absolute path");
    ensure!(
        !text.starts_with(r"\\") && !text.starts_with("//"),
        "{text} is on a network share. Copy it here to run it."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_run_only_on_their_own_system_and_scripts_stay_text() {
        for (path, system, expected) in [
            (r"C:\out\Tuner.EXE", "windows", true),
            ("C:/out/setup.msi", "windows", true),
            ("C:/out/build.bat", "windows", false),
            ("C:/out/run.ps1", "windows", false),
            ("C:/out/exe", "windows", false),
            ("/out/Tuner.exe", "macos", false),
            ("/out/Tuner.app", "macos", true),
            ("/out/Tuner.app/Contents/Info.plist", "macos", false),
            ("/out/tuner.exe", "linux", false),
        ] {
            assert_eq!(runs_on(path, system), expected, "{path} on {system}");
        }
    }

    #[test]
    fn only_text_reaches_the_editor() {
        let open = |path: &str, kind, local| tab(path.into(), kind, local, (7, 3));
        assert!(matches!(
            open("/work/main.rs", Kind::Text, true),
            Ok(FileCommand::Edit {
                line: 7,
                column: 3,
                ..
            })
        ));
        assert!(matches!(
            open("/work", Kind::Folder, true),
            Ok(FileCommand::Browse { .. })
        ));
        let error = open("C:/out/a.exe", Kind::Other, false).unwrap_err();
        assert!(error.to_string().contains("another machine"), "{error}");
        let error = open("/out/a.dll", Kind::Other, true).unwrap_err();
        assert!(error.to_string().contains("not a text file"), "{error}");
    }

    #[test]
    fn a_program_on_a_network_share_or_a_relative_path_never_runs() {
        for path in [r"\\server\share\a.exe", "//server/share/a.exe", "a.exe"] {
            assert!(check(Path::new(path)).is_err(), "{path}");
        }
        let program = if cfg!(windows) {
            r"C:\out\a.exe"
        } else {
            "/out/a.app"
        };
        check(Path::new(program)).unwrap();
    }
}

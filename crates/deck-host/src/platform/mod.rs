//! What the host does differently on each platform.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{Job, gpu::GpuMeter, rename_new};

/// A check followed by ordinary rename could replace a concurrent save.
#[cfg(unix)]
pub(crate) fn rename_new(
    parent: &cap_std::fs::Dir,
    name: &str,
    target: &str,
) -> std::io::Result<()> {
    rustix::fs::renameat_with(
        parent,
        name,
        parent,
        target,
        rustix::fs::RenameFlags::NOREPLACE,
    )?;
    Ok(())
}

use std::sync::OnceLock;

/// The `PATH` every surface starts with, when it differs from the host's
/// own; set once by `init`.
static SURFACE_PATH: OnceLock<Option<String>> = OnceLock::new();

/// Works out the platform's surface environment. Called once at start,
/// before any surface opens: on macOS it runs the login shell, which takes
/// a moment, and every surface needs the answer.
pub(crate) fn init() {
    #[cfg(target_os = "macos")]
    let path = macos::login_shell_path();
    #[cfg(not(target_os = "macos"))]
    let path = None;
    if SURFACE_PATH.set(path).is_err() {
        tracing::warn!("the surface environment was worked out twice");
    }
}

/// The `PATH` to start a surface's program with, or `None` to let it
/// inherit the host's.
pub(crate) fn surface_path() -> Option<&'static str> {
    SURFACE_PATH.get().and_then(Option::as_deref)
}

#[cfg(test)]
mod tests {
    #[test]
    fn rename_does_not_replace_an_existing_file_or_folder() {
        let folder = tempfile::tempdir().unwrap();
        let parent =
            cap_std::fs::Dir::open_ambient_dir(folder.path(), cap_std::ambient_authority())
                .unwrap();
        parent.write("a", "original").unwrap();
        parent.write("b", "keep").unwrap();
        assert!(super::rename_new(&parent, "a", "b").is_err());
        assert_eq!(parent.read("b").unwrap(), b"keep");
        super::rename_new(&parent, "a", "renamed").unwrap();
        assert_eq!(parent.read("renamed").unwrap(), b"original");
        parent.create_dir("dir").unwrap();
        super::rename_new(&parent, "dir", "folder").unwrap();
        assert!(parent.is_dir("folder"));
    }
}

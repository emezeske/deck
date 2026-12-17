//! What the host does differently on each platform.

#[cfg(target_os = "macos")]
mod macos;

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

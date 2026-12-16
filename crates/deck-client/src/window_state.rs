//! The window's size, position and maximized state, saved as they change
//! and restored at start.

use std::path::PathBuf;

use anyhow::Context as _;
use deck_protocol::paths;
use gpui_kit::{Bounds, Pixels, WindowBounds, point, px, size};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct SavedWindow {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    /// The bounds above are then the size it returns to when restored.
    maximized: bool,
}

fn path() -> anyhow::Result<PathBuf> {
    Ok(paths::client_dir()?.join("window.json"))
}

/// The saved window, if there is one.
pub(crate) fn load() -> anyhow::Result<Option<WindowBounds>> {
    let path = path()?;
    let json = match std::fs::read_to_string(&path) {
        Ok(json) => json,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let saved: SavedWindow =
        serde_json::from_str(&json).with_context(|| format!("parsing {}", path.display()))?;
    // A window too small to use would open as a sliver nobody can find.
    if saved.width < 200.0 || saved.height < 150.0 {
        return Ok(None);
    }
    let bounds = Bounds::new(
        point(px(saved.x), px(saved.y)),
        size(px(saved.width), px(saved.height)),
    );
    Ok(Some(if saved.maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    }))
}

pub(crate) fn save(bounds: WindowBounds) -> anyhow::Result<()> {
    let (restore_bounds, maximized) = match bounds {
        WindowBounds::Windowed(bounds) => (bounds, false),
        // A full-screen window comes back maximized; full screen at start
        // would hide the taskbar the owner expects.
        WindowBounds::Maximized(bounds) | WindowBounds::Fullscreen(bounds) => (bounds, true),
    };
    let saved = SavedWindow {
        x: pixels(restore_bounds.origin.x),
        y: pixels(restore_bounds.origin.y),
        width: pixels(restore_bounds.size.width),
        height: pixels(restore_bounds.size.height),
        maximized,
    };
    let json = serde_json::to_vec_pretty(&saved).context("encoding the window's bounds")?;
    paths::write_atomically(&path()?, &json)
}

fn pixels(value: Pixels) -> f32 {
    f32::from(value)
}

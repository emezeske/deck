//! A window's size, position and maximized state, saved as they change
//! and restored at start, in the folder of the host the window shows
//! (`hosts::state_folder`, or the client folder for this machine's host).

use std::path::{Path, PathBuf};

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

fn path(folder: &Path) -> PathBuf {
    folder.join("window.json")
}

/// The window saved in `folder`, if there is one.
pub(crate) fn load(folder: &Path) -> anyhow::Result<Option<WindowBounds>> {
    let path = path(folder);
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

pub(crate) fn save(folder: &Path, bounds: WindowBounds) -> anyhow::Result<()> {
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
    paths::write_atomically(&path(folder), &json)
}

fn pixels(value: Pixels) -> f32 {
    f32::from(value)
}

/// The bounds to save for a window, in the form the window opens from.
/// GPUI on macOS reports a window's outer frame, title bar included, but
/// opens a window with the size it is given as its content, below the
/// title bar; saved as reported, the window would come back a title bar
/// taller at every start. So there the title bar's height (the window's
/// height less its content's) comes off. Elsewhere bounds open as reported.
pub(crate) fn as_opened(bounds: WindowBounds, window: &gpui_kit::Window) -> WindowBounds {
    if cfg!(target_os = "macos") {
        let title_bar = window.bounds().size.height - window.viewport_size().height;
        without_title_bar(bounds, title_bar)
    } else {
        bounds
    }
}

fn without_title_bar(bounds: WindowBounds, title_bar: Pixels) -> WindowBounds {
    let shrink = |mut bounds: Bounds<Pixels>| {
        bounds.size.height -= title_bar.max(px(0.0));
        bounds
    };
    match bounds {
        WindowBounds::Windowed(bounds) => WindowBounds::Windowed(shrink(bounds)),
        WindowBounds::Maximized(bounds) => WindowBounds::Maximized(shrink(bounds)),
        WindowBounds::Fullscreen(bounds) => WindowBounds::Fullscreen(shrink(bounds)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_title_bar_takes_its_height_off_every_kind_of_bounds() {
        let bounds = Bounds::new(point(px(10.0), px(20.0)), size(px(1000.0), px(728.0)));
        let expected = Bounds::new(point(px(10.0), px(20.0)), size(px(1000.0), px(700.0)));
        assert_eq!(
            without_title_bar(WindowBounds::Windowed(bounds), px(28.0)),
            WindowBounds::Windowed(expected)
        );
        assert_eq!(
            without_title_bar(WindowBounds::Maximized(bounds), px(28.0)),
            WindowBounds::Maximized(expected)
        );
        // A window reporting content taller than itself loses nothing.
        assert_eq!(
            without_title_bar(WindowBounds::Windowed(bounds), px(-5.0)),
            WindowBounds::Windowed(bounds)
        );
    }
}

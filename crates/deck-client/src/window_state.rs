//! A window's normal bounds, maximization, minimization and activation order,
//! saved in the folder of the host the window shows
//! (`hosts::state_folder`, or the client folder for this machine's host).

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use deck_protocol::paths;
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, Pixels, Task, Window, WindowBounds, point, px,
    size,
};
use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "macos")]
use macos::minimized;
#[cfg(target_os = "macos")]
pub(crate) use macos::show_behind;
#[cfg(windows)]
use windows::minimized;
#[cfg(windows)]
pub(crate) use windows::show_behind;

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct SavedWindow {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    /// The bounds above are then the size it returns to when restored.
    maximized: bool,
    #[serde(default)]
    minimized: bool,
    #[serde(default)]
    activated: Option<i64>,
}

fn path(folder: &Path) -> PathBuf {
    folder.join("window.json")
}

fn load(folder: &Path) -> anyhow::Result<Option<SavedWindow>> {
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
    Ok(Some(saved))
}

/// Explicit navigation uses saved geometry but always opens a visible window.
#[derive(Default)]
pub(crate) struct Placement {
    pub(crate) folder: Option<PathBuf>,
    bounds: Option<WindowBounds>,
    pub(crate) minimized: bool,
    background: bool,
    activated: Option<i64>,
}

impl Placement {
    pub(crate) fn read(folder: Option<PathBuf>, restart: bool) -> Self {
        let background = restart && paths::instance_name().as_deref() == Some("dev");
        let saved = folder.as_deref().and_then(|folder| {
            load(folder).unwrap_or_else(|error| {
                tracing::warn!(%error, "could not read the saved window");
                None
            })
        });
        let Some(saved) = saved else {
            return Self {
                folder,
                background,
                ..Self::default()
            };
        };
        let bounds = Bounds::new(
            point(px(saved.x), px(saved.y)),
            size(px(saved.width), px(saved.height)),
        );
        Self {
            folder,
            background,
            bounds: Some(if saved.maximized {
                WindowBounds::Maximized(bounds)
            } else {
                WindowBounds::Windowed(bounds)
            }),
            minimized: restart && !cfg!(target_os = "linux") && saved.minimized,
            activated: saved.activated,
        }
    }

    pub(crate) fn order(&self) -> (bool, Option<i64>) {
        (!self.minimized, self.activated)
    }

    pub(crate) fn options(
        &self,
        focus: bool,
        fallback: impl FnOnce() -> WindowBounds,
    ) -> gpui_kit::WindowOptions {
        let mut bounds = self.bounds.unwrap_or_else(fallback);
        // GPUI implements Windows maximization with an asynchronous
        // SW_MAXIMIZE, which activates the window even with focus disabled.
        // Restore the zoom when the minimized window is brought back.
        if cfg!(windows) && (self.minimized || self.background) {
            bounds = WindowBounds::Windowed(bounds.get_bounds());
        }
        gpui_kit::WindowOptions {
            window_bounds: Some(bounds),
            focus: focus && !self.background && !self.minimized,
            show: !(cfg!(target_os = "macos") && self.background),
            ..crate::workspace::window_options()
        }
    }
}

fn save(
    folder: &Path,
    bounds: WindowBounds,
    minimized: bool,
    activated: Option<i64>,
) -> anyhow::Result<()> {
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
        minimized,
        activated,
    };
    let json = serde_json::to_vec_pretty(&saved).context("encoding the window's bounds")?;
    paths::write_atomically(&path(folder), &json)
}

/// Shared by Home and workspaces. Cache normal bounds while minimized:
/// Win32 reports a minimized maximized window as merely windowed.
pub(crate) struct Tracker {
    folder: PathBuf,
    bounds: WindowBounds,
    minimized: bool,
    activated: Option<i64>,
    pending: Option<Task<()>>,
}

impl Tracker {
    pub(crate) fn watch(
        placement: Placement,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<Self>> {
        #[cfg(any(windows, target_os = "macos"))]
        if placement.background
            && let Err(error) = show_behind(window)
        {
            tracing::warn!(%error, "placing development window behind other apps");
        }
        let folder = placement.folder?;
        let bounds = placement
            .bounds
            .unwrap_or_else(|| as_opened(window.window_bounds(), window));
        let tracker = cx.new(|cx: &mut Context<'_, Self>| {
            cx.observe_window_bounds(window, |this, window, cx| this.changed(window, cx))
                .detach();
            cx.observe_window_visibility(window, |this, _, window, cx| this.changed(window, cx))
                .detach();
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.activated = Some(jiff::Timestamp::now().as_millisecond());
                }
                this.changed(window, cx);
            })
            .detach();
            #[cfg(target_os = "macos")]
            let handle = window.window_handle();
            cx.on_app_quit(move |this, cx| {
                #[cfg(not(target_os = "macos"))]
                let _ = cx;
                // An already occluded Mac window may be minimized without
                // another visibility event. Sample again before teardown.
                #[cfg(target_os = "macos")]
                match handle.update(cx, |_, window, _| minimized(window)) {
                    Ok(Ok(value)) if this.minimized != value => {
                        this.minimized = value;
                        this.persist();
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) | Err(error) => {
                        tracing::debug!(%error,"window closed before final sample");
                    }
                }
                this.flush();
                std::future::ready(())
            })
            .detach();
            cx.on_release(|this, _| this.flush()).detach();
            Self {
                folder,
                bounds,
                minimized: placement.minimized,
                activated: placement.activated,
                pending: None,
            }
        });
        if placement.minimized {
            #[cfg(windows)]
            if let Err(error) = windows::minimize(window) {
                tracing::warn!(%error,"restoring minimized window");
            }
            #[cfg(not(windows))]
            window.minimize_window();
        }
        Some(tracker)
    }

    fn changed(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        // Wayland has no minimized-state query. Covered windows can be hidden.
        #[cfg(any(windows, target_os = "macos"))]
        match minimized(window) {
            Ok(value) => {
                #[cfg(windows)]
                if self.minimized
                    && !value
                    && matches!(self.bounds, WindowBounds::Maximized(_))
                    && !window.is_maximized()
                {
                    self.minimized = false;
                    window.zoom_window();
                    return;
                }
                self.minimized = value;
            }
            Err(error) => {
                tracing::warn!(%error, "reading window minimization");
                return;
            }
        }
        if !self.minimized {
            // AppKit reports the zoomed frame as ordinary window bounds.
            // Keep the normal rectangle so unzoom can return to it.
            self.bounds = if cfg!(target_os = "macos") && window.is_maximized() {
                WindowBounds::Maximized(self.bounds.get_bounds())
            } else {
                as_opened(window.window_bounds(), window)
            };
        }
        self.schedule(cx);
    }

    fn schedule(&mut self, cx: &mut Context<'_, Self>) {
        self.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(300))
                .await;
            if let Err(error) = this.update(cx, |this, _| this.flush()) {
                tracing::debug!(%error, "window closed before saving bounds");
            }
        }));
    }

    fn flush(&mut self) {
        if self.pending.is_some() {
            self.persist();
        }
    }

    fn persist(&mut self) {
        match save(&self.folder, self.bounds, self.minimized, self.activated) {
            Ok(()) => self.pending = None,
            Err(error) => tracing::warn!(%error, "saving window state"),
        }
    }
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
fn as_opened(bounds: WindowBounds, window: &gpui_kit::Window) -> WindowBounds {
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
    fn restart_preserves_zoom_behind_minimization_but_navigation_reveals_the_window() {
        let root = tempfile::tempdir().unwrap();
        let folder = || Some(root.path().to_owned());
        let bounds = WindowBounds::Maximized(Bounds::new(
            point(px(20.), px(40.)),
            size(px(800.), px(600.)),
        ));
        save(root.path(), bounds, true, Some(55)).unwrap();
        let restored = Placement::read(folder(), true);
        assert_eq!(restored.bounds, Some(bounds));
        assert_eq!(restored.minimized, !cfg!(target_os = "linux"));
        assert_eq!(restored.activated, Some(55));
        let navigation = Placement::read(folder(), false);
        assert!(!navigation.minimized);
        assert_eq!(navigation.bounds, Some(bounds));
        if !cfg!(target_os = "linux") {
            assert!(!restored.options(true, || unreachable!()).focus);
            assert!(restored.order() < Placement::default().order());
        }
    }

    #[test]
    fn existing_windows_restore_visible_in_activation_order() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            path(root.path()),
            br#"{"x":8,"y":12,"width":910,"height":700,"maximized":false}"#,
        )
        .unwrap();
        let older = Placement::read(Some(root.path().to_owned()), true);
        assert!(!older.minimized);
        let bounds = older.bounds.unwrap();
        assert_eq!(bounds.get_bounds().size.width, px(910.));
        save(root.path(), bounds, false, Some(22)).unwrap();
        let recent = Placement::read(Some(root.path().to_owned()), true);
        assert!(older.order() < recent.order());
    }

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

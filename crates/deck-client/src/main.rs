//! The Deck client: windows that each show one host's surfaces in dock
//! tabs. The first is this machine's host; "Connect to..." in the "+" menu
//! opens one on another machine's (`host_list.rs`), and the client reopens
//! those at its next start (`hosts.rs`).
//!
//! Usage: `deck-client [address]`, the first window connecting to
//! `127.0.0.1:7711` by default. The client draws and sends input; the host
//! owns everything, so closing a window leaves every terminal and editor
//! running.
//!
//! On Windows it is a GUI program, so starting it opens no console window;
//! it logs to `client.log` in its state folder.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod assets;
mod cell_shapes;
mod connection;
mod file_ops;
mod grid_view;
mod home;
mod host_list;
mod hosts;
mod links;
mod screens;
mod selection;
mod surface_panel;
mod window_state;
mod workspace;

use std::collections::HashMap;
use std::path::PathBuf;

use deck_protocol::DEFAULT_ADDRESS;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Global, KeyBinding, WindowBounds, WindowOptions,
    px, size,
};

use crate::connection::{Connection, Connections};
use crate::workspace::{
    ConnectToHost, NewClaudeCode, NewCodex, NewFiles, NewNeovim, NewTerminal, Target, Workspace,
};

/// The address of this machine's host, from the command line.
struct LocalAddress(String);

impl Global for LocalAddress {}

/// The open windows on other machines' hosts, by host key, so choosing a
/// host whose window is open brings that window forward.
#[derive(Default)]
pub(crate) struct OpenHosts(pub(crate) HashMap<String, AnyWindowHandle>);

impl Global for OpenHosts {}

/// The window on this machine's host, which a typed address that turns out
/// to be this machine brings forward.
#[derive(Default)]
pub(crate) struct LocalWindow(pub(crate) Option<AnyWindowHandle>);

impl Global for LocalWindow {}

#[derive(Default)]
struct Views(HashMap<gpui_kit::WindowId, gpui_kit::WeakEntity<Workspace>>);
impl Global for Views {}

/// Logs to `client.log` in the client's state folder, started fresh each
/// run, since a GUI program on Windows has nowhere else to write. A log that
/// cannot be opened leaves the client logging to stderr.
fn init_logging() {
    let log = deck_protocol::paths::client_dir().and_then(|folder| {
        std::fs::create_dir_all(&folder)?;
        Ok(std::fs::File::create(folder.join("client.log"))?)
    });
    let builder = tracing_subscriber::fmt().with_target(false);
    match log {
        Ok(file) => builder
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init(),
        Err(error) => {
            builder.init();
            tracing::warn!(
                error = format!("{error:#}"),
                "could not open the client's log"
            );
        }
    }
}

fn main() {
    #[cfg(feature = "test-support")]
    if std::env::args().nth(1).as_deref() == Some("--test-ui") {
        connection::test_ui::run();
        return;
    }
    init_logging();
    if let Err(error) = deck_protocol::paths::client_dir()
        .and_then(|folder| deck_protocol::paths::write_pid_file(&folder, "client.pid"))
    {
        tracing::warn!(
            error = format!("{error:#}"),
            "could not record the client's process id"
        );
    }
    let address = std::env::args()
        .nth(1)
        .unwrap_or_else(|| DEFAULT_ADDRESS.to_owned());
    let app = gpui_kit::application().with_assets(assets::Assets);
    app.run(move |cx| {
        gpui_kit::init(cx);
        // Dark, to match the terminals and editors that fill the window.
        gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Dark, None, cx);
        workspace::register(cx);
        home::register(cx);
        cx.set_global(Views::default());
        cx.bind_keys([
            KeyBinding::new("ctrl-alt-t", NewTerminal, None),
            KeyBinding::new("ctrl-alt-c", NewClaudeCode, None),
            KeyBinding::new("ctrl-alt-x", NewCodex, None),
            KeyBinding::new("ctrl-alt-n", NewNeovim, None),
            KeyBinding::new("ctrl-alt-f", NewFiles, None),
            KeyBinding::new("ctrl-shift-f", workspace::SearchProject, None),
            KeyBinding::new("ctrl-shift-t", home::search::Reopen, None),
        ]);
        cx.set_global(Connections::default());
        cx.set_global(OpenHosts::default());
        cx.set_global(LocalWindow::default());
        cx.set_global(LocalAddress(address));
        cx.on_action(|_: &ConnectToHost, cx| host_list::open(cx));
        open_host_window(Target::Local, cx);
        match hosts::open_windows() {
            Ok(windows) => {
                for window in windows {
                    open_host_window(
                        Target::Remote {
                            machine: window.machine,
                            addresses: window.addresses,
                            key: Some(window.key),
                        },
                        cx,
                    );
                }
            }
            Err(error) => tracing::warn!(
                error = format!("{error:#}"),
                "could not read the host windows open last time"
            ),
        }
        home::restore(cx);
        cx.on_window_closed(|cx, window_id| {
            cx.global_mut::<Connections>().0.remove(&window_id);
            cx.global_mut::<Views>().0.remove(&window_id);
            cx.global_mut::<OpenHosts>()
                .0
                .retain(|_, handle| handle.window_id() != window_id);
            let local = &mut cx.global_mut::<LocalWindow>().0;
            if local.is_some_and(|handle| handle.window_id() == window_id) {
                *local = None;
            }
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
}

/// Opens a window on a host, or brings forward the one already open on it.
pub(crate) fn open_host_window(target: Target, cx: &mut App) {
    open_at(target, None, cx);
}

fn open_at(target: Target, surface: Option<deck_protocol::SurfaceId>, cx: &mut App) {
    let open = match &target {
        Target::Local => cx.global::<LocalWindow>().0,
        Target::Remote { key: Some(key), .. } => cx.global::<OpenHosts>().0.get(key).copied(),
        Target::Remote { key: None, .. } => None,
    };
    if let Some(handle) = open
        && handle
            .update(cx, |_, window, cx| {
                window.activate_window();
                if let Some(id) = surface
                    && let Some(view) = cx
                        .global::<Views>()
                        .0
                        .get(&handle.window_id())
                        .and_then(gpui_kit::WeakEntity::upgrade)
                {
                    view.update(cx, |view, cx| view.select(id, window, cx));
                }
            })
            .is_ok()
    {
        return;
    }
    let title_base = deck_protocol::paths::window_title();
    let (addresses, title, state_folder) = match &target {
        Target::Local => (
            vec![cx.global::<LocalAddress>().0.clone()],
            title_base,
            deck_protocol::paths::client_dir()
                .map_err(|error| {
                    tracing::warn!(error = format!("{error:#}"), "cannot keep the layout");
                })
                .ok(),
        ),
        Target::Remote {
            machine,
            addresses,
            key,
        } => (
            addresses.clone(),
            host_window_title(machine),
            key.as_deref().and_then(|key| {
                hosts::state_folder(key)
                    .map_err(|error| {
                        tracing::warn!(
                            error = format!("{error:#}"),
                            "cannot keep this host's layout"
                        );
                    })
                    .ok()
            }),
        ),
    };
    let bounds = saved_bounds(state_folder.as_ref()).unwrap_or_else(|| {
        // Each new window a step down and right of the last, so none opens
        // exactly over another and hides it.
        let mut bounds = Bounds::centered(None, size(px(1400.0), px(900.0)), cx);
        let step = px(CASCADE_STEP) * count(cx.windows().len());
        bounds.origin.x += step;
        bounds.origin.y += step;
        WindowBounds::Windowed(bounds)
    });
    let options = WindowOptions {
        window_bounds: Some(bounds),
        // Linux desktops find the window's icon and launcher through it:
        // the Wayland app id and X11 WM_CLASS must match the installed
        // `deck.desktop`. Left unset elsewhere, where GPUI may give it
        // another meaning.
        app_id: cfg!(target_os = "linux").then(|| deck_protocol::paths::APP_ID.to_owned()),
        ..WindowOptions::default()
    };
    let remote_key = match &target {
        Target::Remote { key, .. } => key.clone(),
        Target::Local => None,
    };
    let is_local = matches!(target, Target::Local);
    let expected_key = remote_key.clone();
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        window.set_window_title(&title);
        let connection = Connection::start(addresses, expected_key, is_local, cx);
        let handle = window.window_handle();
        // Before the workspace loads its layout, whose panels look it up.
        cx.global_mut::<Connections>()
            .0
            .insert(handle.window_id(), connection.clone());
        if let Some(key) = remote_key {
            cx.global_mut::<OpenHosts>().0.insert(key, handle);
        }
        if is_local {
            cx.global_mut::<LocalWindow>().0 = Some(handle);
        }
        let view = cx.new(|cx| Workspace::new(connection, target, state_folder, window, cx));
        cx.global_mut::<Views>()
            .0
            .insert(handle.window_id(), view.downgrade());
        if let Some(id) = surface {
            view.update(cx, |view, cx| view.select(id, window, cx));
        }
        view
    });
    cx.spawn(async move |cx| {
        let Err(error) = opened.await else {
            return;
        };
        tracing::error!(error = format!("{error:#}"), "could not open a window");
        // Without its first window the client would run on with nothing on
        // screen and nothing to close.
        if is_local {
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
}

/// How far each new window opens from the one before, in pixels.
const CASCADE_STEP: f32 = 32.0;

/// A window count as a multiplier for pixel arithmetic.
fn count(windows: usize) -> f32 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "a handful of windows, exact in an f32"
    )]
    let windows = windows as f32;
    windows
}

/// The title of a window on another machine's host.
pub(crate) fn host_window_title(machine: &str) -> String {
    format!("{} - {machine}", deck_protocol::paths::window_title())
}

fn saved_bounds(folder: Option<&PathBuf>) -> Option<WindowBounds> {
    window_state::load(folder?).unwrap_or_else(|error| {
        tracing::warn!(
            error = format!("{error:#}"),
            "could not read the saved window"
        );
        None
    })
}

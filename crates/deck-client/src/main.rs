//! The Deck client: a window that shows one host's surfaces in dock tabs.
//!
//! Usage: `deck-client [address]`, connecting to `127.0.0.1:7711` by
//! default. The client draws and sends input; the host owns everything, so
//! closing this window leaves every terminal and editor running.
//!
//! On Windows it is a GUI program, so starting it opens no console window;
//! it logs to `client.log` in its state folder.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod assets;
mod cell_shapes;
mod connection;
mod grid_view;
mod surface_panel;
mod window_state;
mod workspace;

use deck_protocol::DEFAULT_ADDRESS;
use gpui_kit::{AppContext as _, Bounds, KeyBinding, WindowBounds, WindowOptions, px, size};

use crate::connection::{Connection, ConnectionGlobal};
use crate::workspace::{NewClaudeCode, NewCodex, NewNeovim, NewTerminal, Workspace};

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
        cx.bind_keys([
            KeyBinding::new("ctrl-alt-t", NewTerminal, None),
            KeyBinding::new("ctrl-alt-c", NewClaudeCode, None),
            KeyBinding::new("ctrl-alt-x", NewCodex, None),
            KeyBinding::new("ctrl-alt-n", NewNeovim, None),
        ]);
        let connection = Connection::start(address, cx);
        cx.set_global(ConnectionGlobal(connection.clone()));

        let saved_bounds = window_state::load().unwrap_or_else(|error| {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not read the saved window"
            );
            None
        });
        let bounds = saved_bounds.unwrap_or_else(|| {
            WindowBounds::Windowed(Bounds::centered(None, size(px(1400.0), px(900.0)), cx))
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
        gpui_kit::open_window(options, cx, move |window, cx| {
            window.set_window_title(&deck_protocol::paths::window_title());
            cx.new(|cx| Workspace::new(connection, window, cx))
        })
        .detach();
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
}

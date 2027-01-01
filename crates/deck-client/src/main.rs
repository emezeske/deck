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
mod controls;
mod file_ops;
mod fleet;
mod folders;
mod grid_view;
mod home;
mod host_list;
mod hosts;
mod links;
mod pictures;
mod programs;
mod reading;
mod screens;
mod selection;
mod service;
mod session_jobs;
mod style;
mod surface_panel;
mod transfers;
mod tray;
mod upgrades;
mod window_state;
mod workspace;
mod worktree;

use std::collections::HashMap;
use window_state::Placement;

use deck_protocol::{DEFAULT_ADDRESS, control::Checkout};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Global, KeyBinding, WindowBounds, WindowOptions,
    px, size,
};

use crate::connection::{Connection, Connections};
use crate::workspace::{ConnectToHost, Target, Workspace};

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

fn track_quit(cx: &App, monitor: deck_crash::Guard) {
    cx.on_app_quit(move |_| {
        monitor.clean_exit();
        std::future::ready(())
    })
    .detach();
}

fn main() {
    if deck_crash::monitor_mode("client") {
        return;
    }
    #[cfg(feature = "test-support")]
    if std::env::args().nth(1).as_deref() == Some("--test-ui") {
        if deck_protocol::profiling() && std::env::var_os("DECK_STATE_DIR").is_some() {
            deck_crash::init_log("ui-test");
        }
        let monitor = deck_crash::start("client").expect("UI test crash monitor");
        connection::test_ui::run(monitor);
        return;
    }
    match service::launch() {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => {
            service::init_log();
            tracing::error!(%error, "starting Deck");
            std::process::exit(1);
        }
    }
    deck_crash::init_log("client");
    // The supervisor may still be running an older release after an update.
    #[cfg(target_os = "linux")]
    if let Err(error) = deck_protocol::linux::check_desktop() {
        tracing::error!(error = format!("{error:#}"), "starting windows");
        std::process::exit(1);
    }
    let _managed_lock = match service::managed().then(service::claim_gui).transpose() {
        Ok(lock) => lock,
        Err(error) => {
            tracing::error!(%error, "claiming managed client");
            std::process::exit(1);
        }
    };
    let monitor = match deck_crash::start("client") {
        Ok(monitor) => monitor,
        Err(error) => {
            tracing::error!(error = format!("{error:#}"), "starting crash reporting");
            std::process::exit(1);
        }
    };
    if let Err(error) = deck_protocol::paths::client_dir()
        .and_then(|folder| deck_protocol::paths::write_pid_file(&folder, "client.pid"))
    {
        tracing::warn!(
            error = format!("{error:#}"),
            "could not record the client's process id"
        );
    }
    let address = if service::managed() {
        service::address()
    } else {
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| DEFAULT_ADDRESS.to_owned())
    };
    // GPUI opens windows asynchronously. Closing the last workspace can
    // leave no windows for one turn before Home appears.
    let app = gpui_kit::application()
        .with_quit_mode(gpui_kit::QuitMode::Explicit)
        .with_assets(assets::Assets);
    app.run(move |cx| {
        track_quit(cx, monitor);
        gpui_kit::init(cx);
        let pulse = deck_crash::watch_ui();
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
                pulse.tick();
            }
        })
        .detach();
        style::init(cx);
        workspace::register(cx);
        home::register(cx);
        upgrades::register(cx);
        fleet::register(cx);
        cx.set_global(Views::default());
        cx.bind_keys([
            KeyBinding::new("ctrl-shift-q", QuitDeck, None),
            KeyBinding::new("ctrl-shift-t", home::search::Reopen, None),
        ]);
        cx.set_global(Connections::default());
        cx.set_global(OpenHosts::default());
        cx.set_global(LocalWindow::default());
        cx.set_global(LocalAddress(address));
        cx.on_action(|_: &ConnectToHost, cx| host_list::open(cx));
        cx.set_global(ProjectWindows::default());
        cx.set_global(Opening::default());
        cx.on_action(|_: &QuitDeck, cx| cx.quit());
        if service::managed() {
            tray::start(cx);
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(750))
                    .await;
                while cx.update(|cx| cx.windows().is_empty()) {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(250))
                        .await;
                }
                let ready = deck_protocol::paths::client_dir().and_then(|folder| {
                    deck_protocol::paths::write_atomically(
                        &folder.join("ready"),
                        format!(
                            "{} {}",
                            std::process::id(),
                            option_env!("DECK_REVISION").unwrap_or("dev")
                        )
                        .as_bytes(),
                    )
                });
                if let Err(error) = ready {
                    tracing::warn!(%error,"recording client readiness");
                }
            })
            .detach();
        }
        match hosts::open_windows() {
            Ok(Some(windows)) => {
                // Home and remote workspaces also depend on the local directory.
                if !windows.iter().any(|window| window.key == "local") {
                    let address = cx.global::<LocalAddress>().0.clone();
                    cx.background_executor()
                        .spawn(async move {
                            if let Err(error) = connection::connect_or_start_host(&address) {
                                tracing::warn!(%error,"starting the local directory");
                            }
                        })
                        .detach();
                }
                let mut restore = Vec::new();
                let include_home = windows.is_empty() || home::restore();
                for window in windows {
                    let target = if window.key == "local" {
                        Target::Local
                    } else {
                        Target::Remote {
                            machine: window.machine,
                            addresses: window.addresses,
                            key: Some(window.key),
                        }
                    };
                    if let Some(placement) = placement(&target, window.project.as_ref(), true) {
                        restore.push((placement, Some((target, window.project))));
                    }
                }
                if include_home || restore.is_empty() {
                    restore.push((home::placement(true), None));
                }
                // Open back to front. Only the last visible window may take focus.
                restore.sort_by_key(|(placement, _)| placement.order());
                let last = restore.len() - 1;
                for (index, (placement, workspace)) in restore.into_iter().enumerate() {
                    let focus = index == last && !placement.minimized;
                    if let Some((target, project)) = workspace {
                        open_workspace(target, None, project, Some(placement), focus, cx);
                    } else {
                        home::open_at(placement, focus, cx);
                    }
                }
            }
            result => {
                if let Err(error) = result {
                    tracing::error!(%error,"reading open project windows");
                }
                let initial = placement(&Target::Local, None, true);
                open_workspace(Target::Local, None, None, initial, false, cx);
                home::open_at(home::placement(true), true, cx);
            }
        }
        cx.on_window_closed(|cx, window_id| {
            cx.global_mut::<Connections>().0.remove(&window_id);
            let workspace = cx.global_mut::<Views>().0.remove(&window_id).is_some();
            cx.global_mut::<ProjectWindows>()
                .0
                .retain(|_, handle| handle.window_id() != window_id);
            cx.global_mut::<OpenHosts>()
                .0
                .retain(|_, handle| handle.window_id() != window_id);
            let local = &mut cx.global_mut::<LocalWindow>().0;
            if local.is_some_and(|handle| handle.window_id() == window_id) {
                *local = None;
            }
            if cx.windows().is_empty() {
                if workspace {
                    home::open(cx);
                } else if !service::managed() {
                    cx.quit();
                }
            }
        })
        .detach();
    });
}

/// Opens a window on a host, or brings forward the one already open on it.
pub(crate) fn open_host_window(target: Target, cx: &mut App) {
    open_scoped(target, None, None, cx);
}

gpui_kit::actions!(deck, [QuitDeck]);

#[derive(Default)]
struct ProjectWindows(HashMap<(String, String), AnyWindowHandle>);
impl Global for ProjectWindows {}

type Scope = (String, Option<String>);

/// Two navigation results can arrive before GPUI creates the first window.
#[derive(Default)]
struct Opening(HashMap<Scope, Option<deck_protocol::SurfaceId>>);
impl Global for Opening {}

impl Opening {
    fn begin(&mut self, scope: Scope, surface: Option<deck_protocol::SurfaceId>) -> bool {
        match self.0.entry(scope) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(surface);
                true
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if surface.is_some() {
                    entry.insert(surface);
                }
                false
            }
        }
    }
}

fn edit_at(target: Target, path: String, line: u32, column: u32, cx: &mut App) {
    open_file(
        target,
        deck_protocol::files::FileCommand::Edit { path, line, column },
        cx,
    );
}

fn open_file(target: Target, action: deck_protocol::files::FileCommand, cx: &mut App) {
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                use deck_protocol::control::{Command, Reply};
                let Reply::Opened(id) = target.connect()?.call(Command::File(action))? else {
                    anyhow::bail!("no file tab returned")
                };
                Ok::<_, anyhow::Error>((target, id))
            })
            .await;
        cx.update(|cx| match result {
            Ok((target, id)) => open_at(target, Some(id), cx),
            Err(error) => show_error("Cannot open file", &error, cx),
        });
    })
    .detach();
}

fn show_error(title: &'static str, error: &anyhow::Error, cx: &mut App) {
    tracing::error!(%error,"{title}");
    if let Some(window) = cx.active_window() {
        let message = format!("{error:#}");
        // An input handler may still be updating this window.
        cx.defer(move |cx| {
            let _closed = window.update(cx, |_, window, cx| {
                style::alert(title, message, window, cx);
            });
        });
    }
}

fn open_at(target: Target, surface: Option<deck_protocol::SurfaceId>, cx: &mut App) {
    let Some(id) = surface else {
        return open_host_window(target, cx);
    };
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                use anyhow::Context as _;
                use deck_protocol::control::{Command, Reply};
                let Reply::Machine(machine) = target.connect()?.call(Command::Machine)? else {
                    anyhow::bail!("expected machine details")
                };
                let session = machine
                    .sessions
                    .iter()
                    .find(|s| s.id == id)
                    .context("session has closed")?;
                let checkout = session
                    .project
                    .as_ref()
                    .map(|project| {
                        machine
                            .projects
                            .iter()
                            .find(|p| p.project.id == *project)
                            .cloned()
                            .context("checkout missing")
                    })
                    .transpose()?;
                let mut target = target;
                if let Target::Remote { machine: name, .. } = &mut target {
                    *name = machine.name;
                }
                Ok::<_, anyhow::Error>((target, checkout))
            })
            .await;
        cx.update(|cx| match result {
            Ok((target, checkout)) => open_scoped(target, Some(id), checkout, cx),
            Err(error) => show_error("Cannot open session", &error, cx),
        });
    })
    .detach();
}

fn open_scoped(
    target: Target,
    surface: Option<deck_protocol::SurfaceId>,
    project: Option<Checkout>,
    cx: &mut App,
) {
    open_workspace(target, surface, project, None, true, cx);
}

fn open_workspace(
    target: Target,
    surface: Option<deck_protocol::SurfaceId>,
    project: Option<Checkout>,
    restored: Option<Placement>,
    focus: bool,
    cx: &mut App,
) {
    let project_key = project.as_ref().and_then(|p| {
        target
            .key()
            .map(|key| (key.to_owned(), p.project.id.clone()))
    });
    let open = if let Some(key) = &project_key {
        cx.global::<ProjectWindows>().0.get(key).copied()
    } else {
        match &target {
            Target::Local => cx.global::<LocalWindow>().0,
            Target::Remote { key: Some(key), .. } => cx.global::<OpenHosts>().0.get(key).copied(),
            Target::Remote { key: None, .. } => None,
        }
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
    let addresses = match &target {
        Target::Local => vec![cx.global::<LocalAddress>().0.clone()],
        Target::Remote { addresses, .. } => addresses.clone(),
    };
    let Some(placement) = restored.or_else(|| placement(&target, project.as_ref(), false)) else {
        return;
    };
    let defaults = placement.options(focus, || {
        // Each new window a step down and right of the last, so none opens
        // exactly over another and hides it.
        let mut bounds = Bounds::centered(None, size(px(1400.0), px(900.0)), cx);
        let step = px(CASCADE_STEP) * count(cx.windows().len());
        bounds.origin.x += step;
        bounds.origin.y += step;
        WindowBounds::Windowed(bounds)
    });
    let options = WindowOptions {
        // Linux desktops find the window's icon and launcher through it:
        // the Wayland app id and X11 WM_CLASS must match the installed
        // `deck.desktop`. Left unset elsewhere, where GPUI may give it
        // another meaning.
        app_id: cfg!(target_os = "linux").then(|| deck_protocol::paths::APP_ID.to_owned()),
        ..defaults
    };
    let remote_key = match &target {
        Target::Remote { key, .. } => key.clone(),
        Target::Local => None,
    };
    let is_local = matches!(target, Target::Local);
    let expected_key = remote_key.clone();
    let scope = target.key().map(|key| {
        (
            key.to_owned(),
            project.as_ref().map(|checkout| checkout.project.id.clone()),
        )
    });
    if let Some(key) = &scope
        && !cx.global_mut::<Opening>().begin(key.clone(), surface)
    {
        return;
    }
    let pending = scope.clone();
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        let surface = pending
            .and_then(|key| cx.global_mut::<Opening>().0.remove(&key))
            .unwrap_or(surface);
        let connection = Connection::start(addresses, expected_key, is_local, cx);
        let handle = window.window_handle();
        // Before the workspace loads its layout, whose panels look it up.
        cx.global_mut::<Connections>()
            .0
            .insert(handle.window_id(), connection.clone());
        if let Some(key) = project_key {
            cx.global_mut::<ProjectWindows>().0.insert(key, handle);
        } else if let Some(key) = remote_key {
            cx.global_mut::<OpenHosts>().0.insert(key, handle);
        } else if is_local {
            cx.global_mut::<LocalWindow>().0 = Some(handle);
        }
        target.remember(project.clone());
        let view = cx.new(|cx| Workspace::new(connection, target, project, placement, window, cx));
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
        cx.update(|cx| {
            if let Some(key) = scope {
                cx.global_mut::<Opening>().0.remove(&key);
            }
            if cx.windows().is_empty() {
                home::open(cx);
            }
        });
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

fn placement(target: &Target, project: Option<&Checkout>, restart: bool) -> Option<Placement> {
    let folder = match target {
        Target::Local => deck_protocol::paths::client_dir(),
        Target::Remote { key: Some(key), .. } => hosts::state_folder(key),
        Target::Remote { key: None, .. } => return Some(Placement::default()),
    }
    .map_err(|error| tracing::warn!(%error, "cannot keep the layout"))
    .ok();
    let folder = if let Some(checkout) = project {
        let id = &checkout.project.id;
        if id.len() != 36 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            tracing::error!("invalid project id in saved window");
            return None;
        }
        folder.map(|f| f.join("projects").join(id))
    } else {
        folder.map(|f| f.join("general"))
    };
    Some(Placement::read(folder, restart))
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::SurfaceId;

    #[test]
    fn coalesce_pending_navigation_only_for_the_same_host_and_project() {
        let mut opening = Opening::default();
        let scope = ("host".into(), Some("project".into()));
        assert!(opening.begin(scope.clone(), Some(SurfaceId(1))));
        assert!(opening.begin(("host".into(), None), None));
        assert!(opening.begin(("other".into(), scope.1.clone()), None));
        assert!(!opening.begin(scope.clone(), Some(SurfaceId(2))));
        assert!(!opening.begin(scope.clone(), None));
        assert_eq!(opening.0.remove(&scope), Some(Some(SurfaceId(2))));
    }
}

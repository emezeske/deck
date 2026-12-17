//! A window's content: the dock that holds one host's tabs. The layout is
//! saved as it changes, in that host's state folder, and restored at
//! start; a tab whose surface the host still has picks up where it was.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use deck_protocol::{ClientMessage, SurfaceIcon, SurfaceId, SurfaceKind, paths};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{
    DockArea, DockAreaState, DockEvent, DockPlacement, DockSkin, PaneRef, PaneTree, panel_handle,
    register_panel,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Action, App, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Styled as _, Task, Window, actions, div,
    prelude::FluentBuilder as _, px, rgb,
};

use crate::assets;
use crate::connection::{Connection, ConnectionEvent, Connections, Status};
use crate::hosts::{self, HostWindow};
use crate::surface_panel::{self, PANEL_NAME, SavedPanel, SurfacePanel};

actions!(
    deck,
    [
        NewTerminal,
        NewClaudeCode,
        NewCodex,
        NewNeovim,
        NewFiles,
        SearchProject,
        RecentlyClosed,
        ConnectToHost
    ]
);

/// Which host a window shows.
#[derive(Clone, Debug)]
pub(crate) enum Target {
    /// This machine's host, whose state is the client folder's own.
    Local,
    /// Another machine's host: its name for the title, the addresses to
    /// try, and its key when known (from discovery or a saved window; a
    /// typed address learns it at the handshake).
    Remote {
        machine: String,
        addresses: Vec<String>,
        key: Option<String>,
    },
}

/// Changing it makes saved layouts load into a fresh dock instead.
const LAYOUT_VERSION: usize = 1;

/// How long the layout must stay unchanged before it is saved: a drag fires
/// many changes, and one write for it is enough.
const SAVE_DELAY: Duration = Duration::from_millis(500);

/// How long a window waits for its host to say its name.
const NAME_WAIT: Duration = Duration::from_secs(2);

pub(crate) struct Workspace {
    connection: Entity<Connection>,
    target: Target,
    /// Where this host's layout and window bounds are kept, once known.
    state_folder: Option<PathBuf>,
    dock_area: Entity<DockArea>,
    /// Keep pending changes in the workspace, so closing the window before
    /// the timer fires can still flush them.
    save_task: Option<Task<()>>,
    layout_changed: bool,
    pending_bounds: Option<gpui_kit::WindowBounds>,
    pending_selection: Option<SurfaceId>,
    /// Asking the host for its name; dropped with the window.
    naming_task: Option<Task<()>>,
    _subscriptions: Vec<gpui_kit::Subscription>,
}

/// Registers how a saved layout's panels are rebuilt. Call once at start.
pub(crate) fn register(cx: &mut App) {
    register_panel(cx, PANEL_NAME, |context, window, cx| {
        let surface = serde_json::from_value::<SavedPanel>(match context.info() {
            gpui_kit::component::dock::PanelInfo::Panel(value) => value.clone(),
            _ => serde_json::Value::Null,
        })
        .map_or(SurfaceId(0), |saved| SurfaceId(saved.surface));
        // The window's own connection, registered before its layout loads.
        let window_id = window.window_handle().window_id();
        let connection = cx
            .global::<Connections>()
            .0
            .get(&window_id)
            .cloned()
            .expect("a window's connection is registered before its layout loads");
        panel_handle(surface_panel::build(surface, connection, cx))
    });
}

impl Workspace {
    pub(crate) fn new(
        connection: Entity<Connection>,
        target: Target,
        state_folder: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let (dock_area, _skin) = DockSkin::dock_area("deck", Some(LAYOUT_VERSION), window, cx);
        if let Some(folder) = &state_folder {
            restore_layout(&dock_area, folder, window, cx);
            // Finish installing the native window and its tab strip before
            // giving the keyboard to the restored content. Read the current
            // selection then, since Welcome can remove a stale tab meanwhile.
            let restored = dock_area.clone();
            window.on_next_frame(move |window, cx| focus_active_tab(&restored, window, cx));
        }
        let subscriptions = vec![
            // The status line and the notice come from the connection; a
            // change to them emits no event, only a notify.
            cx.observe(&connection, |_, _, cx| cx.notify()),
            cx.observe_window_bounds(window, |this, window, cx| {
                let bounds = crate::window_state::as_opened(window.window_bounds(), window);
                this.pending_bounds = Some(bounds);
                this.schedule_save(cx);
            }),
            cx.subscribe(&dock_area, |this, _, event, cx| {
                if matches!(event, DockEvent::LayoutChanged) {
                    this.layout_changed = true;
                    this.schedule_save(cx);
                }
            }),
            cx.on_release(|this, cx| this.flush(cx)),
            cx.on_app_quit(|this, cx| {
                this.flush(cx);
                std::future::ready(())
            }),
            cx.subscribe_in(
                &connection,
                window,
                |this, _, event, window, cx| match event {
                    // Surfaces the host has but the layout lacks (opened by
                    // another client, or before the layout was saved) get tabs.
                    // Drop tabs closed while disconnected.
                    ConnectionEvent::Connected => {
                        if !this.connected(window, cx) {
                            return;
                        }
                        this.sync_panels(window, cx);
                    }
                    ConnectionEvent::SurfacesChanged => {
                        this.sync_panels(window, cx);
                    }
                    ConnectionEvent::Grid(_)
                    | ConnectionEvent::Folder(..)
                    | ConnectionEvent::Exited(_) => {}
                },
            ),
        ];
        // Only a close the person asks for: quitting closes no window this
        // way, so the windows on other hosts stay recorded and reopen at the
        // next start.
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            let Some(workspace) = weak.upgrade() else {
                return true;
            };
            match &workspace.read(cx).target {
                // The client's first window: closing it quits, leaving the
                // other hosts' windows to reopen with the next start.
                Target::Local => cx.quit(),
                Target::Remote { key: Some(key), .. } => {
                    if let Err(error) = hosts::forget_window(key) {
                        tracing::warn!(
                            error = format!("{error:#}"),
                            "could not record that a host window closed"
                        );
                    }
                }
                Target::Remote { key: None, .. } => {}
            }
            true
        });
        Self {
            connection,
            target,
            state_folder,
            dock_area,
            save_task: None,
            layout_changed: false,
            pending_bounds: None,
            pending_selection: None,
            naming_task: None,
            _subscriptions: subscriptions,
        }
    }

    /// Once connected to another machine's host: its state folder, known now
    /// for a typed address, gets the layout restored from it, and the window
    /// is saved as open, with the address that answered tried first next
    /// time. Returns false when this window goes, being a second one on a
    /// host whose window is open, so it gets no tabs.
    fn connected(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> bool {
        let Target::Remote {
            machine, addresses, ..
        } = &self.target
        else {
            return true;
        };
        let Some((key, answered)) = self.connection.read(cx).host.clone() else {
            return true;
        };
        let key = deck_protocol::secure::key_to_hex(&key);
        // A typed address turns out to be this machine's host, or one whose
        // window is already open (the key was unknown when this opened):
        // that window comes forward and this one goes.
        let this_window = window.window_handle();
        let existing = if self.connection.read(cx).local {
            cx.global::<crate::LocalWindow>().0
        } else {
            cx.global::<crate::OpenHosts>().0.get(&key).copied()
        };
        if let Some(existing) = existing
            && existing.window_id() != this_window.window_id()
        {
            if let Err(error) = existing.update(cx, |_, window, _| window.activate_window()) {
                tracing::debug!(%error, "the window for this host closed meanwhile");
            }
            window.remove_window();
            return false;
        }
        cx.global_mut::<crate::OpenHosts>()
            .0
            .insert(key.clone(), this_window);
        if self.state_folder.is_none() {
            match hosts::state_folder(&key) {
                Ok(folder) => {
                    restore_layout(&self.dock_area, &folder, window, cx);
                    focus_active_tab(&self.dock_area, window, cx);
                    self.state_folder = Some(folder);
                }
                Err(error) => tracing::warn!(
                    error = format!("{error:#}"),
                    "cannot keep this host's layout"
                ),
            }
        }
        let mut ordered = vec![answered.clone()];
        ordered.extend(
            addresses
                .iter()
                .filter(|address| **address != answered)
                .cloned(),
        );
        let saved = hosts::remember_window(&HostWindow {
            key: key.clone(),
            machine: machine.clone(),
            addresses: ordered,
        });
        if let Err(error) = saved {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not record the open host window"
            );
        }
        // A window known only by an address (typed, or saved that way) asks
        // the host for its name, by a discovery query to the address that
        // answered, and takes it once given.
        if addresses.contains(machine) {
            let ask_key = key.clone();
            let ask_address = answered.clone();
            self.naming_task = Some(cx.spawn_in(window, async move |this, cx| {
                let name = cx
                    .background_executor()
                    .spawn(async move { hosts::machine_name_at(&ask_address, &ask_key, NAME_WAIT) })
                    .await;
                let Some(name) = name else {
                    tracing::debug!("the host did not say its name");
                    return;
                };
                if this
                    .update_in(cx, |this, window, cx| this.named(name, window, cx))
                    .is_err()
                {
                    tracing::debug!("the window closed before the host said its name");
                }
            }));
        }
        if let Target::Remote { key: known, .. } = &mut self.target {
            *known = Some(key);
        }
        true
    }

    /// Takes the machine name the host gave: the window's title, and the name
    /// it reopens with.
    fn named(&mut self, name: String, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Target::Remote { machine, key, .. } = &mut self.target else {
            return;
        };
        window.set_window_title(&crate::host_window_title(&name));
        if let Some(key) = key
            && let Err(error) = hosts::rename_window(key, &name)
        {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not record the host window's name"
            );
        }
        *machine = name;
        cx.notify();
    }

    /// Surface ids are local to a host. Look up panels in this window's
    /// dock, even when another window has a tab with the same id.
    fn sync_panels(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let area = self.dock_area.read(cx);
        let mut missing: BTreeSet<_> = self.connection.read(cx).surfaces.keys().copied().collect();
        // panel_handle wraps the entity in a skin. Its view, not the
        // wrapper, is the SurfacePanel. Keep one tab per host surface.
        let stale: Vec<_> = area
            .layout(DockPlacement::Center)
            .into_iter()
            .flat_map(PaneTree::panels)
            .filter_map(|id| area.panel(id)?.view().downcast::<SurfacePanel>().ok())
            .filter(|panel| !missing.remove(&panel.read(cx).surface))
            .collect();
        for panel in stale {
            self.remove_panel(panel, window, cx);
        }
        for surface in missing {
            self.add_panel(surface, window, cx);
        }
        if let Some(id) = self.pending_selection.take() {
            self.select(id, window, cx);
        }
    }

    pub(crate) fn select(
        &mut self,
        surface: SurfaceId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let area = self.dock_area.read(cx);
        let panel = area
            .layout(DockPlacement::Center)
            .into_iter()
            .flat_map(PaneTree::panels)
            .find_map(|id| {
                let panel = area.panel(id)?.view().downcast::<SurfacePanel>().ok()?;
                (panel.read(cx).surface == surface).then(|| (id, panel.read(cx).focus_handle(cx)))
            });
        if let Some((id, focus)) = panel {
            self.pending_selection = None;
            self.dock_area
                .update(cx, |area, cx| area.select_panel(id, window, cx));
            window.focus(&focus, cx);
        } else {
            self.pending_selection = Some(surface);
        }
    }

    fn add_panel(&mut self, surface: SurfaceId, window: &mut Window, cx: &mut Context<'_, Self>) {
        let panel = surface_panel::build(surface, self.connection.clone(), cx);
        let focus = panel.read(cx).focus_handle(cx);
        self.dock_area.update(cx, |area, cx| {
            area.add_panel_view(panel_handle(panel), DockPlacement::Center, None, window, cx);
        });
        window.focus(&focus, cx);
        // The first tab replaces the empty window's own button, which this
        // view draws.
        cx.notify();
    }

    fn remove_panel(
        &mut self,
        panel: Entity<SurfacePanel>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        panel.update(cx, |panel, _| panel.removing_from_layout = true);
        self.dock_area.update(cx, |area, cx| {
            area.remove_panel(panel, window, cx);
        });
        cx.notify();
    }

    /// Opens a surface: on this machine's host in the client's own folder,
    /// on another machine's host in that host's home folder.
    fn open(&self, kind: SurfaceKind, cx: &mut App) {
        let directory = if self.connection.read(cx).local {
            match std::env::current_dir() {
                Ok(directory) => Some(directory.to_string_lossy().into_owned()),
                Err(error) => {
                    tracing::error!(%error, "cannot open a surface: the client's folder is unreadable");
                    return;
                }
            }
        } else {
            None
        };
        self.connection.update(cx, |connection, cx| {
            connection.request(ClientMessage::Open { kind, directory }, cx);
        });
    }

    fn schedule_save(&mut self, cx: &mut Context<'_, Self>) {
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            if let Err(error) = this.update(cx, |this, cx| this.flush(cx)) {
                tracing::debug!(%error, "the window closed before saving");
            }
        }));
    }

    fn flush(&mut self, cx: &App) {
        // Not until the host's folder is known (a typed address, before it
        // answers): its empty layout is nothing to keep.
        let Some(folder) = &self.state_folder else {
            return;
        };
        if self.layout_changed {
            match save_layout(folder, &self.dock_area.read(cx).dump(cx)) {
                Ok(()) => self.layout_changed = false,
                Err(error) => {
                    tracing::warn!(error = format!("{error:#}"), "could not save the layout");
                }
            }
        }
        if let Some(bounds) = self.pending_bounds {
            match crate::window_state::save(folder, bounds) {
                Ok(()) => self.pending_bounds = None,
                Err(error) => tracing::warn!(
                    error = format!("{error:#}"),
                    "could not save the window's bounds"
                ),
            }
        }
    }

    fn status_text(&self, cx: &App) -> String {
        match &self.connection.read(cx).status {
            Status::Connecting => "Connecting to the host...".to_owned(),
            Status::Pairing(code) => format!(
                "This machine is not paired with the host yet. On the host's machine, run: deck-host approve {code}"
            ),
            Status::Connected => String::new(),
            Status::Retrying {
                reason,
                retry_in,
                was_connected: true,
            } => format!(
                "Lost the connection to the host ({reason}); reconnecting in {}",
                seconds(*retry_in)
            ),
            Status::Retrying {
                reason,
                retry_in,
                was_connected: false,
            } => format!(
                "Not connected: {reason}; trying again in {}",
                seconds(*retry_in)
            ),
            Status::Failed(reason) => format!("Not connected: {reason}"),
        }
    }
}

/// A pause as the status line says it.
fn seconds(wait: Duration) -> String {
    format!("{:.1} s", wait.as_secs_f32())
}

fn layout_path(folder: &Path) -> PathBuf {
    folder.join("layout.json")
}

/// Gives the keyboard to the tab on screen in the first tab group of the
/// dock's center: a restored layout's tabs are rebuilt unfocused, so after
/// a restart typing would otherwise reach nothing until a click.
fn focus_active_tab(dock_area: &Entity<DockArea>, window: &mut Window, cx: &mut App) {
    let area = dock_area.read(cx);
    let Some(tree) = area.layout(DockPlacement::Center) else {
        return;
    };
    let mut active = None;
    tree.root().walk(&mut |node| {
        if active.is_none()
            && let PaneRef::Tabs { panels, active_ix } = node.kind()
        {
            active = panels.get(active_ix).copied();
        }
    });
    let Some(panel) = active.and_then(|panel| area.panel(panel).cloned()) else {
        return;
    };
    let focus = panel.focus_handle(cx);
    window.focus(&focus, cx);
}

/// Loads the layout saved in `folder` into the dock, if there is one.
fn restore_layout(dock_area: &Entity<DockArea>, folder: &Path, window: &mut Window, cx: &mut App) {
    match load_layout(folder) {
        Ok(Some(state)) => {
            let loaded = dock_area.update(cx, |area, cx| area.load(state, window, cx));
            if let Err(error) = loaded {
                tracing::warn!(error = format!("{error:#}"), "could not restore the layout");
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                error = format!("{error:#}"),
                "could not read the saved layout"
            );
        }
    }
}

fn load_layout(folder: &Path) -> anyhow::Result<Option<DockAreaState>> {
    let path = layout_path(folder);
    let json = match std::fs::read_to_string(&path) {
        Ok(json) => json,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let state: DockAreaState =
        serde_json::from_str(&json).with_context(|| format!("parsing {}", path.display()))?;
    Ok((state.version == Some(LAYOUT_VERSION)).then_some(state))
}

fn save_layout(folder: &Path, state: &DockAreaState) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(state).context("encoding the layout")?;
    paths::write_atomically(&layout_path(folder), &json)
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let status = self.status_text(cx);
        let new_host = self.connection.read(cx).new_host.clone();
        let muted = cx.theme().muted_foreground;
        let empty = self.dock_area.read(cx).is_empty(DockPlacement::Center, cx);
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .on_action(cx.listener(|_, _: &SearchProject, _, cx| {
                crate::home::search::open(crate::home::search::Scope::All, cx);
            }))
            .on_action(cx.listener(|_, _: &RecentlyClosed, _, cx| {
                crate::home::search::open(crate::home::search::Scope::Recent, cx);
            }))
            .on_action(cx.listener(|this, _: &NewTerminal, _, cx| {
                this.open(
                    SurfaceKind::Terminal {
                        program: None,
                        arguments: Vec::new(),
                    },
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &NewClaudeCode, _, cx| {
                this.open(
                    SurfaceKind::Terminal {
                        program: Some("claude".to_owned()),
                        arguments: Vec::new(),
                    },
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &NewCodex, _, cx| {
                this.open(
                    SurfaceKind::Terminal {
                        program: Some("codex".to_owned()),
                        arguments: Vec::new(),
                    },
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &NewNeovim, _, cx| {
                this.open(SurfaceKind::Neovim, cx);
            }))
            .on_action(cx.listener(|this, _: &NewFiles, _, cx| {
                this.open(SurfaceKind::Files, cx);
            }))
            // A typed address is trusted on first use: say when this is a host
            // this machine has never connected to, with the key to compare,
            // until dismissed or for a while (`Connection::new_host`).
            .when_some(new_host, |workspace, fingerprint| {
                let connection = self.connection.clone();
                workspace.child(
                    h_flex()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .text_sm()
                        .text_color(muted)
                        .child(div().flex_1().min_w_0().child(format!(
                            "A host this machine has not connected to before, key {fingerprint}"
                        )))
                        .child(
                            Button::new("dismiss-new-host")
                                .label("Dismiss")
                                .xsmall()
                                .ghost()
                                .tab_stop(false)
                                .on_click(move |_, _, cx| {
                                    connection.update(cx, Connection::dismiss_new_host);
                                }),
                        ),
                )
            })
            // The connection's trouble, only when there is any.
            .when(!status.is_empty(), |workspace| {
                workspace.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_sm()
                        .text_color(rgb(0x00cc_6666))
                        .child(status),
                )
            })
            // A request the host refused, until dismissed or replaced.
            .when_some(self.connection.read(cx).notice.clone(), |workspace, notice| {
                let connection = self.connection.clone();
                workspace.child(
                    h_flex()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .text_sm()
                        .text_color(rgb(0x00cc_6666))
                        // min_w_0 lets a long message wrap rather than push
                        // Dismiss out of the window.
                        .child(div().flex_1().min_w_0().child(notice))
                        .child(
                            Button::new("dismiss-notice")
                                .label("Dismiss")
                                .xsmall()
                                .ghost()
                                .tab_stop(false)
                                .on_click(move |_, _, cx| {
                                    connection.update(cx, |connection, cx| {
                                        connection.notice = None;
                                        cx.notify();
                                    });
                                }),
                        ),
                )
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.0))
                    .child(self.dock_area.clone())
                    // With no tabs there is no tab bar, and so no "+" in it:
                    // the empty window offers its own.
                    .when(empty, |area| {
                        area.child(
                            v_flex()
                                .absolute()
                                .inset_0()
                                .items_center()
                                .justify_center()
                                .child(new_surface_button("new-surface-empty")),
                        )
                    }),
            )
    }
}

/// The "+" that opens a new tab of a chosen kind: in every tab bar, and in
/// the middle of an empty window.
pub(crate) fn new_surface_button(id: &'static str) -> impl IntoElement {
    Button::new(id)
        .icon(Icon::empty().path("icons/plus.svg"))
        .xsmall()
        .ghost()
        .tab_stop(false)
        .dropdown_menu(|menu, _, _| {
            let item = |menu: PopupMenu,
                        label: &'static str,
                        icon: SurfaceIcon,
                        action: Box<dyn Action>| {
                menu.menu_with_icon(
                    label,
                    Icon::empty()
                        .path(assets::icon_path(icon))
                        .text_color(assets::icon_color(icon)),
                    action,
                )
            };
            let menu = item(
                menu,
                "Claude Code",
                SurfaceIcon::ClaudeCode,
                Box::new(NewClaudeCode),
            );
            let menu = item(menu, "Codex", SurfaceIcon::Codex, Box::new(NewCodex));
            let menu = item(
                menu,
                "Terminal",
                SurfaceIcon::Terminal,
                Box::new(NewTerminal),
            );
            let menu = item(menu, "Neovim", SurfaceIcon::Neovim, Box::new(NewNeovim));
            item(menu, "Files", SurfaceIcon::Files, Box::new(NewFiles))
                .separator()
                .menu("Recently closed agents", Box::new(RecentlyClosed))
                .menu("Deck Home", Box::new(crate::home::OpenHome))
                .menu("Connect to...", Box::new(ConnectToHost))
        })
}

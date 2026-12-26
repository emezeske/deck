//! A window's content: the dock that holds one host's tabs. The layout is
//! saved as it changes, in that host's state folder, and restored at
//! start; a tab whose surface the host still has picks up where it was.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context as _;
use deck_protocol::control::{Checkout, Command, Link};
use deck_protocol::{SurfaceIcon, SurfaceId, SurfaceKind, paths};
use gpui_kit::component::dock::{
    DockArea, DockAreaState, DockEvent, DockPlacement, DockSkin, InsertTarget, PaneRef, PaneTree,
    PanelId, panel_handle, register_panel,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Placement, Sizable as _, TitleBar, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    Action, App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, Render, Styled as _, Task, Window, actions, div,
    prelude::FluentBuilder as _, px,
};

use crate::connection::{Connection, ConnectionEvent, Connections, Status};
use crate::hosts::{self, HostWindow};
use crate::surface_panel::{self, PANEL_NAME, SavedPanel, SurfacePanel};
use crate::{assets, style};

actions!(
    deck,
    [
        SplitRight,
        SplitDown,
        NewTerminal,
        NewClaudeCode,
        NewCodex,
        NewNeovim,
        NewFiles,
        NewGit,
        NewWorktree,
        FindSource,
        SearchProject,
        RecentlyClosed,
        ConnectToHost,
        NextTab,
        PreviousTab
    ]
);

/// Anchor requests to a live tab. Splits can change shape or disappear
/// between asking the host for a session and receiving its id.
#[derive(Clone, Copy)]
pub(crate) struct OpenTarget {
    anchor: PanelId,
    split: Option<Placement>,
}

impl OpenTarget {
    pub(crate) fn tab(anchor: PanelId) -> Self {
        Self {
            anchor,
            split: None,
        }
    }
}

// Some Linux desktops insist on drawing their own title and window buttons.
pub(crate) fn system_title_bar(window: &Window) -> bool {
    cfg!(target_os = "linux")
        && matches!(window.window_decorations(), gpui_kit::Decorations::Server)
}

pub(crate) fn window_options() -> gpui_kit::WindowOptions {
    gpui_kit::WindowOptions {
        #[cfg(target_os = "linux")]
        window_decorations: Some(gpui_kit::WindowDecorations::Client),
        #[cfg(target_os = "linux")]
        window_background: gpui_kit::WindowBackgroundAppearance::Transparent,
        ..TitleBar::window_options()
    }
}

fn terminal(program: Option<&str>) -> SurfaceKind {
    SurfaceKind::Terminal {
        program: program.map(str::to_owned),
        arguments: Vec::new(),
    }
}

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

impl Target {
    fn prefer_address(&mut self, answered: &str, local: bool) {
        if local {
            *self = Self::Local;
        } else if let Self::Remote { addresses, .. } = self {
            addresses.retain(|a| a != answered);
            addresses.insert(0, answered.to_owned());
        }
    }

    pub(crate) fn key(&self) -> Option<&str> {
        match self {
            Self::Local => Some("local"),
            Self::Remote { key, .. } => key.as_deref(),
        }
    }

    pub(crate) fn name(&self) -> String {
        match self {
            Self::Local => paths::machine_name(),
            Self::Remote { machine, .. } => machine.clone(),
        }
    }

    pub(crate) fn connect(&self) -> anyhow::Result<Link> {
        let Self::Remote { key, addresses, .. } = self else {
            return Link::local();
        };
        let key = key.as_ref().context("waiting for host key")?;
        let mut failure = anyhow::anyhow!("host has no address");
        for address in addresses {
            let peer = crate::file_ops::Peer {
                key: key.clone(),
                machine: self.name(),
                address: address.clone(),
                local: false,
            };
            match peer.connect() {
                Ok(link) => return Ok(link),
                Err(e) => failure = e,
            }
        }
        Err(failure)
    }

    pub(crate) fn remember(&self, project: Option<Checkout>) {
        let Some(key) = self.key() else { return };
        let addresses = match self {
            Self::Local => Vec::new(),
            Self::Remote { addresses, .. } => addresses.clone(),
        };
        if let Err(error) = hosts::remember_window(&HostWindow {
            key: key.to_owned(),
            machine: self.name(),
            addresses,
            project,
        }) {
            tracing::error!(%error,"saving open window");
        }
    }
}

/// Changing it makes saved layouts load into a fresh dock instead.
const LAYOUT_VERSION: usize = 2;

/// How long the layout must stay unchanged before it is saved: a drag fires
/// many changes, and one write for it is enough.
const SAVE_DELAY: Duration = Duration::from_millis(500);

/// How long restored tabs wait for a slow or missing host before they are
/// drawn without their names.
const NAMES_WAIT: Duration = Duration::from_secs(1);
/// How long a window waits for its host to say its name.
const NAME_WAIT: Duration = Duration::from_secs(2);

pub(crate) struct Workspace {
    title: gpui_kit::SharedString,
    connection: Entity<Connection>,
    target: Target,
    project: Option<Checkout>,
    controls: Option<Entity<crate::controls::Controls>>,
    /// Where this host's layout and window bounds are kept, once known.
    state_folder: Option<PathBuf>,
    dock_area: Entity<DockArea>,
    /// Restored tabs are not drawn until the host has named them, or this
    /// ends. The dock scrolls to the selected tab only once, when first
    /// drawn, and names arriving later would push it out of view.
    unnamed: Option<Task<()>>,
    /// Keep pending changes in the workspace, so closing the window before
    /// the timer fires can still flush them.
    save_task: Option<Task<()>>,
    layout_changed: bool,
    tracker: Option<Entity<crate::window_state::Tracker>>,
    pending_selection: Option<(SurfaceId, Option<OpenTarget>)>,
    /// Asking the host for its name; dropped with the window.
    naming_task: Option<Task<()>>,
    _subscriptions: Vec<gpui_kit::Subscription>,
}

/// Registers how a saved layout's panels are rebuilt. Call once at start.
pub(crate) fn register(cx: &mut App) {
    crate::grid_view::register(cx);
    cx.bind_keys([
        KeyBinding::new("ctrl-alt-t", NewTerminal, None),
        KeyBinding::new("ctrl-alt-right", SplitRight, None),
        KeyBinding::new("ctrl-alt-down", SplitDown, None),
        KeyBinding::new("ctrl-alt-c", NewClaudeCode, None),
        KeyBinding::new("ctrl-alt-x", NewCodex, None),
        KeyBinding::new("ctrl-alt-n", NewNeovim, None),
        KeyBinding::new("ctrl-alt-f", NewFiles, None),
        KeyBinding::new("ctrl-shift-f", FindSource, None),
        KeyBinding::new("ctrl-shift-h", SearchProject, None),
        KeyBinding::new("ctrl-tab", NextTab, None),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, None),
    ]);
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
    #[cfg(feature = "test-support")]
    pub(crate) fn test_only_set_controls(
        &mut self,
        controls: Entity<crate::controls::Controls>,
        cx: &mut Context<'_, Self>,
    ) {
        self.controls = Some(controls);
        cx.notify();
    }

    pub(crate) fn new(
        connection: Entity<Connection>,
        target: Target,
        project: Option<Checkout>,
        placement: crate::window_state::Placement,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let title = paths::workspace_title(
            project.as_ref().map(|p| p.project.name.as_str()),
            &target.name(),
            paths::instance_name().as_deref(),
        );
        window.set_window_title(&title);
        let state_folder = placement.folder.clone();
        let tracker = crate::window_state::Tracker::watch(placement, window, cx);
        let (dock_area, _skin) = DockSkin::dock_area("deck", Some(LAYOUT_VERSION), window, cx);
        if let Some(folder) = &state_folder {
            restore_layout(&dock_area, folder, window, cx);
        }
        let unnamed = state_folder.is_some().then(|| {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(NAMES_WAIT).await;
                let _closed = this.update_in(cx, Self::show_tabs);
            })
        });
        let updates = crate::upgrades::shared(cx);
        let fleet = crate::fleet::shared(cx);
        let subscriptions = vec![
            // The status line and the notice come from the connection; a
            // change to them emits no event, only a notify.
            cx.observe(&connection, |_, _, cx| cx.notify()),
            cx.observe(&updates, |_, _, cx| cx.notify()),
            // The overview's readings change every poll. Redraw this window
            // only for its count and the badges on its tabs.
            {
                let mut shown = fleet.read(cx).badges().clone();
                cx.observe(&fleet, move |_, fleet, cx| {
                    let badges = fleet.read(cx).badges();
                    if shown != *badges {
                        shown.clone_from(badges);
                        cx.notify();
                    }
                })
            },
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
                        this.show_tabs(window, cx);
                        if let Some(controls) = &this.controls {
                            controls.update(cx, |controls, cx| {
                                controls.reconnect(this.target.clone(), cx);
                            });
                        }
                    }
                    ConnectionEvent::SurfacesChanged => {
                        this.sync_panels(window, cx);
                    }
                    ConnectionEvent::Select(id, target) => this.select_at(*id, *target, window, cx),
                    ConnectionEvent::Split(id, side) => this.split(*id, *side, window, cx),
                    ConnectionEvent::Disconnected
                    | ConnectionEvent::DocumentChanged(_)
                    | ConnectionEvent::Grid(_)
                    | ConnectionEvent::Folder(..)
                    | ConnectionEvent::Restarted(_)
                    | ConnectionEvent::Exited(_) => {}
                },
            ),
        ];
        // Only a close the person asks for: quitting closes no window this
        // way, so the windows on other hosts stay recorded and reopen at the
        // next start.
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            if let Some(workspace) = weak.upgrade() {
                workspace.read(cx).record_close();
            }
            true
        });
        let controls = project.as_ref().map(|item| {
            cx.new(|_| {
                crate::controls::Controls::new(target.clone(), item.clone(), connection.downgrade())
            })
        });
        connection.update(cx, |connection, _| {
            connection.machine = target.name();
            connection.controls.clone_from(&controls);
            connection.dock = Some(dock_area.downgrade());
        });
        Self {
            title: title.into(),
            connection,
            controls,
            target,
            project,
            state_folder,
            dock_area,
            unnamed,
            save_task: None,
            layout_changed: false,
            tracker,
            pending_selection: None,
            naming_task: None,
            _subscriptions: subscriptions,
        }
    }

    /// Starts drawing the restored tabs, and gives the selected one the
    /// keyboard unless something chose another meanwhile.
    fn show_tabs(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.unnamed.take().is_none() {
            return;
        }
        cx.notify();
        let restored = self.dock_area.clone();
        // This frame's callbacks run before it is drawn, and only a drawn
        // tab takes the focus. Read the selection then, since Welcome can
        // remove a stale tab meanwhile.
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| {
                let area = restored.read(cx);
                let chosen = area.layout(DockPlacement::Center).is_some_and(|tree| {
                    tree.panels().into_iter().any(|id| {
                        area.panel(id)
                            .is_some_and(|panel| panel.focus_handle(cx).is_focused(window))
                    })
                });
                if !chosen {
                    focus_active_tab(&restored, window, cx);
                }
            });
        });
    }

    /// Once connected to another machine's host: its state folder, known now
    /// for a typed address, gets the layout restored from it, and the window
    /// is saved as open, with the address that answered tried first next
    /// time. Returns false when this window goes, being a second one on a
    /// host whose window is open, so it gets no tabs.
    fn connected(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> bool {
        if matches!(self.target, Target::Local) {
            return true;
        }
        let Some((key, answered)) = self.connection.read(cx).host.clone() else {
            return true;
        };
        let mut resolved = self.target.clone();
        resolved.prefer_address(&answered, self.connection.read(cx).local);
        if matches!(resolved, Target::Local) {
            // Use the local connection, window registry and saved bounds even
            // when the local General window has not been opened yet.
            self.record_close();
            let project = self.project.clone();
            let selection = self.pending_selection.map(|(id, _)| id);
            cx.defer(move |cx| crate::open_scoped(Target::Local, selection, project, cx));
            window.remove_window();
            return false;
        }
        self.target = resolved;
        if self.project.is_some() {
            self.target.remember(self.project.clone());
            return true;
        }
        let Target::Remote {
            machine, addresses, ..
        } = &self.target
        else {
            return true;
        };
        let key = deck_protocol::secure::key_to_hex(&key);
        // A typed address turns out to be a host whose
        // window is already open (the key was unknown when this opened):
        // that window comes forward and this one goes.
        let this_window = window.window_handle();
        let existing = cx.global::<crate::OpenHosts>().0.get(&key).copied();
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
            match hosts::state_folder(&key).map(|folder| folder.join("general")) {
                Ok(folder) => {
                    restore_layout(&self.dock_area, &folder, window, cx);
                    focus_active_tab(&self.dock_area, window, cx);
                    self.tracker = crate::window_state::Tracker::watch(
                        crate::window_state::Placement::read(Some(folder.clone()), false),
                        window,
                        cx,
                    );
                    self.state_folder = Some(folder);
                }
                Err(error) => tracing::warn!(
                    error = format!("{error:#}"),
                    "cannot keep this host's layout"
                ),
            }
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
        self.target.remember(None);
        true
    }

    /// Takes the machine name the host gave: the window's title, and the name
    /// it reopens with.
    fn named(&mut self, name: String, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Target::Remote { machine, .. } = &mut self.target else {
            return;
        };
        self.title = paths::workspace_title(
            self.project.as_ref().map(|p| p.project.name.as_str()),
            &name,
            paths::instance_name().as_deref(),
        )
        .into();
        window.set_window_title(&self.title);
        self.connection
            .update(cx, |connection, _| connection.machine.clone_from(&name));
        *machine = name;
        self.target.remember(None);
        cx.notify();
    }

    /// Surface ids are local to a host. Look up panels in this window's
    /// dock, even when another window has a tab with the same id.
    fn sync_panels(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let area = self.dock_area.read(cx);
        let mut missing: BTreeSet<_> = self
            .connection
            .read(cx)
            .surfaces
            .values()
            .filter(|info| info.project.as_deref() == self.project_id())
            .map(|info| info.id)
            .collect();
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
        // GPUI inserts into the first tab group and activates the new panel.
        // Only the client that asked for a tab gets the selection reply.
        let active = first_active_panel(self.dock_area.read(cx));
        for surface in missing {
            self.add_panel(surface, active, window, cx);
        }
        if let Some((id, target)) = self.pending_selection.take() {
            self.select_at(id, target, window, cx);
        }
    }

    pub(crate) fn select(
        &mut self,
        surface: SurfaceId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.select_at(surface, None, window, cx);
    }

    pub(crate) fn panel(&self, surface: SurfaceId, cx: &App) -> Option<Entity<SurfacePanel>> {
        let area = self.dock_area.read(cx);
        area.layout(DockPlacement::Center)?
            .panels()
            .into_iter()
            .find_map(|id| {
                let panel = area.panel(id)?.view().downcast::<SurfacePanel>().ok()?;
                (panel.read(cx).surface == surface).then_some(panel)
            })
    }

    fn select_at(
        &mut self,
        surface: SurfaceId,
        target: Option<OpenTarget>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(panel) = self.panel(surface, cx) {
            let id = panel.entity_id().into();
            let focus = panel.read(cx).focus_handle(cx);
            self.pending_selection = None;
            self.dock_area.update(cx, |area, cx| {
                if let Some(target) = target
                    && let Some(tree) = area.layout(DockPlacement::Center)
                    && let Some(node) = tree.find_panel_node(target.anchor)
                {
                    if let Some(side) = target.split {
                        area.split_at(node, id, side, window, cx);
                    } else if tree.find_panel_node(id) != Some(node) {
                        area.move_panel(
                            id,
                            InsertTarget::Tabs {
                                node,
                                ix: None,
                                activate: true,
                            },
                            window,
                            cx,
                        );
                    }
                }
                area.select_panel(id, window, cx);
            });
            window.focus(&focus, cx);
        } else {
            self.pending_selection = Some((surface, target));
        }
    }

    fn add_panel(
        &mut self,
        surface: SurfaceId,
        previous: Option<PanelId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let panel = surface_panel::build(surface, self.connection.clone(), cx);
        let focus = panel.read(cx).focus_handle(cx);
        self.dock_area.update(cx, |area, cx| {
            area.add_panel_view(panel_handle(panel), DockPlacement::Center, None, window, cx);
            if let Some(id) = previous {
                area.select_panel(id, window, cx);
            }
        });
        if previous.is_none() {
            window.focus(&focus, cx);
        }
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

    fn record_close(&self) {
        if let Some(key) = self.target.key()
            && let Err(error) = hosts::forget_window(key, self.project_id())
        {
            tracing::warn!(%error,"could not record that a window closed");
        }
    }

    fn history_project(&self) -> &str {
        self.project_id().unwrap_or(deck_protocol::archive::GENERAL)
    }

    fn search_sessions(&self, cx: &mut App) {
        use crate::home::search::{Scope, open};
        open(Scope::Project(self.history_project().to_owned()), cx);
    }

    fn title_bar(&self, cx: &mut Context<'_, Self>) -> impl IntoElement + use<> {
        let waiting = crate::fleet::shared(cx).read(cx).waiting();
        let label = match waiting {
            0 => deck_protocol::paths::HOME_LABEL.to_owned(),
            1 => "home (1 agent needs you)".into(),
            _ => format!("home ({waiting} agents need you)"),
        };
        let home = style::icon_action(cx, "open-home")
            .icon(Icon::new(gpui_kit::assets::IconName::House))
            .when(waiting > 0, |button| {
                button.child(
                    div()
                        .text_color(style::error())
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .child(waiting.to_string()),
                )
            })
            .tooltip(label.clone())
            .accessibility_label(label)
            .on_click(|_, window, cx| window.dispatch_action(Box::new(crate::home::OpenHome), cx));
        let search = h_flex()
            .absolute()
            .occlude()
            .gap_1()
            .child(home)
            .children(crate::upgrades::button(cx))
            .child(crate::home::search::recent(
                self.history_project().to_owned(),
                cx,
            ));
        let title_bar = style::title_bar(self.title.clone())
            // On Linux the client-side close button bypasses the native callback.
            .on_close_window(cx.listener(|this, _, window, _| {
                this.record_close();
                window.remove_window();
            }));
        // Center on the whole window. Native controls take different space on each side.
        h_flex()
            .relative()
            .flex_none()
            .justify_center()
            .child(div().w_full().child(title_bar))
            .child(search)
    }

    fn project_id(&self) -> Option<&str> {
        self.project.as_ref().map(|p| p.project.id.as_str())
    }

    fn focused(&self, window: &Window, cx: &App) -> Option<PanelId> {
        let area = self.dock_area.read(cx);
        area.layout(DockPlacement::Center)?.panels().find(|id| {
            area.panel(*id)
                .is_some_and(|panel| panel.focus_handle(cx).contains_focused(window, cx))
        })
    }

    /// Selects and focuses the tab `step` places from the focused one in its
    /// own tab group, wrapping at either end. Other groups are untouched.
    fn cycle_tab(&self, step: isize, window: &mut Window, cx: &mut App) {
        let Some(id) = self.focused(window, cx) else {
            return;
        };
        let area = self.dock_area.read(cx);
        let Some(panels) = tab_group(area, id) else {
            return;
        };
        let Some(current) = panels.iter().position(|panel| *panel == id) else {
            return;
        };
        let next = panels[cycled(current, panels.len(), step)];
        if next == id {
            return;
        }
        let Some(focus) = area.panel(next).map(|panel| panel.focus_handle(cx)) else {
            return;
        };
        self.dock_area
            .update(cx, |area, cx| area.select_panel(next, window, cx));
        window.focus(&focus, cx);
    }

    fn split(&self, id: PanelId, side: Placement, window: &mut Window, cx: &mut App) {
        tracing::info!(?side, "split pane");
        let area = self.dock_area.read(cx);
        let Some(tree) = area.layout(DockPlacement::Center) else {
            return;
        };
        let Some(node) = tree.find_panel_node(id) else {
            return;
        };
        let Some(group) = tree.find_node(node) else {
            return;
        };
        let PaneRef::Tabs { panels, .. } = group.kind() else {
            return;
        };
        if panels.len() == 1 {
            self.request_tab(
                terminal(None),
                Some(OpenTarget {
                    anchor: id,
                    split: Some(side),
                }),
                cx,
            );
        } else if let Some(panel) = area.panel(id) {
            let focus = panel.focus_handle(cx);
            self.dock_area
                .update(cx, |area, cx| area.split_at(node, id, side, window, cx));
            window.focus(&focus, cx);
        }
    }

    fn open(&self, kind: SurfaceKind, window: &Window, cx: &mut App) {
        let target = self.focused(window, cx).map(OpenTarget::tab);
        self.request_tab(kind, target, cx);
    }

    fn request_tab(&self, kind: SurfaceKind, target: Option<OpenTarget>, cx: &mut App) {
        let command = match self.project_id() {
            Some(id) => Command::Open {
                project: id.into(),
                kind,
            },
            None => Command::OpenGeneral(kind),
        };
        self.connection.update(cx, |connection, cx| {
            connection.open(command, target, cx);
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

#[test]
fn a_typed_address_identified_as_local_uses_the_local_layout() {
    let mut target = Target::Remote {
        machine: "127.0.0.1:7712".into(),
        addresses: vec!["127.0.0.1:7712".into()],
        key: None,
    };
    target.prefer_address("127.0.0.1:7712", true);
    assert_eq!(target.key(), Target::Local.key());
}

#[test]
fn tools_follow_the_workspace_to_its_new_address() {
    let mut target = Target::Remote {
        machine: "machine".into(),
        key: Some("pinned".into()),
        addresses: vec!["old".into()],
    };
    target.prefer_address("new", false);
    target.prefer_address("new", false);
    assert_eq!(target.key(), Some("pinned"));
    assert!(matches!(target, Target::Remote { addresses, .. } if addresses == ["new", "old"]));
}

fn layout_path(folder: &Path) -> PathBuf {
    folder.join("layout.json")
}

/// Gives the keyboard to the tab on screen in the first tab group of the
/// dock's center: a restored layout's tabs are rebuilt unfocused, so after
/// a restart typing would otherwise reach nothing until a click.
fn focus_active_tab(dock_area: &Entity<DockArea>, window: &mut Window, cx: &mut App) {
    let area = dock_area.read(cx);
    let Some(panel) = first_active_panel(area).and_then(|id| area.panel(id)) else {
        return;
    };
    window.focus(&panel.focus_handle(cx), cx);
}

/// The tabs that share a bar with `id`, in order.
pub(crate) fn tab_group(area: &DockArea, id: PanelId) -> Option<Vec<PanelId>> {
    let tree = area.layout(DockPlacement::Center)?;
    match tree.find_node(tree.find_panel_node(id)?)?.kind() {
        PaneRef::Tabs { panels, .. } => Some(panels.to_vec()),
        PaneRef::Split { .. } => None,
    }
}

/// The index `step` places from `current` among `len` tabs, wrapping.
pub(crate) fn cycled(current: usize, len: usize, step: isize) -> usize {
    let len = isize::try_from(len).expect("a tab group holds far fewer than isize::MAX tabs");
    let current = isize::try_from(current).expect("a tab index is below the group's length");
    usize::try_from((current + step).rem_euclid(len))
        .expect("rem_euclid of a positive length is never negative")
}

#[test]
fn tab_cycling_wraps_both_ways() {
    assert_eq!(cycled(0, 3, 1), 1);
    assert_eq!(cycled(2, 3, 1), 0);
    assert_eq!(cycled(0, 3, -1), 2);
    assert_eq!(cycled(0, 1, 1), 0);
}

fn first_active_panel(area: &DockArea) -> Option<PanelId> {
    let tree = area.layout(DockPlacement::Center)?;
    let mut active = None;
    tree.root().walk(&mut |node| {
        if active.is_none()
            && let PaneRef::Tabs { panels, active_ix } = node.kind()
        {
            active = panels.get(active_ix).copied();
        }
    });
    active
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let status = self.status_text(cx);
        let new_host = self.connection.read(cx).new_host.clone();
        let muted = cx.theme().muted_foreground;
        let empty = self.dock_area.read(cx).is_empty(DockPlacement::Center, cx);
        surface_panel::track_drag(v_flex())
            .size_full()
            .bg(cx.theme().background)
            .capture_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                if event.keystroke.modifiers == gpui_kit::Modifiers::alt()
                    && let Some(controls) = &this.controls
                    && !window.has_active_dialog(cx)
                {
                    controls.update(cx, |controls, cx| controls.shortcut(event, window, cx));
                }
            }))
            .on_action(cx.listener(|this,_:&FindSource,_,cx|{
                if let Some(key)=this.target.key(){crate::home::search::open(crate::home::search::Scope::Source(this.project_id().map(str::to_owned),key.to_owned()),cx);}
            }))
            .on_action(cx.listener(|this, _: &SearchProject, _, cx| this.search_sessions(cx)))
            .on_action(cx.listener(|_, _: &RecentlyClosed, _, cx| {
                crate::home::search::open(crate::home::search::Scope::Recent, cx);
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.cycle_tab(1, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousTab, window, cx| this.cycle_tab(-1, window, cx)))
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                if let Some(id) = this.focused(window,cx) { this.split(id, Placement::Right, window, cx); }
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                if let Some(id) = this.focused(window,cx) { this.split(id, Placement::Bottom, window, cx); }
            }))
            .on_action(cx.listener(|this, _: &NewTerminal, window, cx| {
                this.open(terminal(None), window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewClaudeCode, window, cx| {
                this.open(SurfaceKind::Claude, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewCodex, window, cx| {
                this.open(SurfaceKind::Codex, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewNeovim, window, cx| {
                this.open(SurfaceKind::Neovim, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewWorktree, window, cx| {
                if let Some(id)=this.project_id(){
                    crate::worktree::prompt(this.target.clone(),id.into(),None,window,cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NewGit, window, cx| {
                if this.project.is_some() {
                    this.open(SurfaceKind::Git{module:None}, window, cx);
                } else {
                    this.connection.update(cx, |connection,cx| {
                        connection.notice=Some("Open a project from home to use Git".into());
                        cx.notify();
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &NewFiles, window, cx| {
                this.open(SurfaceKind::Files, window, cx);
            }))
            .when(!system_title_bar(window), |workspace| workspace.child(self.title_bar(cx)))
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
                            style::quiet("dismiss-new-host").label("Dismiss").xsmall()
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
                        .text_color(style::error())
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
                        .text_color(style::error())
                        // min_w_0 lets a long message wrap rather than push
                        // Dismiss out of the window.
                        .child(div().flex_1().min_w_0().child(notice))
                        .child(
                            style::quiet("dismiss-notice").label("Dismiss").xsmall()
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
                    .when(self.unnamed.is_none(), |area| area.child(self.dock_area.clone()))
                    // With no tabs there is no tab bar, and so no "+" in it:
                    // the empty window offers its own.
                    .when(empty, |area| {
                        area.child(
                            v_flex()
                                .absolute()
                                .inset_0()
                                .items_center()
                                .justify_center()
                                .child(new_surface_button("new-surface-empty", None, self.project.is_some(), cx)),
                        )
                    }),
            )
            .children(self.controls.clone())
            .when(self.controls.is_none(), |area| area.child(crate::transfers::bar(window,cx)))
    }
}

/// The "+" that opens a new tab of a chosen kind: in every tab bar, and in
/// the middle of an empty window.
pub(crate) fn new_surface_button(
    id: &'static str,
    focus: Option<gpui_kit::FocusHandle>,
    project: bool,
    cx: &App,
) -> impl IntoElement {
    style::icon_button(cx, id, Icon::empty().path("icons/plus.svg"), "New session")
        .xsmall()
        .tab_stop(false)
        .dropdown_menu(move |menu, window, _| {
            let menu = if let Some(handle) = &focus {
                menu.action_context(handle.clone())
            } else {
                menu
            };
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
            let menu = item(menu, "Files", SurfaceIcon::Files, Box::new(NewFiles));
            item(menu, "Git", SurfaceIcon::Git, Box::new(NewGit))
                .when(project, |menu| {
                    menu.menu("New worktree…", Box::new(NewWorktree))
                })
                .when(focus.is_some(), |menu| {
                    menu.separator()
                        .menu("Split right", Box::new(SplitRight))
                        .menu("Split down", Box::new(SplitDown))
                })
                .separator()
                .menu("Search source", Box::new(FindSource))
                .when(system_title_bar(window), |menu| {
                    menu.menu("Search sessions", Box::new(SearchProject))
                })
                .menu("Recently closed agents", Box::new(RecentlyClosed))
                // Without Deck's title bar there is no Home button.
                .when(system_title_bar(window), |menu| {
                    menu.menu(
                        deck_protocol::paths::HOME_LABEL,
                        Box::new(crate::home::OpenHome),
                    )
                    .menu("Agent updates", Box::new(crate::upgrades::OpenUpdates))
                })
                .menu("Connect to...", Box::new(ConnectToHost))
                .menu("Quit Deck", Box::new(crate::QuitDeck))
        })
}

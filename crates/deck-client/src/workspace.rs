//! The window's content: a toolbar for opening surfaces and the dock that
//! holds their tabs. The layout is saved as it changes and restored at
//! start; a tab whose surface the host still has picks up where it was.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context as _;
use deck_protocol::{ClientMessage, SurfaceIcon, SurfaceId, SurfaceKind, paths};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{
    DockArea, DockAreaState, DockEvent, DockPlacement, DockSkin, panel_handle, register_panel,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    Action, App, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Styled as _, Task, Window, actions, div,
    prelude::FluentBuilder as _, px, rgb,
};

use crate::assets;
use crate::connection::{Connection, ConnectionEvent, ConnectionGlobal, Status};
use crate::surface_panel::{self, PANEL_NAME, SavedPanel};

actions!(deck, [NewTerminal, NewClaudeCode, NewCodex, NewNeovim]);

/// Changing it makes saved layouts load into a fresh dock instead.
const LAYOUT_VERSION: usize = 1;

/// How long the layout must stay unchanged before it is saved: a drag fires
/// many changes, and one write for it is enough.
const SAVE_DELAY: Duration = Duration::from_millis(500);

pub(crate) struct Workspace {
    connection: Entity<Connection>,
    dock_area: Entity<DockArea>,
    /// The pending saves. Replacing one drops, and so cancels, the one
    /// before.
    save_task: Option<Task<()>>,
    window_save_task: Option<Task<()>>,
    _subscriptions: Vec<gpui_kit::Subscription>,
}

/// Registers how a saved layout's panels are rebuilt. Call once at start.
pub(crate) fn register(cx: &mut App) {
    register_panel(cx, PANEL_NAME, |context, _window, cx| {
        let surface = serde_json::from_value::<SavedPanel>(match context.info() {
            gpui_kit::component::dock::PanelInfo::Panel(value) => value.clone(),
            _ => serde_json::Value::Null,
        })
        .map_or(SurfaceId(0), |saved| SurfaceId(saved.surface));
        let connection = cx.global::<ConnectionGlobal>().0.clone();
        panel_handle(surface_panel::build(surface, connection, cx))
    });
}

impl Workspace {
    pub(crate) fn new(
        connection: Entity<Connection>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let (dock_area, _skin) = DockSkin::dock_area("deck", Some(LAYOUT_VERSION), window, cx);
        match load_layout() {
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
        let subscriptions = vec![
            // The status line and the notice come from the connection; a
            // change to them emits no event, only a notify.
            cx.observe(&connection, |_, _, cx| cx.notify()),
            cx.observe_window_bounds(window, |this, window, cx| {
                let bounds = crate::window_state::as_opened(window.window_bounds(), window);
                this.schedule_window_save(bounds, cx);
            }),
            cx.subscribe_in(&dock_area, window, |this, _, event, window, cx| {
                if matches!(event, DockEvent::LayoutChanged) {
                    this.schedule_save(window, cx);
                }
            }),
            cx.subscribe_in(
                &connection,
                window,
                |this, _, event, window, cx| match event {
                    // Surfaces the host has but the layout lacks (opened by
                    // another client, or before the layout was saved) get tabs.
                    // Tabs for surfaces it no longer has (one that failed to
                    // restore) go.
                    ConnectionEvent::Connected => {
                        let surfaces: BTreeSet<SurfaceId> =
                            this.connection.read(cx).surfaces.keys().copied().collect();
                        for surface in this.panels(cx).difference(&surfaces) {
                            this.remove_panel(*surface, window, cx);
                        }
                        for surface in surfaces {
                            this.ensure_panel(surface, window, cx);
                        }
                    }
                    ConnectionEvent::Opened(surface) => this.ensure_panel(*surface, window, cx),
                    ConnectionEvent::Grid(_) | ConnectionEvent::Closed(_) => {}
                },
            ),
        ];
        Self {
            connection,
            dock_area,
            save_task: None,
            window_save_task: None,
            _subscriptions: subscriptions,
        }
    }

    fn panels(&self, cx: &App) -> BTreeSet<SurfaceId> {
        let mut surfaces = BTreeSet::new();
        collect_surfaces(&self.dock_area.read(cx).dump(cx).center, &mut surfaces);
        surfaces
    }

    fn ensure_panel(
        &mut self,
        surface: SurfaceId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.panels(cx).contains(&surface) {
            return;
        }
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
        surface: SurfaceId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(panel) = surface_panel::find(surface, cx) else {
            return;
        };
        self.dock_area.update(cx, |area, cx| {
            area.remove_panel(panel, window, cx);
        });
        cx.notify();
    }

    /// Opens a surface: on this machine's host in the client's own folder,
    /// on another machine's host in that host's home folder.
    fn open(&self, kind: SurfaceKind, cx: &App) {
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
        self.connection
            .read(cx)
            .send(ClientMessage::Open { kind, directory });
    }

    fn schedule_save(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let dock_area = self.dock_area.clone();
        self.save_task = Some(cx.spawn_in(window, async move |_, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            let saved = cx.update(|_, cx| save_layout(&dock_area.read(cx).dump(cx)));
            match saved {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(error = format!("{error:#}"), "could not save the layout");
                }
                Err(error) => tracing::debug!(%error, "the window closed before saving"),
            }
        }));
    }

    fn schedule_window_save(&mut self, bounds: gpui_kit::WindowBounds, cx: &mut Context<'_, Self>) {
        self.window_save_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(SAVE_DELAY).await;
            if let Err(error) = crate::window_state::save(bounds) {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "could not save the window's bounds"
                );
            }
        }));
    }

    fn status_text(&self, cx: &App) -> String {
        match &self.connection.read(cx).status {
            Status::Connecting => "Connecting to the host...".to_owned(),
            Status::Pairing(code) => format!(
                "This machine is not paired with the host yet. On the host's machine, run: deck-host approve {code}"
            ),
            Status::Connected => String::new(),
            Status::Failed(reason) => format!("Not connected: {reason}"),
        }
    }
}

fn collect_surfaces(
    state: &gpui_kit::component::dock::PanelState,
    surfaces: &mut BTreeSet<SurfaceId>,
) {
    if state.panel_name == PANEL_NAME
        && let gpui_kit::component::dock::PanelInfo::Panel(value) = &state.info
        && let Ok(saved) = serde_json::from_value::<SavedPanel>(value.clone())
    {
        surfaces.insert(SurfaceId(saved.surface));
    }
    for child in &state.children {
        collect_surfaces(child, surfaces);
    }
}

fn layout_path() -> anyhow::Result<PathBuf> {
    Ok(paths::client_dir()?.join("layout.json"))
}

fn load_layout() -> anyhow::Result<Option<DockAreaState>> {
    let path = layout_path()?;
    let json = match std::fs::read_to_string(&path) {
        Ok(json) => json,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let state: DockAreaState =
        serde_json::from_str(&json).with_context(|| format!("parsing {}", path.display()))?;
    Ok((state.version == Some(LAYOUT_VERSION)).then_some(state))
}

fn save_layout(state: &DockAreaState) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(state).context("encoding the layout")?;
    paths::write_atomically(&layout_path()?, &json)
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let status = self.status_text(cx);
        let empty = self.panels(cx).is_empty();
        v_flex()
            .size_full()
            .bg(cx.theme().background)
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
            item(menu, "Neovim", SurfaceIcon::Neovim, Box::new(NewNeovim))
        })
}

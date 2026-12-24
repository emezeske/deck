//! A dock tab that shows one host surface: it draws the surface's grid,
//! sends it keys and pastes, and asks the host to resize it to the tab.

mod actions;
mod browser;
mod conversation;
#[cfg(windows)]
pub(crate) use conversation::sotto;
#[cfg(windows)]
mod dictation;
#[cfg(feature = "test-support")]
pub(crate) use conversation::test_composer;
#[cfg(all(windows, feature = "test-support"))]
pub(crate) use dictation::visible as test_only_visible;
mod drops;
pub(crate) use browser::{Native, track_drag};
mod git;
mod preview;
mod scrollbar;
mod subagent;
use crate::links;
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use deck_protocol::{ClientMessage, Key, SurfaceIcon, SurfaceId};
use gpui_kit::component::dock::{BasePanel, Panel, PanelEvent, PanelInfo, PanelState};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::{Placement, Sizable as _, h_flex};
use gpui_kit::{
    App, AppContext as _, ClickEvent, ClipboardItem, Context, Entity, EventEmitter, FocusHandle,
    Focusable, InteractiveElement, IntoElement, KeyDownEvent, Keystroke, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point, Render,
    ScrollDelta, ScrollEvent, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, canvas, div, prelude::FluentBuilder as _, px, svg,
};
use serde::{Deserialize, Serialize};

use crate::assets;
use crate::connection::{Connection, ConnectionEvent, Status};
use crate::grid_view;
use crate::selection::{Geometry, Selection};

/// Two presses this close together are a double-click.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

// A click in any other tab breaks the pair, even in another window.
#[derive(Default)]
struct TitlePress(Option<(gpui_kit::EntityId, Instant)>);

impl gpui_kit::Global for TitlePress {}

impl TitlePress {
    fn double(&mut self, panel: gpui_kit::EntityId, now: Instant) -> bool {
        if let Some((previous, last)) = self.0.take()
            && previous == panel
            && now.duration_since(last) <= DOUBLE_CLICK
        {
            return true;
        }
        self.0 = Some((panel, now));
        false
    }
}

pub(crate) const GRID_MARGIN: Pixels = px(16.);
fn editor_right() -> Pixels {
    GRID_MARGIN + crate::style::SCROLL_GUTTER
}

/// The name saved layouts know this panel by. Never change it.
pub(crate) const PANEL_NAME: &str = "deck.surface";

/// What a saved layout records about the panel.
#[derive(Serialize, Deserialize)]
pub(crate) struct SavedPanel {
    pub(crate) surface: u64,
}

#[cfg(windows)]
struct EditorQuote {
    window: gpui_kit::WindowId,
    source: gpui_kit::WeakEntity<SurfacePanel>,
}
#[cfg(windows)]
impl gpui_kit::Global for EditorQuote {}

#[cfg(windows)]
impl EditorQuote {
    fn selected(window: &Window, cx: &App) -> Option<(String, String)> {
        let source = cx.try_global::<Self>()?;
        if window.window_handle().window_id() != source.window {
            return None;
        }
        let panel = source.source.upgrade()?;
        let panel = panel.read(cx);
        if !panel.focus_handle.is_rendered(window) || !panel.has_selection() {
            return None;
        }
        let (path, relative) = panel.tab_paths(cx)?;
        let name = relative.unwrap_or(path);
        let selection = panel.selection.as_ref()?;
        let text = selection.text();
        if text.trim().is_empty() || text.len() > 32768 {
            return None;
        }
        let longest = text
            .split(|c| c != '`')
            .map(str::len)
            .max()
            .unwrap_or_default();
        let fence = "`".repeat(longest.max(2) + 1);
        let quoted = format!("{name}\n{fence}\n{text}\n{fence}");
        Some((name, quoted))
    }
}

pub(crate) struct SurfacePanel {
    pub(crate) surface: SurfaceId,
    /// Removing a stale or duplicate panel while reconciling a layout must
    /// never close the underlying program.
    pub(crate) removing_from_layout: bool,
    connection: Entity<Connection>,
    focus_handle: FocusHandle,
    input_generation: u64,
    #[cfg(windows)]
    voice: dictation::GridVoice,
    /// The size last asked of the host, shared with the paint closure that
    /// measures the tab.
    requested_size: Rc<Cell<Option<(u16, u16)>>>,
    geometry: Rc<Cell<Option<Geometry>>>,
    selection: Option<Selection>,
    browser: browser::Browser,
    preview: Option<Entity<preview::Preview>>,
    conversation: Option<Entity<conversation::Conversation>>,
    subagent: Option<Entity<subagent::SubagentView>>,
    repository: Option<Entity<git::Repository>>,
    output_subscription: Option<Subscription>,
    hover: Option<links::Link>,
    pressed: Option<(Point<Pixels>, links::Link)>,
    pending_link: Option<gpui_kit::Task<()>>,
    /// Wheel movement not yet a whole line.
    wheel_lines: Cell<f32>,
    scroll: Rc<Cell<Option<u32>>>,
    editor_press: Option<Point<Pixels>>,
    /// The selected tab of its group.
    active: bool,
    blink: Option<gpui_kit::Task<()>>,
    hide_cursor: bool,
    /// Set once the host reports the surface's program ended: the tab keeps
    /// its last screen and stops asking for resizes.
    ended: bool,
    /// The tab's name being edited, while it is.
    renaming: Option<Rename>,
    _connection_events: Subscription,
}

struct Rename {
    input: Entity<InputState>,
    _events: Subscription,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardAction {
    Copy,
    Paste,
}

fn shortcut(key: &Keystroke, selected: bool, icon: Option<SurfaceIcon>) -> Option<ClipboardAction> {
    let modifiers = key.modifiers;
    if modifiers.alt {
        return None;
    }
    let command = cfg!(target_os = "macos") && modifiers.platform && !modifiers.control;
    let control = modifiers.control && !modifiers.platform;
    let shift = modifiers.shift;
    if key.key.eq_ignore_ascii_case("c") && (command || (control && (selected || shift))) {
        return Some(ClipboardAction::Copy);
    }
    // Plain Ctrl+V starts visual block mode in Neovim.
    if key.key.eq_ignore_ascii_case("v")
        && (command || (control && (shift || icon != Some(SurfaceIcon::Neovim))))
    {
        return Some(ClipboardAction::Paste);
    }
    if key.key == "insert" && !modifiers.platform {
        return match (control, shift) {
            (true, false) => Some(ClipboardAction::Copy),
            (false, true) => Some(ClipboardAction::Paste),
            _ => None,
        };
    }
    None
}

impl SurfacePanel {
    pub(crate) fn edit_markdown(&self, cx: &mut Context<'_, Self>) {
        self.open_in_pane(
            deck_protocol::files::FileCommand::Follow {
                surface: self.surface,
                path: String::new(),
            },
            cx,
        );
    }

    fn view_markdown(panel: &Entity<Self>, cx: &App) -> Option<PopupMenuItem> {
        let view = panel.read(cx);
        if view.icon(cx) != Some(SurfaceIcon::Neovim)
            || !view
                .tab_paths(cx)
                .is_some_and(|(path, _)| links::is_markdown(&path))
        {
            return None;
        }
        let weak = panel.downgrade();
        Some(
            PopupMenuItem::new("View Markdown").on_click(move |_, _, cx| {
                let _closed = weak.update(cx, |this, cx| {
                    this.open_in_pane(
                        deck_protocol::files::FileCommand::PreviewEditor(this.surface),
                        cx,
                    );
                });
            }),
        )
    }

    fn open_in_pane(&self, action: deck_protocol::files::FileCommand, cx: &mut Context<'_, Self>) {
        let target = crate::workspace::OpenTarget::tab(cx.entity().entity_id().into());
        let command = deck_protocol::control::Command::File(action);
        self.connection.update(cx, |connection, cx| {
            connection.open(command, Some(target), cx);
        });
    }

    pub(crate) fn new(
        surface: SurfaceId,
        connection: Entity<Connection>,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        #[cfg(windows)]
        dictation::track(cx);
        let subscription = cx.subscribe(&connection, move |this, _, event, cx| match event {
            ConnectionEvent::Folder(id, listing) if *id == this.surface => {
                this.browser.show(*listing.clone());
                cx.notify();
            }
            ConnectionEvent::Grid(id) if *id == this.surface => {
                this.hover = None;
                this.blink = None;
                this.hide_cursor = false;
                if let Some(selection) = &mut this.selection {
                    let grid = this.connection.read(cx).grid(*id);
                    match grid {
                        Some(grid) if selection.matches(&grid) => {
                            if selection.dragging {
                                selection.resume(grid);
                            }
                        }
                        _ => this.selection = None,
                    }
                }
                cx.notify();
            }
            ConnectionEvent::DocumentChanged(id) if *id == this.surface => {
                if let Some(repository) = &this.repository {
                    repository.update(cx, git::Repository::changed);
                }
                if let Some(viewer) = &this.preview {
                    viewer.update(cx, preview::Preview::changed);
                }
            }
            ConnectionEvent::Restarted(id) if *id == this.surface => {
                this.invalidate_session(cx);
                this.selection = None;
                this.ended = !attach(this.connection.read(cx), this.surface);
                this.requested_size.set(None);
                cx.notify();
            }
            ConnectionEvent::Exited(id) if *id == this.surface => {
                this.invalidate_session(cx);
                this.ended = true;
                cx.notify();
            }
            ConnectionEvent::Disconnected => {
                this.invalidate_session(cx);
                if let Some(repository) = &this.repository {
                    repository.update(cx, git::Repository::disconnected);
                }
            }
            // Each time the host welcomes the window, the first time and after
            // every reconnect: a host attaches a tab only for the connection
            // it was asked on, and the size it had is gone with it. Whether
            // the surface has ended is the welcome's word too: a host that
            // restarted while away runs an ended surface's program again,
            // and a tab still marked ended would never resize it.
            ConnectionEvent::Connected => {
                this.selection = None;
                if let Some(peer) = this.peer(cx) {
                    if let Some(chat) = &this.conversation {
                        chat.update(cx, |chat, cx| chat.reconnect(peer.clone(), cx));
                    }
                    if let Some(view) = &this.subagent {
                        view.update(cx, |view, cx| view.reconnect(peer.clone(), cx));
                    }
                    if let Some(preview) = &this.preview {
                        preview.update(cx, |preview, cx| {
                            preview.reconnect(peer.clone());
                            preview.changed(cx);
                        });
                    }
                    if let Some(repository) = &this.repository {
                        repository.update(cx, |repository, cx| repository.reconnect(peer, cx));
                    }
                }
                this.ended = !attach(this.connection.read(cx), this.surface);
                this.requested_size.set(None);
                cx.notify();
            }
            _ => {}
        });
        // A tab made while connected attaches now; one made before (from the
        // saved layout) when the host welcomes the window.
        let ended = matches!(connection.read(cx).status, Status::Connected)
            && !attach(connection.read(cx), surface);
        Self {
            surface,
            removing_from_layout: false,
            connection,
            focus_handle: cx.focus_handle(),
            input_generation: 0,
            #[cfg(windows)]
            voice: dictation::GridVoice::default(),
            requested_size: Rc::new(Cell::new(None)),
            geometry: Rc::new(Cell::new(None)),
            selection: None,
            browser: browser::Browser::default(),
            repository: None,
            output_subscription: None,
            preview: None,
            conversation: None,
            subagent: None,
            hover: None,
            pressed: None,
            pending_link: None,
            wheel_lines: Cell::new(0.0),
            scroll: Rc::default(),
            editor_press: None,
            active: false,
            blink: None,
            hide_cursor: false,
            ended,
            renaming: None,
            _connection_events: subscription,
        }
    }

    /// Replaces the tab's text with an input holding its name. Enter or
    /// clicking away saves it; Escape keeps the old name.
    fn start_rename(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.renaming.is_some() {
            return;
        }
        // The numbered label and ended status belong only to the viewer.
        let Some(info) = self.connection.read(cx).surfaces.get(&self.surface) else {
            return;
        };
        let current = info.title.clone();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(current));
        let events = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            // The input goes away with its focus, so Enter hands the focus
            // back to the tab's content; typing would otherwise reach nothing
            // until a click.
            InputEvent::PressEnter { .. } => {
                this.finish_rename(true, cx);
                window.focus(&this.focus_handle, cx);
            }
            // Focus already went where the person clicked.
            InputEvent::Blur => this.finish_rename(true, cx),
            _ => {}
        });
        // Focused on the next frame, once the input is drawn: a focus handle
        // that is not on screen yet does not take focus.
        let focus_target = input.clone();
        window.on_next_frame(move |window, cx| {
            focus_target.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        });
        self.renaming = Some(Rename {
            input,
            _events: events,
        });
        cx.notify();
    }

    /// Ends renaming, sending the new name to the host when `save` is set.
    /// An empty name gives the tab back its automatic name.
    fn finish_rename(&mut self, save: bool, cx: &mut Context<'_, Self>) {
        let Some(rename) = self.renaming.take() else {
            return;
        };
        if save {
            let name = rename.input.read(cx).value().to_string();
            self.request(
                ClientMessage::Rename {
                    surface: self.surface,
                    name,
                },
                cx,
            );
        }
        cx.notify();
    }

    fn icon(&self, cx: &App) -> Option<SurfaceIcon> {
        self.connection
            .read(cx)
            .surfaces
            .get(&self.surface)
            .map(|info| info.icon)
    }

    /// What the agent in this tab is doing, as Home shows it. None while its
    /// host is unreachable, when the last known state may be wrong.
    fn badge(&self, window: &Window, cx: &mut App) -> Option<crate::style::Indicator> {
        use crate::style::Indicator;
        let machine = crate::file_ops::Peer::from(self.connection.read(cx))?.key;
        let key = (machine, self.surface);
        let fleet = crate::fleet::shared(cx);
        let badge = fleet.read(cx).badges().get(&key).copied();
        // Selecting the tab, activating its window and the agent finishing
        // all redraw the tab bar, so this one place sees each of them.
        if badge == Some(Indicator::Finished) && self.active && window.is_window_active() {
            cx.defer(move |cx| fleet.update(cx, |fleet, cx| fleet.seen(&key, cx)));
            return None;
        }
        badge
    }

    fn title_text(&self, cx: &App) -> SharedString {
        let connection = self.connection.read(cx);
        match connection.surfaces.get(&self.surface) {
            Some(info) => {
                let mut title = assets::tab_title(info.icon, info.id, &info.title);
                if !info.running {
                    title.push_str(" (ended)");
                }
                title.into()
            }
            // Once connected, the host's list is complete: a surface missing
            // from it has ended.
            None if self.ended || matches!(connection.status, Status::Connected) => "Ended".into(),
            None => "...".into(),
        }
    }

    fn request(&self, message: ClientMessage, cx: &mut App) {
        self.connection
            .update(cx, |connection, cx| connection.request(message, cx));
    }

    fn take_size(&self, cx: &App) {
        let connection = self.connection.read(cx);
        if !self.ended && matches!(connection.status, Status::Connected) {
            connection.send(ClientMessage::TakeSize {
                surface: self.surface,
            });
        }
    }

    fn request_restart(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(peer) = self.peer(cx) else {
            crate::show_error("Restart session", &anyhow::anyhow!("Host disconnected"), cx);
            return;
        };
        let id = self.surface;
        let warning = if self.icon(cx) == Some(SurfaceIcon::Terminal) {
            "Running commands will stop and shell state will be lost."
        } else {
            "Any work in progress will stop. Deck will resume the saved conversation."
        };
        Self::confirm(
            "Restart session?",
            format!("{}: {warning}", self.title_text(cx)),
            "Restart",
            window,
            cx,
            move |_, _, cx| {
                cx.spawn(async move |_, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            peer.connect()?
                                .call(deck_protocol::control::Command::RestartSession {
                                    id,
                                    message: None,
                                })
                        })
                        .await;
                    if let Err(error) = result {
                        cx.update(|cx| crate::show_error("Restart session", &error, cx));
                    }
                })
                .detach();
            },
        );
    }
    fn request_close(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        use deck_protocol::control::{Command, Reply};
        if can_close_without_activity(self.icon(cx), self.ended) {
            self.close(cx);
            return;
        }
        let Some(peer) = self.peer(cx) else {
            crate::show_error(
                "Close session",
                &anyhow::anyhow!("Host is disconnected"),
                cx,
            );
            return;
        };
        let surface = self.surface;
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let Reply::Machine(machine) = peer.connect()?.call(Command::Machine)? else {
                        anyhow::bail!("expected agent activity")
                    };
                    Ok(machine.sessions.into_iter().find(|s| s.id == surface))
                })
                .await;
            let _closed = this.update_in(cx, |this, window, cx| match result {
                Ok(Some(session)) => {
                    let question = close_warning(&session.state).map(|reason| {
                        format!(
                            "{}: {reason} Closing stops the agent and archives the session.",
                            this.title_text(cx)
                        )
                    });
                    if let Some(question) = question {
                        Self::confirm(
                            "Close session?",
                            question,
                            "Close",
                            window,
                            cx,
                            |this, _, cx| this.close(cx),
                        );
                    } else {
                        this.close(cx);
                    }
                }
                Ok(None) => {}
                Err(error) => crate::show_error("Check agent activity", &error, cx),
            });
        })
        .detach();
    }

    fn close(&self, cx: &mut App) {
        self.request(
            ClientMessage::Close {
                surface: self.surface,
            },
            cx,
        );
    }

    fn has_selection(&self) -> bool {
        self.selection
            .as_ref()
            .is_some_and(|s| !s.range().is_empty())
    }

    fn invalidate_session(&mut self, cx: &mut App) {
        self.invalidate_drop();
        #[cfg(windows)]
        self.voice.invalidate();
        if let Some(chat) = &self.conversation {
            chat.update(cx, conversation::Conversation::disconnected);
        }
    }

    // A slow transfer must not insert text after the user has moved the
    // cursor, entered other text or reconnected to a restarted session.
    fn invalidate_drop(&mut self) {
        self.input_generation = self.input_generation.wrapping_add(1);
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn test_only_blinking(&self) -> bool {
        self.blink.is_some()
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn test_only_input_generation(&self) -> u64 {
        self.input_generation
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn test_only_selection(&self) -> Option<String> {
        self.selection.as_ref().map(Selection::text)
    }

    fn clipboard(&mut self, action: ClipboardAction, cx: &mut Context<'_, Self>) {
        match action {
            ClipboardAction::Copy => {
                // Keep the selection so a held Ctrl+C cannot interrupt the
                // program on repeat. X11 reports repeats as fresh presses.
                if let Some(selection) = &self.selection {
                    let text = selection.text();
                    if !text.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
            }
            ClipboardAction::Paste => {
                self.invalidate_drop();
                if !self.ended
                    && let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
                {
                    self.request(
                        ClientMessage::Paste {
                            surface: self.surface,
                            text,
                        },
                        cx,
                    );
                }
                self.selection = None;
                cx.notify();
            }
        }
    }

    fn tab_paths(&self, cx: &App) -> Option<(String, Option<String>)> {
        let connection = self.connection.read(cx);
        let info = connection.surfaces.get(&self.surface)?;
        let path = match &info.kind {
            deck_protocol::SurfaceKind::Neovim => {
                connection.grid(self.surface)?.editor_path.clone()?
            }
            deck_protocol::SurfaceKind::Markdown { path } => {
                crate::file_ops::join(&info.directory, path)
            }
            deck_protocol::SurfaceKind::Files => self.browser.listing.path.clone(),
            _ => return None,
        };
        if path.is_empty() {
            return None;
        }
        let root = connection.controls.as_ref().map_or_else(
            || deck_protocol::paths::display_path(&info.directory),
            |controls| controls.read(cx).root(),
        );
        Some(crate::file_ops::tab_paths(&path, &root))
    }

    fn start_selection(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.invalidate_drop();
        window.focus(&self.focus_handle, cx);
        self.take_size(cx);
        self.pending_link = None;
        self.editor_press = (self.icon(cx) == Some(SurfaceIcon::Neovim)
            && event.click_count == 1
            && !event.modifiers.shift)
            .then_some(event.position);
        self.pressed = if event.click_count == 1 && !event.modifiers.shift {
            self.link_at(event.position, cx)
                .map(|link| (event.position, link))
        } else {
            None
        };
        let Some(geometry) = self.geometry.get() else {
            return;
        };
        let Some(grid) = self.connection.read(cx).grid(self.surface) else {
            return;
        };
        if event.modifiers.shift
            && let Some(selection) = &mut self.selection
            && selection.matches(&grid)
        {
            selection.resume(grid);
            selection.extend(geometry, event.position);
        } else {
            self.selection = Selection::begin(grid, geometry, event.position, event.click_count);
        }
        cx.notify();
    }

    fn drag_selection(
        &mut self,
        position: Point<Pixels>,
        release: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        if !selection.dragging {
            return;
        }
        if let Some(geometry) = self.geometry.get()
            && selection.extend(geometry, position)
        {
            cx.notify();
        }
        if release {
            selection.dragging = false;
            if selection.range().is_empty() {
                self.selection = None;
            }
        }
    }

    fn release_selection(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.drag_selection(event.position, true, cx);
        #[cfg(windows)]
        if self.icon(cx) == Some(SurfaceIcon::Neovim) && self.has_selection() {
            let source = cx.weak_entity();
            cx.set_global(EditorQuote {
                window: window.window_handle().window_id(),
                source,
            });
        }
        if let Some(start) = self.editor_press.take()
            && !self.has_selection()
            && !moved(start, event.position)
            && self.pressed.is_none()
            && let Some(geometry) = self.geometry.get()
            && geometry.bounds.contains(&event.position)
        {
            let (row, column) = geometry.cell_at(event.position);
            self.request(
                ClientMessage::EditorClick {
                    surface: self.surface,
                    row,
                    column,
                },
                cx,
            );
            self.hide_cursor = false;
            self.blink = None;
            cx.notify();
        }
        if let Some((start, link)) = self.pressed.take()
            && !self.has_selection()
            && !moved(start, event.position)
            && self.link_at(event.position, cx).as_ref() == Some(&link)
        {
            // Give a second press a chance to select the word.
            self.pending_link = Some(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(275))
                    .await;
                let _closed = this.update_in(cx, |this, window, cx| {
                    this.open_link(link.target, window, cx);
                });
            }));
        }
    }

    fn link_at(&self, point: Point<Pixels>, cx: &App) -> Option<links::Link> {
        let geometry = self.geometry.get()?;
        if !geometry.bounds.contains(&point) {
            return None;
        }
        let (row, column) = geometry.cell_at(point);
        links::at(
            self.connection.read(cx).grid(self.surface)?.as_ref(),
            row,
            column,
        )
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<'_, Self>) {
        self.invalidate_drop();
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        if let Some(action) = shortcut(keystroke, self.has_selection(), self.icon(cx)) {
            self.clipboard(action, cx);
            cx.stop_propagation();
            return;
        }
        if self.selection.take().is_some() {
            cx.notify();
            if keystroke.key == "escape" {
                cx.stop_propagation();
                return;
            }
        }
        // Shift+PageUp and Shift+PageDown move through the scrollback a page
        // (less a line, to keep one in view) at a time, as in most terminals.
        if modifiers.shift && (keystroke.key == "pageup" || keystroke.key == "pagedown") {
            let page = self
                .requested_size
                .get()
                .map_or(1, |(rows, _)| i32::from(rows.saturating_sub(1)).max(1));
            let lines = if keystroke.key == "pageup" {
                page
            } else {
                -page
            };
            self.connection.read(cx).send(ClientMessage::Scroll {
                surface: self.surface,
                lines,
            });
            cx.stop_propagation();
            return;
        }
        let key = Key {
            name: keystroke.key.clone(),
            text: keystroke.key_char.clone(),
            control: modifiers.control,
            alt: modifiers.alt,
            shift: modifiers.shift,
            platform: modifiers.platform,
        };
        self.request(
            ClientMessage::Key {
                surface: self.surface,
                key,
            },
            cx,
        );
        cx.stop_propagation();
    }
}

impl SurfacePanel {
    /// Shift bypasses the program to scroll this window's history.
    /// Fractions of a line from a touchpad add up until they make one.
    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<'_, Self>) {
        let lines = wheel_lines(event.delta, grid_view::cell_size(window, cx).height);
        let total = self.wheel_lines.get() + lines;
        let whole = total.trunc();
        self.wheel_lines.set(total - whole);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "whole lines from one wheel event, far inside an i32"
        )]
        let whole = whole as i32;
        if whole != 0 {
            self.invalidate_drop();
            if self.selection.take().is_some() {
                cx.notify();
            }
            let surface = self.surface;
            let message = if !event.modifiers.shift
                && let Some(geometry) = self.geometry.get()
            {
                let (row, column) = geometry.cell_at(event.position);
                ClientMessage::Wheel {
                    surface,
                    lines: whole,
                    row,
                    column,
                }
            } else {
                ClientMessage::Scroll {
                    surface,
                    lines: whole,
                }
            };
            self.connection.read(cx).send(message);
        }
        cx.stop_propagation();
    }
}

/// What a line delta is multiplied by. GPUI on Linux reports 3 lines a
/// notch and on Windows the system setting, already in lines; on macOS it
/// passes on the `NSEvent` `scrollingDeltaY`, about 1 a notch (more when the
/// wheel spins fast), so a notch would move one line where the other
/// platforms move three. Measured on each with `xtask wheel`.
const LINE_DELTA_SCALE: f32 = if cfg!(target_os = "macos") { 3.0 } else { 1.0 };

/// The lines a wheel event moves, up positive (`LINE_DELTA_SCALE`).
fn wheel_lines(delta: ScrollDelta, cell_height: Pixels) -> f32 {
    match delta {
        ScrollDelta::Lines(delta) => delta.y * LINE_DELTA_SCALE,
        ScrollDelta::Pixels(delta) => f32::from(delta.y) / f32::from(cell_height),
    }
}

impl EventEmitter<PanelEvent> for SurfacePanel {}

impl Focusable for SurfacePanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for SurfacePanel {
    fn panel_name(&self) -> &'static str {
        PANEL_NAME
    }

    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<'_, Self>) {
        self.active = active;
        cx.notify();
    }

    // The dock adds an ellipsis menu for either action. Deck closes
    // individual tabs through the host and has no pane zoom control.
    fn closable(&self, _: &App) -> bool {
        false
    }

    fn zoomable(&self, _: &App) -> bool {
        false
    }

    fn on_removed(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        // Closing the tab ends the surface on the host, and makes it forget
        // one that already ended, which it otherwise brings back on restart.
        // A surface the connected host does not have is only a tab.
        if self.removing_from_layout {
            return;
        }
        self.request_close(window, cx);
    }

    fn dump(&self, _: &App) -> PanelState {
        let mut state = PanelState::new(PANEL_NAME);
        let saved = SavedPanel {
            surface: self.surface.0,
        };
        match serde_json::to_value(saved) {
            Ok(value) => state.info = PanelInfo::panel(value),
            Err(error) => tracing::error!(%error, "could not save a panel"),
        }
        state
    }
}

impl Panel for SurfacePanel {
    /// The tab: the icon for what runs in it, then the text worth reading,
    /// or an input while it is being renamed. Double-clicking it, or
    /// choosing Rename from its right-click menu, starts renaming.
    fn title(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let text = self.title_text(cx);
        let agent = matches!(
            self.icon(cx),
            Some(SurfaceIcon::Codex | SurfaceIcon::ClaudeCode)
        );
        let weak = cx.entity().downgrade();
        #[cfg(windows)]
        let text = if self.grid_recording(cx)
            || self
                .conversation
                .as_ref()
                .is_some_and(|chat| chat.read(cx).recording())
        {
            format!("● {text}").into()
        } else {
            text
        };
        h_flex()
            .id(("tab-title", self.surface.0))
            .gap_1p5()
            .items_center()
            .children(self.icon(cx).map(|icon| {
                crate::style::icon(
                    svg()
                        .path(assets::icon_path(icon))
                        .size_full()
                        .text_color(assets::icon_color(icon)),
                    self.badge(window, cx),
                )
            }))
            .map(|tab| match &self.renaming {
                Some(rename) => tab.child(Input::new(&rename.input).xsmall().w(px(180.0))),
                None => tab.child(text),
            })
            .when(self.renaming.is_none(), |tab| {
                let close = crate::style::icon_button(
                    cx,
                    ("close-tab", self.surface.0),
                    gpui_kit::assets::IconName::X,
                    "Close session",
                );
                tab.child(close.xsmall().on_click(cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.request_close(window, cx);
                })))
            })
            // The second press's release, not the press itself: the tab
            // selects itself on release and focuses its panel, which would
            // take focus straight back from the rename input.
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, window, cx| {
                    // Timed here rather than read from the event's click
                    // count, which GPUI on Windows leaves at 1 when a slow
                    // frame separates the two presses.
                    if this.renaming.is_some() {
                        return;
                    }
                    let panel = cx.entity().entity_id();
                    if cx.default_global::<TitlePress>().double(panel, Instant::now()) {
                        this.start_rename(window, cx);
                    } else {
                        this.take_size(cx);
                    }
                }),
            )
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.renaming.is_some() && event.keystroke.key == "escape" {
                    this.finish_rename(false, cx);
                    window.focus(&this.focus_handle, cx);
                    cx.stop_propagation();
                }
            }))
            // The dock only handles middle clicks for its own Close action.
            .on_aux_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                if event.is_middle_click() {
                    cx.stop_propagation();
                    this.request_close(window,cx);
                }
            }))
            .context_menu(move |mut menu, _, cx| {
                let Some(panel) = weak.upgrade() else {return menu;};
                if panel.read(cx).icon(cx) == Some(SurfaceIcon::Markdown) {
                    let edit = weak.clone();
                    menu = menu.item(PopupMenuItem::new("Edit in Neovim").on_click(move |_, _, cx| {
                        let _closed = edit.update(cx, |this, cx| this.edit_markdown(cx));
                    }));
                } else if let Some(item) = Self::view_markdown(&panel, cx) {
                    menu = menu.item(item);
                }
                if let Some((path, relative)) = panel.read(cx).tab_paths(cx) {
                    for (label, value) in [("Copy path", Some(path)), ("Copy relative path", relative)] {
                        if let Some(value) = value {
                            menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(value.clone()));
                            }));
                        }
                    }
                }
                let id = panel.entity_id().into();
                for (label, side) in [("Split right", Placement::Right), ("Split down", Placement::Bottom)] {
                    let connection = panel.read(cx).connection.clone();
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        connection.update(cx, |_, cx| cx.emit(ConnectionEvent::Split(id, side)));
                    }));
                }
                menu = menu.separator();
                let rename = weak.clone();
                let close = weak.clone();
                let mut menu = if agent {
                    let fork = weak.clone();
                    menu.item(PopupMenuItem::new("Fork").on_click(move |_, window, cx| {
                        if let Some(panel) = fork.upgrade() {
                            panel.update(cx, |panel, cx| panel.fork(window, cx));
                        }
                    }))
                } else {
                    menu
                };
                let view=panel.read(cx);
                if agent && let Some(peer)=view.peer(cx)
                    && let Some(project)=view.connection.read(cx).surfaces.get(&view.surface).and_then(|s|s.project.clone()) {
                    let id=view.surface;
                    menu=menu.item(PopupMenuItem::new("Fork into new worktree…").on_click(move |_,window,cx|{
                        crate::worktree::prompt(peer.target(),project.clone(),Some(id),window,cx);
                    }));
                }
                if matches!(panel.read(cx).icon(cx),Some(SurfaceIcon::ClaudeCode | SurfaceIcon::Codex | SurfaceIcon::Terminal)){
                    let restart=weak.clone();
                    menu=menu.item(PopupMenuItem::new("Restart session").on_click(move |_,window,cx|{
                        let _closed=restart.update(cx,|this,cx|this.request_restart(window,cx));
                    }));
                }
                if agent && let Some(info)=view.connection.read(cx).surfaces.get(&view.surface) {
                    let name=assets::tab_title(info.icon,info.id,&info.title);
                    menu=menu.item(PopupMenuItem::new("Copy session name").on_click(move |_,_,cx|{
                        cx.write_to_clipboard(ClipboardItem::new_string(name.clone()));
                    }));
                }
                menu.item(PopupMenuItem::new("Rename").on_click(move |_, window, cx| {
                    // A tab closed while its menu was open has nothing to
                    // rename.
                    let _renamed = rename
                        .update(cx, |panel, cx| panel.start_rename(window, cx))
                        .is_ok();
                }))
                .item(PopupMenuItem::new("Close").on_click(move |_, window, cx| {
                    if let Some(panel) = close.upgrade() {
                        panel.update(cx, |panel, cx| panel.request_close(window,cx));
                    }
                }))
            })
    }

    fn title_suffix(
        &mut self,
        _: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<impl IntoElement> {
        Some(crate::workspace::new_surface_button(
            "new-surface",
            Some(self.focus_handle.clone()),
            self.connection
                .read(cx)
                .surfaces
                .get(&self.surface)
                .is_some_and(|s| s.project.is_some()),
            cx,
        ))
    }

    fn inner_padding(&self, _: &App) -> bool {
        false
    }
}

fn can_close_without_activity(icon: Option<SurfaceIcon>, ended: bool) -> bool {
    // A restored tab has no icon before Welcome. Queuing Close now could
    // stop an agent before we know it needs confirmation.
    icon.is_some_and(|icon| ended || !matches!(icon, SurfaceIcon::Codex | SurfaceIcon::ClaudeCode))
}

fn close_warning(state: &str) -> Option<&'static str> {
    match state {
        "idle" | "ended" => None,
        "working" => Some("The agent is working."),
        "approval" => Some("The agent is waiting for approval."),
        "waiting" => Some("The agent is waiting for a message."),
        _ => Some("The agent has not reported that it is idle."),
    }
}

fn moved(start: Point<Pixels>, end: Point<Pixels>) -> bool {
    (start.x - end.x).abs() > px(3.) || (start.y - end.y).abs() > px(3.)
}

impl Render for SurfacePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        if let Some(info) = self
            .connection
            .read(cx)
            .surfaces
            .get(&self.surface)
            .filter(|info| info.kind.native())
            .cloned()
        {
            if self.conversation.is_none()
                && let Some(peer) = self.peer(cx)
            {
                let panel = cx.weak_entity();
                self.conversation = Some(
                    cx.new(|cx| conversation::Conversation::new(panel, peer, &info, window, cx)),
                );
            }
            return div()
                .track_focus(&self.focus_handle)
                .size_full()
                .relative()
                .children(self.conversation.clone())
                .children(self.status_bar(cx))
                .map(|view| drops::target(self, view, cx))
                .into_any_element();
        }
        if let Some(info) = self
            .connection
            .read(cx)
            .surfaces
            .get(&self.surface)
            .filter(|info| matches!(info.kind, deck_protocol::SurfaceKind::Subagent { .. }))
            .cloned()
        {
            if self.subagent.is_none()
                && let Some(peer) = self.peer(cx)
            {
                self.subagent = Some(cx.new(|cx| subagent::SubagentView::new(peer, &info, cx)));
            }
            return div()
                .track_focus(&self.focus_handle)
                .size_full()
                .children(self.subagent.clone())
                .into_any_element();
        }
        if self.icon(cx) == Some(SurfaceIcon::Output)
            && let Some(controls) = self.connection.read(cx).controls.clone()
        {
            self.output_subscription
                .get_or_insert_with(|| cx.observe(&controls, |_, _, cx| cx.notify()));
            let logs = controls.update(cx, |controls, cx| controls.logs(cx));
            return div()
                .track_focus(&self.focus_handle)
                .size_full()
                .child(logs)
                .into_any_element();
        }
        if self.icon(cx) == Some(SurfaceIcon::Markdown) {
            if self.preview.is_none()
                && let Some(peer) = self.peer(cx)
                && let Some(info) = self
                    .connection
                    .read(cx)
                    .surfaces
                    .get(&self.surface)
                    .cloned()
            {
                self.preview = Some(cx.new(|cx| preview::Preview::new(peer, info, cx)));
            }
            return div()
                .track_focus(&self.focus_handle)
                .size_full()
                .relative()
                .children(self.preview.clone())
                .children(self.status_bar(cx))
                .map(|view| drops::target(self, view, cx))
                .into_any_element();
        }
        if self.icon(cx) == Some(SurfaceIcon::Git) {
            if self.repository.is_none()
                && let Some(peer) = self.peer(cx)
                && let Some(project) = self
                    .connection
                    .read(cx)
                    .surfaces
                    .get(&self.surface)
                    .and_then(|s| s.project.clone())
            {
                self.repository = Some(
                    cx.new(|cx| git::Repository::new(peer, project, self.surface, window, cx)),
                );
            }
            return div()
                .track_focus(&self.focus_handle)
                .size_full()
                .children(self.repository.clone())
                .into_any_element();
        }
        if self.icon(cx) == Some(SurfaceIcon::Files) {
            return self.render_files(cx).into_any_element();
        }
        let editor = self.icon(cx) == Some(SurfaceIcon::Neovim);
        #[cfg(windows)]
        self.bind_dictation(window, cx);
        let grid = self.connection.read(cx).grid(self.surface);
        let viewport = grid.as_ref().and_then(|g| g.viewport);
        self.flush_scroll(window, cx);
        let focused = window.is_window_active() && self.focus_handle.is_focused(window);
        // Schedule only from a visible panel. Hidden tabs stop after one tick.
        let blinking =
            focused && !self.ended && grid.as_ref().is_some_and(|grid| grid.cursor.is_some());
        if !blinking {
            self.blink = None;
            self.hide_cursor = false;
        } else if self.blink.is_none() {
            self.blink = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(530))
                    .await;
                let _closed = this.update(cx, |this, cx| {
                    this.blink = None;
                    this.hide_cursor = !this.hide_cursor;
                    cx.notify();
                });
            }));
        }
        let hide_cursor = self.hide_cursor;
        let connection = self.connection.clone();
        let surface = self.surface;
        let requested_size = Rc::clone(&self.requested_size);
        let geometry = Rc::clone(&self.geometry);
        let selection = self.selection.as_ref().map_or(0..0, Selection::range);
        let link = self.hover.as_ref().map_or(0..0, |link| link.range.clone());
        let weak = cx.entity().downgrade();
        let ended = self.ended;
        let content = div()
            .id(("surface", surface.0))
            .track_focus(&self.focus_handle)
            .key_context("Surface")
            .pl(GRID_MARGIN)
            .py(px(4.))
            .pr(if editor { editor_right() } else { GRID_MARGIN })
            .overflow_hidden()
            .bg(crate::style::background())
            .on_key_down(cx.listener(Self::on_key_down))
            .map(|element| {
                if self.hover.is_some() {
                    element.cursor_pointer()
                } else {
                    element.cursor_text()
                }
            })
            .on_mouse_down(MouseButton::Left, cx.listener(Self::start_selection))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.hover = this.link_at(event.position, cx);
                    window.focus(&this.focus_handle, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    if this
                        .pressed
                        .as_ref()
                        .is_some_and(|(start, _)| moved(*start, event.position))
                    {
                        this.pressed = None;
                    }
                    this.drag_selection(event.position, false, cx);
                } else {
                    let hover = this.link_at(event.position, cx);
                    if hover != this.hover {
                        this.hover = hover;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::release_selection))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::release_selection))
            .on_scroll(cx.listener(Self::on_scroll))
            .size_full()
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let cell = grid_view::cell_size(window, cx);
                        geometry.set(Some(Geometry { bounds, cell }));
                        let size = grid_view::fit(bounds, cell);
                        // A saved panel may draw before Welcome. The host
                        // has no view to resize until we've sent Attach.
                        if !ended
                            && requested_size.get() != Some(size)
                            && matches!(connection.read(cx).status, Status::Connected)
                        {
                            requested_size.set(Some(size));
                            connection.read(cx).send(ClientMessage::Resize {
                                surface,
                                rows: size.0,
                                columns: size.1,
                            });
                        }
                        cell
                    },
                    move |bounds, cell, window, cx| {
                        if deck_protocol::profiling()
                            && let Some(view) = viewport
                        {
                            tracing::info!(?surface, top = view.top, "paint viewport");
                        }
                        grid_view::paint(
                            grid.as_ref(),
                            bounds,
                            cell,
                            focused,
                            &grid_view::Highlights {
                                hide_cursor,
                                selection,
                                link,
                            },
                            window,
                            cx,
                        );
                    },
                )
                .size_full(),
            )
            .context_menu(move |menu, _, cx| {
                let Some(panel) = weak.upgrade() else {
                    return menu;
                };
                let can_copy = panel.read(cx).has_selection();
                let ended = panel.read(cx).ended;
                let item = |label: &'static str, action, disabled| {
                    let weak = weak.clone();
                    PopupMenuItem::new(label)
                        .disabled(disabled)
                        .on_click(move |_, window, cx| {
                            if let Some(panel) = weak.upgrade() {
                                panel.update(cx, |panel, cx| {
                                    window.focus(&panel.focus_handle, cx);
                                    panel.clipboard(action, cx);
                                });
                            }
                        })
                };
                let menu = menu
                    .item(item("Copy", ClipboardAction::Copy, !can_copy))
                    .item(item("Paste", ClipboardAction::Paste, ended));
                let menu = if let Some(item) = Self::view_markdown(&panel, cx) {
                    menu.item(item)
                } else {
                    menu
                };
                let Some(link) = panel.read(cx).hover.clone() else {
                    return menu;
                };
                let url = matches!(link.target, links::Target::Url(_));
                let target = link.target.clone();
                let weak = weak.clone();
                menu.item(
                    PopupMenuItem::new(if url { "Open Link" } else { "Open Path" }).on_click(
                        move |_, window, cx| {
                            if let Some(panel) = weak.upgrade() {
                                panel.update(cx, |panel, cx| {
                                    panel.open_link(target.clone(), window, cx);
                                });
                            }
                        },
                    ),
                )
                .item(
                    PopupMenuItem::new(if url { "Copy Link" } else { "Copy Path" }).on_click(
                        move |_, _, cx| {
                            let (links::Target::Url(value)
                            | links::Target::Path { path: value, .. }) = &link.target;
                            cx.write_to_clipboard(ClipboardItem::new_string(value.clone()));
                        },
                    ),
                )
            });
        #[cfg(windows)]
        let content = self.with_dictation(content, editor, window, cx);
        div()
            .size_full()
            .relative()
            .child(content)
            .when_some(viewport, |panel, view| panel.child(self.scrollbar(view)))
            .children(self.status_bar(cx))
            .map(|view| drops::target(self, view, cx))
            .into_any_element()
    }
}

/// Only running surfaces have a grid the host can send. A saved layout
/// can also contain a tab closed while the window was away.
fn attach(connection: &Connection, surface: SurfaceId) -> bool {
    if !connection
        .surfaces
        .get(&surface)
        .is_some_and(|info| info.running)
    {
        return false;
    }
    if connection
        .surfaces
        .get(&surface)
        .is_some_and(|s| s.icon == SurfaceIcon::Output)
    {
        return true;
    }
    connection.send(ClientMessage::Attach { surface });
    true
}

/// Builds a panel, for a new surface or one a saved layout names.
pub(crate) fn build(
    surface: SurfaceId,
    connection: Entity<Connection>,
    cx: &mut App,
) -> Entity<SurfacePanel> {
    cx.new(|cx| SurfacePanel::new(surface, connection, cx))
}

#[cfg(test)]
mod tests {
    use gpui_kit::point;

    use super::*;

    #[test]
    fn only_consecutive_clicks_on_the_same_tab_start_a_rename() {
        let mut press = TitlePress::default();
        let start = Instant::now();
        let mut double =
            |panel: u64, millis| press.double(panel.into(), start + Duration::from_millis(millis));
        assert!(!double(1, 0));
        assert!(!double(2, 100));
        assert!(!double(1, 200));
        assert!(!double(2, 300));
        assert!(double(2, 400));
        assert!(!double(2, 500));
        assert!(!double(2, 1100));
    }

    #[test]
    fn a_restored_tab_cannot_queue_a_close_before_welcome() {
        assert!(!can_close_without_activity(None, false));
        for agent in [SurfaceIcon::ClaudeCode, SurfaceIcon::Codex] {
            assert!(!can_close_without_activity(Some(agent), false));
            assert!(can_close_without_activity(Some(agent), true));
        }
        assert!(can_close_without_activity(
            Some(SurfaceIcon::Terminal),
            false
        ));
    }

    #[test]
    fn closing_an_agent_requires_positive_idle_or_exit_status_to_skip_confirmation() {
        for state in ["working", "waiting", "approval", "online", "unknown"] {
            assert!(close_warning(state).is_some());
        }
        for state in ["idle", "ended"] {
            assert!(close_warning(state).is_none());
        }
    }

    #[test]
    fn clipboard_keys_preserve_interrupts_and_editor_visual_block() {
        use ClipboardAction::{Copy, Paste};
        let action = |key: &'static str, selected, icon| {
            shortcut(&Keystroke::parse(key).unwrap(), selected, Some(icon))
        };
        for icon in [
            SurfaceIcon::Terminal,
            SurfaceIcon::Codex,
            SurfaceIcon::ClaudeCode,
            SurfaceIcon::Neovim,
        ] {
            assert_eq!(action("ctrl-c", false, icon), None);
            assert_eq!(action("ctrl-c", true, icon), Some(Copy));
            assert_eq!(action("ctrl-shift-c", false, icon), Some(Copy));
            assert_eq!(action("ctrl-shift-v", false, icon), Some(Paste));
            assert_eq!(action("ctrl-alt-v", false, icon), None);
            assert_eq!(
                action("ctrl-v", false, icon),
                (icon != SurfaceIcon::Neovim).then_some(Paste)
            );
            if cfg!(target_os = "macos") {
                assert_eq!(action("cmd-c", true, icon), Some(Copy));
                assert_eq!(action("cmd-v", false, icon), Some(Paste));
            }
        }
    }

    #[test]
    fn a_wheel_notch_moves_the_lines_the_platform_reports_and_pixels_by_the_cell() {
        // What GPUI reports for one notch up: 3 lines on Linux and (by
        // default) Windows, 1 on macOS.
        let reported = if cfg!(target_os = "macos") { 1.0 } else { 3.0 };
        let notch = ScrollDelta::Lines(point(0.0, reported));
        assert!((wheel_lines(notch, px(17.0)) - 3.0).abs() < f32::EPSILON);
        let touchpad = ScrollDelta::Pixels(point(px(0.0), px(-34.0)));
        assert!((wheel_lines(touchpad, px(17.0)) + 2.0).abs() < f32::EPSILON);
    }
}

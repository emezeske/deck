//! A Files view owns only presentation state. Every path used for an
//! operation is captured before the user can navigate away on another client.
mod captured;
use super::{SurfacePanel, actions::Job};
use crate::{
    file_ops::{Selection, join, size},
    links::Target,
    style,
};
use deck_protocol::files::{Entry, FileCommand as Action, Kind, Listing, Navigation};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _, h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, PopupMenuItem},
};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, ExternalDragPayload, ExternalPaths,
    FileDragPaths, Global, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, NavigationDirection, ParentElement as _, Render, ScrollStrategy,
    StatefulInteractiveElement as _, Styled as _, Subscription, UniformListScrollHandle, Window,
    div, prelude::FluentBuilder as _, px, uniform_list,
};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Sort {
    #[default]
    Name,
    Size,
    Type,
    Modified,
}

impl Sort {
    fn column<T: gpui_kit::Styled>(self, cell: T) -> T {
        match self {
            Self::Name => cell.flex_1().min_w_0(),
            Self::Type => cell.w(px(78.)),
            Self::Size => cell.w(px(82.)).text_right(),
            Self::Modified => cell.w(px(157.)).pl_4(),
        }
    }
}

fn file_row() -> gpui_kit::Div {
    h_flex().w_full().h(px(28.)).pl_3().pr_5().gap_2()
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Columns {
    Name,
    Size,
    #[default]
    All,
}

impl Columns {
    fn for_width(width: gpui_kit::Pixels) -> Self {
        if width < px(290.) {
            Self::Name
        } else if width < px(570.) {
            Self::Size
        } else {
            Self::All
        }
    }

    fn shows(self, field: Sort) -> bool {
        match field {
            Sort::Name => true,
            Sort::Size => self != Self::Name,
            Sort::Type | Sort::Modified => self == Self::All,
        }
    }
}

#[derive(Default)]
pub(super) struct Browser {
    columns: Columns,
    pub(super) listing: Listing,
    selected: BTreeSet<String>,
    cursor: Option<usize>,
    anchor: Option<usize>,
    sort: Sort,
    descending: bool,
    scroll: UniformListScrollHandle,
    input: Option<(Entity<InputState>, Subscription)>,
    search: Option<(String, Instant)>,
    pub(super) message: Option<String>,
    pub(super) job: Option<Job>,
}

#[derive(Default)]
struct Clipboard(Option<Selection>);
impl Global for Clipboard {}

pub(super) struct Drag(pub(super) std::rc::Rc<Selection>);
pub(crate) fn track_drag(area: gpui_kit::Div) -> gpui_kit::Div {
    area.on_drag_move(captured::moved)
}

struct Badge(String, gpui_kit::Point<gpui_kit::Pixels>);
impl Render for Badge {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        div()
            .when(!captured::visible(window, cx), gpui_kit::Styled::hidden)
            .ml(self.1.x + px(12.))
            .mt(self.1.y + px(12.))
            .max_w(px(260.))
            .truncate()
            .rounded_md()
            .bg(style::accent())
            .text_color(style::background())
            .px_3()
            .py_1()
            .child(self.0.clone())
    }
}

// A native drag crosses top-level windows on macOS and Wayland. The
// remote marker is deliberately not a file an outside app can copy.
struct DragToken(std::path::PathBuf, Selection);
impl Global for DragToken {}

fn external(drag: &Drag, _: &mut Window, cx: &mut App) -> Option<ExternalDragPayload> {
    if drag.0.peer.local {
        return local_paths(&drag.0).map(ExternalDragPayload::Files);
    }
    let marker = std::env::temp_dir().join(format!("Deck-drag-{}", uuid::Uuid::new_v4()));
    let paths = FileDragPaths::new([(marker.clone(), false)]);
    cx.set_global(DragToken(marker, (*drag.0).clone()));
    Some(ExternalDragPayload::Files(paths))
}

fn local_paths(selection: &Selection) -> Option<FileDragPaths> {
    if !selection.peer.local
        || selection
            .entries
            .iter()
            .any(|entry| entry.kind == Kind::Link)
    {
        return None;
    }
    Some(FileDragPaths::new(selection.entries.iter().map(|entry| {
        (
            std::path::PathBuf::from(&selection.directory).join(&entry.name),
            entry.kind == Kind::Folder,
        )
    })))
}

pub(super) fn markdown_drop(paths: &ExternalPaths, cx: &App) -> bool {
    if let Some(token) = cx.try_global::<DragToken>()
        && paths.paths() == std::slice::from_ref(&token.0)
    {
        return token
            .1
            .entries
            .iter()
            .all(|entry| super::preview::supported(&entry.name));
    }
    paths
        .paths()
        .iter()
        .all(|path| path.to_str().is_some_and(super::preview::supported))
}

pub(super) fn external_input(
    paths: &ExternalPaths,
    cx: &mut App,
) -> anyhow::Result<crate::file_ops::Input> {
    use crate::file_ops::Input;
    use anyhow::Context as _;
    if cx
        .try_global::<DragToken>()
        .is_some_and(|token| paths.paths() == std::slice::from_ref(&token.0))
    {
        return Ok(Input::Files(cx.remove_global::<DragToken>().1));
    }
    anyhow::ensure!(
        (1..=10_000).contains(&paths.paths().len()),
        "Select 1 to 10,000 entries"
    );
    let files = paths
        .paths()
        .iter()
        .map(|path| {
            anyhow::ensure!(path.is_absolute(), "Expected an absolute file path");
            Ok(path.to_str().context("A path is not UTF-8")?.to_owned())
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(Input::Desktop(files))
}

fn kind(entry: &Entry) -> (&'static str, IconName) {
    match entry.kind {
        Kind::Folder => ("Folder", IconName::Folder),
        Kind::Text => ("Text", IconName::FileCode),
        Kind::Pdf => ("PDF", IconName::FileText),
        Kind::Image => ("Image", IconName::Image),
        Kind::Audio => ("Audio", IconName::Music),
        Kind::Video => ("Video", IconName::Video),
        Kind::Link => ("Link", IconName::Link),
        Kind::Other => ("File", IconName::File),
    }
}

impl Browser {
    fn primary<'a>(entries: &'a [Entry], clicked: Option<&str>) -> Option<&'a Entry> {
        match clicked {
            Some(name) => entries.iter().find(|item| item.name == name),
            None => entries.first(),
        }
    }

    fn history(&self, direction: NavigationDirection) -> Option<Navigation> {
        match direction {
            NavigationDirection::Back => self.listing.back.then_some(Navigation::Back),
            NavigationDirection::Forward => self.listing.forward.then_some(Navigation::Forward),
        }
    }

    pub(super) fn show(&mut self, listing: Listing) {
        if self.listing.path != listing.path {
            self.selected.clear();
            self.anchor = None;
            self.cursor = None;
            self.scroll = UniformListScrollHandle::default();
            self.input = None;
            self.search = None;
        }
        let [cursor, anchor] = [self.cursor, self.anchor].map(|index| {
            index
                .and_then(|i| self.listing.entries.get(i))
                .map(|entry| entry.name.clone())
        });
        self.listing = listing;
        self.sort_entries();
        self.selected = self
            .listing
            .entries
            .iter()
            .filter(|e| self.selected.contains(&e.name))
            .map(|e| e.name.clone())
            .collect();
        let position = |name: String| self.listing.entries.iter().position(|e| e.name == name);
        self.cursor = cursor.and_then(position);
        self.anchor = anchor.and_then(position).or(self.cursor);
    }

    fn sort_entries(&mut self) {
        self.listing.entries.sort_by_cached_key(|entry| {
            let field = match self.sort {
                Sort::Name => 0,
                Sort::Size => i128::from(entry.size),
                Sort::Modified => i128::from(entry.modified.unwrap_or_default()),
                Sort::Type => i128::from(entry.kind as u8),
            };
            (entry.kind != Kind::Folder, field, entry.name.to_lowercase())
        });
        if self.descending {
            let middle = self
                .listing
                .entries
                .partition_point(|e| e.kind == Kind::Folder);
            self.listing.entries[..middle].reverse();
            self.listing.entries[middle..].reverse();
        }
    }

    fn select(&mut self, i: usize, extend: bool, toggle: bool) {
        let Some(entry) = self.listing.entries.get(i) else {
            return;
        };
        if !toggle {
            self.selected.clear();
        }
        if extend {
            let start = *self.anchor.get_or_insert(i);
            self.selected.extend(
                self.listing.entries[start.min(i)..=start.max(i)]
                    .iter()
                    .map(|e| e.name.clone()),
            );
        } else {
            if !self.selected.remove(&entry.name) {
                self.selected.insert(entry.name.clone());
            }
            self.anchor = Some(i);
        }
        self.cursor = Some(i);
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Open,
    Preview,
    Terminal,
    Edit,
    CopyPath,
    Copy,
    Paste,
    NewFile,
    NewFolder,
    Rename,
    Delete,
    Up,
}

impl SurfacePanel {
    fn history(
        &mut self,
        direction: NavigationDirection,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(action) = self.browser.history(direction) {
            self.go(action, window, cx);
        }
        cx.stop_propagation();
    }

    fn chosen(&self, cx: &App) -> Option<Selection> {
        let browser = &self.browser;
        if browser.selected.is_empty() {
            return None;
        }
        Some(Selection {
            surface: self.surface,
            peer: self.peer(cx)?,
            directory: browser.listing.path.clone(),
            entries: browser
                .listing
                .entries
                .iter()
                .filter(|e| browser.selected.contains(&e.name))
                .cloned()
                .collect(),
        })
    }

    fn go(&mut self, navigation: Navigation, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.command(Action::Navigate(self.surface, navigation), window, cx);
        window.focus(&self.focus_handle, cx);
    }

    fn operate(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.operate_at(operation, None, window, cx);
    }

    fn operate_at(
        &mut self,
        operation: Operation,
        clicked: Option<&str>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        use Operation as O;
        let directory = self.browser.listing.path.clone();
        let selection = self.chosen(cx);
        let first = selection
            .as_ref()
            .and_then(|s| Browser::primary(&s.entries, clicked));
        if clicked.is_some() && first.is_none() {
            self.browser.message = Some("The selected file is no longer available.".into());
            cx.notify();
            return;
        }
        let path = first.map(|entry| join(&directory, &entry.name));
        match operation {
            O::Up => {
                if let Some((_, path)) = self.browser.listing.breadcrumbs.iter().rev().nth(1) {
                    self.go(Navigation::To(path.clone()), window, cx);
                }
            }
            O::Preview => {
                if let Some(path) = path {
                    self.command(Action::Preview { directory, path }, window, cx);
                }
            }
            O::Open => {
                let Some(path) = path else {
                    return;
                };
                if first.is_some_and(|entry| entry.kind == Kind::Folder) {
                    self.go(Navigation::To(path), window, cx);
                } else {
                    self.open_link(
                        Target::Path {
                            path,
                            line: 1,
                            column: 1,
                        },
                        window,
                        cx,
                    );
                }
            }
            O::Terminal => {
                let target = path
                    .filter(|_| first.is_some_and(|entry| entry.kind == Kind::Folder))
                    .unwrap_or(directory);
                self.command(
                    Action::Browse {
                        path: target,
                        terminal: true,
                    },
                    window,
                    cx,
                );
            }
            O::Edit => {
                if let Some(path) = path {
                    self.command(
                        Action::Edit {
                            path,
                            line: 1,
                            column: 1,
                        },
                        window,
                        cx,
                    );
                }
            }
            O::CopyPath => {
                let text = selection.map_or(directory, |s| {
                    s.entries
                        .iter()
                        .map(|e| join(&s.directory, &e.name))
                        .collect::<Vec<_>>()
                        .join("\n")
                });
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            O::Copy => {
                if let Some(selection) = selection {
                    cx.set_global(Clipboard(Some(selection)));
                }
            }
            O::Paste => {
                if let Some(selection) = cx.try_global::<Clipboard>().and_then(|c| c.0.clone()) {
                    self.copy_here(
                        crate::file_ops::Input::Files(selection),
                        directory,
                        window,
                        cx,
                    );
                }
            }
            O::NewFile | O::NewFolder | O::Rename => {
                let original = if matches!(operation, O::Rename) {
                    let Some(entry) = first else {
                        return;
                    };
                    Some(entry.name.clone())
                } else {
                    None
                };
                let input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .default_value(original.clone().unwrap_or_default())
                        .placeholder(if matches!(operation, O::NewFolder) {
                            "Folder name"
                        } else {
                            "File name"
                        })
                });
                let subscription =
                    cx.subscribe_in(&input, window, move |this, input, event, window, cx| {
                        if matches!(event, InputEvent::PressEnter { .. }) {
                            let name = input.read(cx).value().to_string();
                            let action = if let Some(old) = &original {
                                Action::Rename {
                                    directory: directory.clone(),
                                    name: old.clone(),
                                    new_name: name,
                                }
                            } else {
                                Action::Create {
                                    directory: directory.clone(),
                                    name,
                                    folder: matches!(operation, O::NewFolder),
                                }
                            };
                            this.browser.input = None;
                            window.focus(&this.focus_handle, cx);
                            if let Action::Rename { name, new_name, .. } = &action {
                                let machine = this.connection.read(cx).machine.clone();
                                Self::confirm(
                                    "Rename file or folder?",
                                    format!("{name} to {new_name} in {directory} on {machine}"),
                                    "Rename",
                                    window,
                                    cx,
                                    move |this, window, cx| this.command(action, window, cx),
                                );
                            } else {
                                this.command(action, window, cx);
                            }
                        } else if matches!(event, InputEvent::Blur) {
                            this.browser.input = None;
                            cx.notify();
                        }
                    });
                let target = input.clone();
                window.on_next_frame(move |window, cx| {
                    target.update(cx, |input, cx| {
                        input.focus(window, cx);
                        input.select_all(window, cx);
                    });
                });
                self.browser.input = Some((input, subscription));
                cx.notify();
            }
            O::Delete => {
                let Some(selection) = selection else {
                    return;
                };
                Self::confirm(
                    "Delete permanently?",
                    format!(
                        "{} in {directory} on {}",
                        selection.label(),
                        selection.peer.machine
                    ),
                    "Delete",
                    window,
                    cx,
                    move |this, window, cx| {
                        let commands = selection
                            .entries
                            .into_iter()
                            .map(|entry| Action::Delete {
                                directory: directory.clone(),
                                name: entry.name,
                            })
                            .collect();
                        this.commands(commands, window, cx);
                    },
                );
            }
        }
    }

    fn files_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<'_, Self>) {
        let key = &event.keystroke;
        if self.browser.input.is_some() {
            if key.key == "escape" {
                self.browser.input = None;
                window.focus(&self.focus_handle, cx);
                cx.notify();
            }
            return;
        }
        let modifiers = key.modifiers;
        let command = modifiers.control || modifiers.platform;
        let browser = &mut self.browser;
        let count = browser.listing.entries.len();
        let next = match key.key.as_str() {
            "c" if command => return self.operate(Operation::Copy, window, cx),
            "v" if command => return self.operate(Operation::Paste, window, cx),
            "a" if command => {
                browser.selected = browser
                    .listing
                    .entries
                    .iter()
                    .map(|e| e.name.clone())
                    .collect();
                None
            }
            "f2" => return self.operate(Operation::Rename, window, cx),
            "delete" => return self.operate(Operation::Delete, window, cx),
            "enter" => return self.operate(Operation::Open, window, cx),
            "backspace" => return self.operate(Operation::Up, window, cx),
            "f5" => return self.go(Navigation::Refresh, window, cx),
            "left" if modifiers.alt => return self.history(NavigationDirection::Back, window, cx),
            "right" if modifiers.alt => {
                return self.history(NavigationDirection::Forward, window, cx);
            }
            "escape" => {
                browser.selected.clear();
                browser.search = None;
                None
            }
            "home" => Some(0),
            "end" => count.checked_sub(1),
            "up" => Some(browser.cursor.unwrap_or(0).saturating_sub(1)),
            "down" => Some(browser.cursor.map_or(0, |i| i + 1)),
            name if !command && !modifiers.alt && name.chars().count() == 1 => {
                let (mut prefix, _) = browser
                    .search
                    .take()
                    .filter(|(_, time)| time.elapsed() < Duration::from_millis(750))
                    .unwrap_or_else(|| (String::new(), Instant::now()));
                prefix.push_str(&name.to_lowercase());
                let index = browser
                    .listing
                    .entries
                    .iter()
                    .position(|e| e.name.to_lowercase().starts_with(&prefix));
                browser.search = Some((prefix, Instant::now()));
                index
            }
            _ => return,
        };
        if let Some(index) = next.filter(|i| *i < count) {
            browser.select(index, modifiers.shift, false);
            browser
                .scroll
                .scroll_to_item(index, ScrollStrategy::Nearest);
        }
        cx.notify();
        cx.stop_propagation();
    }
}

fn date(seconds: Option<i64>) -> String {
    seconds
        .and_then(|s| jiff::Timestamp::from_second(s).ok())
        .map_or_else(String::new, |time| {
            let local = jiff::tz::TimeZone::system().to_datetime(time);
            format!(
                "{:04}-{:02}-{:02}  {:02}:{:02}",
                local.year(),
                local.month(),
                local.day(),
                local.hour(),
                local.minute()
            )
        })
}

// Capture the clicked path, since another viewer can navigate while the
// menu is open. A remote path has no meaning on the viewer's desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Native {
    Open(std::path::PathBuf),
    Show(std::path::PathBuf),
}

impl Native {
    pub(crate) const SHOW: &str = if cfg!(windows) {
        "Show in Explorer"
    } else if cfg!(target_os = "macos") {
        "Show in Finder"
    } else {
        "Show in File Manager"
    };

    pub(crate) fn target(local: bool, path: &str, kind: Kind) -> Option<Self> {
        if !local || path.is_empty() || kind == Kind::Link {
            return None;
        }
        let path = std::path::PathBuf::from(path);
        // Launch Services treats an application bundle as a program.
        let application = cfg!(target_os = "macos")
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("app"));
        Some(if kind == Kind::Folder && !application {
            Self::Open(path)
        } else {
            Self::Show(path)
        })
    }

    fn item(&self, panel: &gpui_kit::WeakEntity<SurfacePanel>) -> PopupMenuItem {
        let open = if cfg!(windows) {
            "Open in Explorer"
        } else if cfg!(target_os = "macos") {
            "Open in Finder"
        } else {
            "Open in File Manager"
        };
        match self.clone() {
            Self::Show(path) => {
                PopupMenuItem::new(Self::SHOW).on_click(move |_, _, cx| cx.reveal_path(&path))
            }
            Self::Open(path) => {
                let panel = panel.clone();
                PopupMenuItem::new(open).on_click(move |_, window, cx| {
                    let _closed = panel.update(cx, |this, cx| {
                        this.open_local_folder(path.clone(), window, cx);
                    });
                })
            }
        }
    }
}

impl SurfacePanel {
    fn row(
        &self,
        index: usize,
        chosen: Option<&std::rc::Rc<Selection>>,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let browser = &self.browser;
        let entry = &browser.listing.entries[index];
        let (label, icon) = kind(entry);
        let selected = browser.selected.contains(&entry.name);
        let folder = entry.kind == Kind::Folder;
        let target = join(&browser.listing.path, &entry.name);
        let weak = cx.entity().downgrade();
        let native = Native::target(self.connection.read(cx).local, &target, entry.kind);
        let drag = if selected {
            chosen.cloned()
        } else {
            self.peer(cx).map(|peer| {
                std::rc::Rc::new(Selection {
                    surface: self.surface,
                    peer,
                    directory: browser.listing.path.clone(),
                    entries: vec![entry.clone()],
                })
            })
        };
        let mut row =
            file_row()
                .id(("file", index))
                .map(|row| style::row(row, selected))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        let toggle = event.modifiers.control || event.modifiers.platform;
                        if !selected || event.modifiers.shift || toggle {
                            this.browser.select(index, event.modifiers.shift, toggle);
                        }
                        if event.click_count == 2 {
                            this.operate(Operation::Open, window, cx);
                        }
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        if !selected {
                            this.browser.select(index, false, false);
                            cx.notify();
                        }
                    }),
                )
                .on_click(
                    cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                        let modifiers = event.modifiers();
                        if !modifiers.shift
                            && !modifiers.control
                            && !modifiers.platform
                            && this.browser.selected.len() > 1
                        {
                            this.browser.select(index, false, false);
                            cx.notify();
                        }
                    }),
                )
                .when_some(drag, |row, selection| {
                    row.on_drag(Drag(selection), |drag, offset, window, cx| {
                        let badge = cx.new(|_| Badge(drag.0.label(), offset));
                        captured::begin(window, &badge, cx);
                        badge
                    })
                    .external_drag_payload::<Drag>(external)
                })
                .child(
                    Sort::Name.column(div()).child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(icon).small().text_color(if folder {
                                crate::assets::icon_color(deck_protocol::SurfaceIcon::Files)
                            } else {
                                style::muted()
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(entry.name.clone()),
                            ),
                    ),
                )
                .when(browser.columns.shows(Sort::Type), |row| {
                    row.child(
                        Sort::Type
                            .column(div())
                            .text_color(style::muted())
                            .child(label),
                    )
                })
                .when(browser.columns.shows(Sort::Size), |row| {
                    row.child(Sort::Size.column(div()).text_color(style::muted()).child(
                        if folder {
                            String::new()
                        } else {
                            size(entry.size)
                        },
                    ))
                })
                .when(browser.columns.shows(Sort::Modified), |row| {
                    row.child(
                        Sort::Modified
                            .column(div())
                            .text_color(style::muted())
                            .child(date(entry.modified)),
                    )
                });
        if folder {
            let path = target.clone();
            row = row
                .drag_over::<Drag>(|style, _, _, _| style.bg(crate::style::accent().opacity(0.4)))
                .drag_over::<ExternalPaths>(|style, _, _, _| {
                    style.bg(crate::style::accent().opacity(0.4))
                })
                .on_drop(cx.listener(move |this, drag: &Drag, window, cx| {
                    this.copy_here(
                        crate::file_ops::Input::Files((*drag.0).clone()),
                        path.clone(),
                        window,
                        cx,
                    );
                    cx.stop_propagation();
                }))
                .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                    this.receive_drop(paths, target.clone(), window, cx);
                    cx.stop_propagation();
                }));
        }
        let preview = !folder && super::preview::supported(&entry.name);
        let name = entry.name.clone();
        let directory = browser.listing.path.clone();
        row.context_menu(move |mut menu, _, _| {
            use Operation as O;
            for (label, operation) in [
                ("Open", O::Open),
                ("Open in Neovim", O::Edit),
                ("View Markdown", O::Preview),
                ("Open Terminal Here", O::Terminal),
                ("Copy Path", O::CopyPath),
                ("Copy", O::Copy),
                ("Paste", O::Paste),
                ("Rename", O::Rename),
                ("Delete…", O::Delete),
            ] {
                if (folder && matches!(operation, O::Edit))
                    || (!preview && matches!(operation, O::Preview))
                {
                    continue;
                }
                if matches!(operation, O::CopyPath)
                    && let Some(target) = &native
                {
                    menu = menu.item(target.item(&weak));
                }
                let weak = weak.clone();
                let name = name.clone();
                let directory = directory.clone();
                menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                    let _closed = weak.update(cx, |this, cx| {
                        if this.browser.listing.path != directory {
                            this.browser.message =
                                Some("The folder changed. Open the menu again.".into());
                            cx.notify();
                            return;
                        }
                        this.operate_at(operation, Some(&name), window, cx);
                    });
                }));
            }
            menu
        })
    }

    fn receive_drop(
        &mut self,
        paths: &ExternalPaths,
        target: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match external_input(paths, cx) {
            Ok(input) => self.copy_here(input, target, window, cx),
            Err(error) => crate::show_error("Drop files", &error, cx),
        }
    }

    pub(super) fn render_files(&self, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let browser = &self.browser;
        let listing = &browser.listing;
        let count = listing.entries.len();
        let weak = cx.entity().downgrade();
        let mut toolbar = style::toolbar();
        for (id, icon, label, enabled, action) in [
            (
                "back",
                IconName::ChevronLeft,
                "Back",
                listing.back,
                Navigation::Back,
            ),
            (
                "forward",
                IconName::ChevronRight,
                "Forward",
                listing.forward,
                Navigation::Forward,
            ),
            (
                "up",
                IconName::ArrowUp,
                "Up",
                listing.breadcrumbs.len() > 1,
                Navigation::To(
                    listing
                        .breadcrumbs
                        .iter()
                        .rev()
                        .nth(1)
                        .map_or_else(String::new, |(_, p)| p.clone()),
                ),
            ),
            (
                "refresh",
                IconName::RefreshCw,
                "Refresh",
                true,
                Navigation::Refresh,
            ),
        ] {
            toolbar = toolbar.child(
                style::icon_button(cx, id, icon, label)
                    .disabled(!enabled)
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.go(action.clone(), window, cx)),
                    ),
            );
        }
        let mut crumbs = h_flex().flex_1().min_w_0().overflow_hidden().px_2();
        let visible = if browser.columns == Columns::All {
            5
        } else {
            1
        };
        let first = listing.breadcrumbs.len().saturating_sub(visible);
        for (index, (label, path)) in listing.breadcrumbs.iter().enumerate().skip(first) {
            let path = path.clone();
            if index > first {
                crumbs = crumbs.child(
                    Icon::new(IconName::ChevronRight)
                        .xsmall()
                        .text_color(style::muted()),
                );
            }
            crumbs = crumbs.child(
                div()
                    .id(("crumb", index))
                    .map(|row| style::row(row, false))
                    .px_1()
                    .min_w_0()
                    .truncate()
                    .child(label.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.go(Navigation::To(path.clone()), window, cx);
                    })),
            );
        }
        toolbar = toolbar.child(crumbs);
        for (id, icon, label, operation) in [
            (
                "new-file",
                IconName::FilePlus,
                "New file",
                Operation::NewFile,
            ),
            (
                "new-folder",
                IconName::FolderPlus,
                "New folder",
                Operation::NewFolder,
            ),
        ] {
            toolbar = toolbar.child(style::icon_button(cx, id, icon, label).on_click(
                cx.listener(move |this, _, window, cx| this.operate(operation, window, cx)),
            ));
        }
        let mut header = file_row()
            .flex_none()
            .text_color(style::muted())
            .border_b_1()
            .border_color(style::border());
        for (label, sort) in [
            ("Name", Sort::Name),
            ("Type", Sort::Type),
            ("Size", Sort::Size),
            ("Modified", Sort::Modified),
        ] {
            if !browser.columns.shows(sort) {
                continue;
            }
            let suffix = if sort != browser.sort {
                ""
            } else if browser.descending {
                " ↓"
            } else {
                " ↑"
            };
            header = header.child(
                div()
                    .id(label)
                    .cursor_pointer()
                    .hover(|s| s.text_color(style::foreground()))
                    .map(|cell| sort.column(cell))
                    .truncate()
                    .child(format!("{label}{suffix}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let browser = &mut this.browser;
                        browser.descending = browser.sort == sort && !browser.descending;
                        browser.sort = sort;
                        browser.sort_entries();
                        browser.anchor = None;
                        browser.cursor = None;
                        cx.notify();
                    })),
            );
        }
        let list = uniform_list(
            "entries",
            count,
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                let chosen = this.chosen(cx).map(std::rc::Rc::new);
                range
                    .map(|i| this.row(i, chosen.as_ref(), cx).into_any_element())
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&browser.scroll)
        .size_full();
        let path = listing.path.clone();
        let native = Native::target(self.connection.read(cx).local, &path, Kind::Folder);
        let destination = path.clone();
        let area = div()
            .id("file-area")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| window.focus(&this.focus_handle, cx)),
            )
            .on_mouse_up_out(MouseButton::Left, captured::release)
            .relative()
            .min_h_0()
            .flex_1()
            .drag_over::<Drag>(|style, _, _, _| style.bg(crate::style::accent().opacity(0.18)))
            .drag_over::<ExternalPaths>(|style, _, _, _| {
                style.bg(crate::style::accent().opacity(0.18))
            })
            .on_drop(cx.listener(move |this, drag: &Drag, window, cx| {
                this.copy_here(
                    crate::file_ops::Input::Files((*drag.0).clone()),
                    destination.clone(),
                    window,
                    cx,
                );
            }))
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.receive_drop(paths, path.clone(), window, cx);
            }))
            .child(list)
            .when(count == 0, |area| {
                area.child(
                    div()
                        .absolute()
                        .top_4()
                        .left_4()
                        .text_color(style::muted())
                        .child(if listing.path.is_empty() {
                            "Loading…"
                        } else {
                            "Empty folder"
                        }),
                )
            })
            .child(style::scrollbar("files-scroll", &browser.scroll))
            .context_menu(move |mut menu, _, _| {
                for (label, operation) in [
                    ("New File", Operation::NewFile),
                    ("New Folder", Operation::NewFolder),
                    ("Open Terminal Here", Operation::Terminal),
                    ("Copy Path", Operation::CopyPath),
                    ("Paste", Operation::Paste),
                ] {
                    if matches!(operation, Operation::CopyPath)
                        && let Some(target) = &native
                    {
                        menu = menu.item(target.item(&weak));
                    }
                    let weak = weak.clone();
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        let _closed = weak.update(cx, |this, cx| {
                            this.browser.selected.clear();
                            this.operate(operation, window, cx);
                        });
                    }));
                }
                menu
            });
        let panel = cx.weak_entity();
        style::page()
            .id(("browser", self.surface.0))
            .child(
                gpui_kit::canvas(
                    move |bounds, _, cx| {
                        let columns = Columns::for_width(bounds.size.width);
                        let _closed = panel.update(cx, |this, cx| {
                            if this.browser.columns != columns {
                                this.browser.columns = columns;
                                cx.notify();
                            }
                        });
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .relative()
            .track_focus(&self.focus_handle)
            .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                if let MouseButton::Navigate(direction) = event.button {
                    this.history(direction, window, cx);
                }
            }))
            .on_key_down(cx.listener(Self::files_key))
            .child(toolbar)
            .when_some(browser.input.as_ref(), |panel, (input, _)| {
                panel.child(div().p_2().child(Input::new(input).small()))
            })
            .when_some(listing.error.clone(), |panel, error| {
                panel.child(div().p_2().child(error))
            })
            .child(header)
            .child(area)
            .children(self.status_bar(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_file_manager_only_opens_local_folders_and_reveals_files() {
        assert_eq!(Native::target(false, "/src", Kind::Folder), None);
        assert_eq!(Native::target(false, "/bin/tool", Kind::Other), None);
        assert_eq!(Native::target(true, "", Kind::Folder), None);
        assert_eq!(Native::target(true, "/src/link", Kind::Link), None);
        assert_eq!(
            Native::target(true, "/src", Kind::Folder),
            Some(Native::Open("/src".into()))
        );
        assert_eq!(
            Native::target(true, "/src/tool", Kind::Other),
            Some(Native::Show("/src/tool".into()))
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            Native::target(true, "/Tool.app", Kind::Folder),
            Some(Native::Show("/Tool.app".into()))
        );
    }

    #[test]
    fn history_buttons_follow_the_hosts_current_listing() {
        let mut browser = Browser::default();
        assert_eq!(browser.history(NavigationDirection::Back), None);
        assert_eq!(browser.history(NavigationDirection::Forward), None);
        browser.show(Listing {
            back: true,
            ..Listing::default()
        });
        assert_eq!(
            browser.history(NavigationDirection::Back),
            Some(Navigation::Back)
        );
        assert_eq!(browser.history(NavigationDirection::Forward), None);
        browser.show(Listing {
            forward: true,
            ..Listing::default()
        });
        assert_eq!(browser.history(NavigationDirection::Back), None);
        assert_eq!(
            browser.history(NavigationDirection::Forward),
            Some(Navigation::Forward)
        );
    }

    #[test]
    fn selection_is_local_and_tracks_names_through_refresh() {
        let mut browser = Browser::default();
        let mut listing = Listing {
            path: "/a".into(),
            entries: ["z", "b", "c"]
                .into_iter()
                .map(|name| Entry {
                    name: name.into(),
                    kind: Kind::Text,
                    size: 0,
                    modified: None,
                })
                .collect(),
            ..Listing::default()
        };
        browser.show(listing.clone());
        browser.select(0, true, false);
        browser.select(1, true, false);
        assert_eq!(browser.selected, BTreeSet::from(["b".into(), "c".into()]));
        browser.select(0, false, false);
        browser.select(2, true, false);
        browser.show(listing.clone());
        browser.select(1, true, false);
        assert_eq!(browser.selected, BTreeSet::from(["b".into(), "c".into()]));
        browser.select(0, false, false);
        browser.select(2, true, false);
        browser.select(1, false, true);
        assert_eq!(browser.selected, BTreeSet::from(["b".into(), "z".into()]));
        listing.entries.pop();
        browser.show(listing.clone());
        assert_eq!(browser.selected.len(), 2);
        listing.path = "/b".into();
        browser.show(listing);
        assert!(browser.selected.is_empty());
    }

    #[test]
    fn opening_a_menu_on_a_selected_file_does_not_target_another_selected_file() {
        let entries = ["a", "b"].map(|name| Entry {
            name: name.into(),
            kind: Kind::Text,
            size: 0,
            modified: None,
        });
        assert_eq!(Browser::primary(&entries, Some("b")), Some(&entries[1]));
        assert!(Browser::primary(&entries[..1], Some("b")).is_none());
    }
}

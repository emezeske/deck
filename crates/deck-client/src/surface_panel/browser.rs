//! A Files view owns only presentation state. Every path used for an
//! operation is captured before the user can navigate away on another client.
mod captured;
use super::{
    SurfacePanel,
    actions::{Job, size},
};
use crate::{
    file_ops::{Selection, join},
    home::style,
    links::Target,
};
use deck_protocol::files::{Entry, FileCommand as Action, Kind, Listing, Navigation};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _, Icon, Sizable as _, h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, PopupMenuItem},
    scroll::{Scrollbar, ScrollbarMode},
    v_flex,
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

#[derive(Default)]
pub(super) struct Browser {
    listing: Listing,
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

struct Drag(std::rc::Rc<Selection>);
struct Badge(String);
impl Render for Badge {
    fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
        div()
            .rounded_md()
            .bg(style::accent())
            .text_color(style::background())
            .px_3()
            .py_1()
            .child(self.0.clone())
    }
}

// An outbound drag needs an OS payload to cross top-level windows. Only an
// empty marker leaves Deck. The actual remote paths stay in this process.
struct DragToken(tempfile::NamedTempFile, Selection);
impl Global for DragToken {}

fn external(drag: &Drag, _: &mut Window, cx: &mut App) -> Option<ExternalDragPayload> {
    let marker = match tempfile::Builder::new().prefix("Deck-drag-").tempfile() {
        Ok(file) => file,
        Err(error) => {
            tracing::error!(%error,"creating drag marker");
            return None;
        }
    };
    let paths = FileDragPaths::new([(marker.path().to_owned(), false)]);
    cx.set_global(DragToken(marker, (*drag.0).clone()));
    Some(ExternalDragPayload::Files(paths))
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
        let cursor = self
            .cursor
            .and_then(|i| self.listing.entries.get(i))
            .map(|e| e.name.clone());
        self.listing = listing;
        self.sort_entries();
        self.selected = self
            .listing
            .entries
            .iter()
            .filter(|e| self.selected.contains(&e.name))
            .map(|e| e.name.clone())
            .collect();
        self.cursor =
            cursor.and_then(|name| self.listing.entries.iter().position(|e| e.name == name));
        self.anchor = self.cursor;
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
            let start = self.anchor.unwrap_or(i);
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
        use Operation as O;
        let directory = self.browser.listing.path.clone();
        let selection = self.chosen(cx);
        let first = selection.as_ref().and_then(|s| s.entries.first());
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
                    self.copy_here(selection, directory, window, cx);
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
                            this.command(action, window, cx);
                            window.focus(&this.focus_handle, cx);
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
                let label = if selection.entries.len() == 1 {
                    selection.entries[0].name.clone()
                } else {
                    format!("{} items", selection.entries.len())
                };
                self.confirm(
                    Some(format!(
                        "Permanently delete {label} in {directory} on {}?",
                        selection.peer.address
                    )),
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
enum Native {
    Open(std::path::PathBuf),
    Show(std::path::PathBuf),
}

impl Native {
    fn target(local: bool, path: &str, kind: Kind) -> Option<Self> {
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
        let (open, show) = if cfg!(windows) {
            ("Open in Explorer", "Show in Explorer")
        } else if cfg!(target_os = "macos") {
            ("Open in Finder", "Show in Finder")
        } else {
            ("Open in File Manager", "Show in File Manager")
        };
        match self.clone() {
            Self::Show(path) => {
                PopupMenuItem::new(show).on_click(move |_, _, cx| cx.reveal_path(&path))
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
                    peer,
                    directory: browser.listing.path.clone(),
                    entries: vec![entry.clone()],
                })
            })
        };
        let mut row = h_flex()
            .id(("file", index))
            .w_full()
            .h(px(27.))
            .px_3()
            .gap_2()
            .cursor_pointer()
            .when(selected, |row| row.bg(style::accent().opacity(0.30)))
            .when(!selected, |row| row.hover(|row| row.bg(style::hover())))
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
                row.on_drag(Drag(selection), |drag, _, window, cx| {
                    let entries = &drag.0.entries;
                    let badge = cx.new(|_| {
                        Badge(if entries.len() == 1 {
                            entries[0].name.clone()
                        } else {
                            format!("{} items", entries.len())
                        })
                    });
                    captured::begin(window, &badge, cx);
                    badge
                })
                .external_drag_payload::<Drag>(external)
            })
            .child(
                div().flex_1().min_w_0().child(
                    h_flex()
                        .gap_2()
                        .child(Icon::new(icon).small().text_color(if folder {
                            gpui_kit::rgb(0x00db_b778).into()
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
            .child(div().w(px(78.)).text_color(style::muted()).child(label))
            .child(
                div()
                    .w(px(82.))
                    .text_right()
                    .text_color(style::muted())
                    .child(if folder {
                        String::new()
                    } else {
                        size(entry.size)
                    }),
            )
            .child(
                div()
                    .w(px(157.))
                    .pl_4()
                    .text_color(style::muted())
                    .child(date(entry.modified)),
            );
        if folder {
            let path = target.clone();
            row = row
                .drag_over::<Drag>(|style, _, _, _| {
                    style.bg(crate::home::style::accent().opacity(0.35))
                })
                .on_drop(cx.listener(move |this, drag: &Drag, window, cx| {
                    this.copy_here((*drag.0).clone(), path.clone(), window, cx);
                    cx.stop_propagation();
                }))
                .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                    this.receive_drop(paths, target.clone(), window, cx);
                    cx.stop_propagation();
                }));
        }
        let preview = !folder && super::preview::supported(&entry.name);
        row.context_menu(move |mut menu, _, _| {
            use Operation as O;
            for (label, operation) in [
                ("Open", O::Open),
                ("Open in Neovim", O::Edit),
                ("Preview", O::Preview),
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
                menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                    let _closed = weak.update(cx, |this, cx| this.operate(operation, window, cx));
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
        if let Some(token) = cx.try_global::<DragToken>()
            && paths.paths().len() == 1
            && paths.paths()[0] == token.0.path()
        {
            let token = cx.remove_global::<DragToken>();
            self.copy_here(token.1, target, window, cx);
        }
    }

    pub(super) fn render_files(&self, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let browser = &self.browser;
        let listing = &browser.listing;
        let count = listing.entries.len();
        let weak = cx.entity().downgrade();
        let mut toolbar = h_flex()
            .px_2()
            .h(px(38.))
            .flex_none()
            .border_b_1()
            .border_color(style::border());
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
        for (index, (label, path)) in listing.breadcrumbs.iter().enumerate() {
            let path = path.clone();
            if index > 0 {
                crumbs = crumbs.child(
                    Icon::new(IconName::ChevronRight)
                        .xsmall()
                        .text_color(style::muted()),
                );
            }
            crumbs = crumbs.child(
                div()
                    .id(("crumb", index))
                    .rounded_sm()
                    .px_1()
                    .cursor_pointer()
                    .min_w_0()
                    .truncate()
                    .hover(|s| s.bg(style::hover()))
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
        let mut header = h_flex()
            .h(px(29.))
            .flex_none()
            .px_3()
            .gap_2()
            .text_color(style::muted())
            .border_b_1()
            .border_color(style::border());
        for (label, sort, width) in [
            ("Name", Sort::Name, 0.),
            ("Type", Sort::Type, 78.),
            ("Size", Sort::Size, 82.),
            ("Modified", Sort::Modified, 157.),
        ] {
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
                    .map(|s| {
                        if width == 0. {
                            s.flex_1().min_w_0()
                        } else {
                            s.w(px(width))
                        }
                    })
                    .when(sort == Sort::Size, gpui_kit::Styled::text_right)
                    .when(sort == Sort::Modified, gpui_kit::Styled::pl_4)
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
            .drag_over::<Drag>(|style, _, _, _| {
                style.bg(crate::home::style::accent().opacity(0.08))
            })
            .on_drop(cx.listener(move |this, drag: &Drag, window, cx| {
                this.copy_here((*drag.0).clone(), destination.clone(), window, cx);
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
            .child(Scrollbar::vertical(&browser.scroll).mode(ScrollbarMode::Always))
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
        v_flex()
            .id(("browser", self.surface.0))
            .relative()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                if let MouseButton::Navigate(direction) = event.button {
                    this.history(direction, window, cx);
                }
            }))
            .on_key_down(cx.listener(Self::files_key))
            .on_action(
                cx.listener(|this, _: &crate::workspace::SearchProject, _, cx| {
                    this.search_project(cx);
                }),
            )
            .bg(style::background())
            .text_color(style::foreground())
            .text_size(px(14.))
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
}

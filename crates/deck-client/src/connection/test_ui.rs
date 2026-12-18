//! A native window with a temporary saved layout and a connection whose
//! messages the test receives. GPUI dispatches input inside that window
//! alone. No system input permissions or running host are needed.

use std::cell::Cell;
use std::rc::Rc;

use deck_protocol::test_support::{Choices, seeds};
use deck_protocol::{SurfaceIcon, SurfaceKind};
use gpui_kit::{App, AppContext as _, AsyncApp, Keystroke, WindowOptions};

use super::{
    BTreeMap, ClientMessage, Connection, Connections, Duration, HostMessage, PROTOCOL_VERSION,
    Screens, Status, SurfaceId, SurfaceInfo, mpsc,
};
use crate::workspace::{self, Target, Workspace};

fn test_only_connection(sender: mpsc::Sender<ClientMessage>) -> Connection {
    Connection {
        controls: None,
        status: Status::Connecting,
        local: true,
        host: None,
        new_host: None,
        new_host_expiry: None,
        surfaces: BTreeMap::new(),
        notice: None,
        screens: Screens::default(),
        sender,
    }
}

fn terminal(id: u64) -> SurfaceInfo {
    SurfaceInfo {
        id: SurfaceId(id),
        title: format!("Terminal {id}"),
        kind: SurfaceKind::Terminal {
            program: None,
            arguments: Vec::new(),
        },
        icon: SurfaceIcon::Terminal,
        directory: "/".to_owned(),
        project: None,
        running: true,
    }
}

fn welcome(ids: &[u64]) -> HostMessage {
    HostMessage::Welcome {
        protocol_version: PROTOCOL_VERSION,
        surfaces: ids.iter().copied().map(terminal).collect(),
    }
}

fn open_window(
    path: std::path::PathBuf,
    client: gpui_kit::Entity<Connection>,
    blur: bool,
    cx: &mut App,
) -> gpui_kit::Task<anyhow::Result<(gpui_kit::AnyWindowHandle, gpui_kit::Entity<Workspace>)>> {
    gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
        window.set_window_title("Deck UI test");
        cx.global_mut::<Connections>()
            .0
            .insert(window.window_handle().window_id(), client.clone());
        let workspace =
            cx.new(|cx| Workspace::new(client, Target::Local, None, Some(path), window, cx));
        // Simulate the native window losing its initial focus before
        // the tab has been drawn. The other window keeps its focus.
        if blur {
            window.blur(cx);
        }
        workspace
    })
}

pub(crate) fn run() {
    let folder = tempfile::tempdir().expect("the test needs a temporary state folder");
    let layout = serde_json::json!({
        "version": 2,
        "center": {
            "panel_name": "StackPanel",
            "info": {"stack": {"sizes": [600], "axis": 0}},
            "children": [{
                "panel_name": "TabPanel",
                "info": {"tabs": {"active_index": 1}},
                "children": ([1, 2].map(|surface| serde_json::json!({
                    "panel_name": "deck.surface",
                    "children": [],
                    "info": {"panel": {"surface": surface}}
                })))
            }]
        }
    });
    let passed = Rc::new(Cell::new(false));
    let result = passed.clone();
    let app = gpui_kit::application().with_assets(crate::assets::Assets);
    app.run(move |cx| {
        gpui_kit::init(cx);
        workspace::register(cx);
        cx.set_global(Connections::default());
        cx.on_window_closed(|cx, id| {
            cx.global_mut::<Connections>().0.remove(&id);
        })
        .detach();
        let mut windows = Vec::new();
        for index in 0..2 {
            let path = folder.path().join(index.to_string());
            std::fs::create_dir(&path).expect("creating the test folder");
            std::fs::write(path.join("layout.json"), layout.to_string())
                .expect("writing the test layout");
            let (sender, messages) = mpsc::channel();
            let connection = cx.new(|_| test_only_connection(sender));
            let opened = open_window(path, connection.clone(), index == 0, cx);
            windows.push((opened, connection, messages));
        }
        cx.spawn(async move |cx| {
            let mut ready = Vec::new();
            for (opened, connection, messages) in windows {
                let (window, _) = opened.await.expect("opening a test window");
                ready.push((window, connection, messages));
            }
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            for (_, connection, _) in &ready {
                connection.update(cx, |connection, cx| {
                    connection.receive(welcome(&[1, 2]), cx);
                });
            }
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;
            for (index, (window, connection, messages)) in ready.into_iter().enumerate() {
                if index == 0 {
                    connection.update(cx, |connection, cx| {
                        connection.receive(
                            HostMessage::Opened {
                                surface: terminal(3),
                            },
                            cx,
                        );
                    });
                }
                if index == 1 {
                    connection.update(cx, |connection, cx| {
                        connection.receive(
                            HostMessage::Closed {
                                surface: SurfaceId(2),
                            },
                            cx,
                        );
                    });
                    cx.background_executor()
                        .timer(Duration::from_millis(250))
                        .await;
                }
                window
                    .update(cx, |_, window, cx| {
                        for key in ["a", "tab", "shift-tab"] {
                            window
                                .dispatch_keystroke(Keystroke::parse(key).expect("valid key"), cx);
                        }
                    })
                    .expect("typing into the test window");
                let sent: Vec<_> = messages.try_iter().collect();
                assert!(
                    matches!(sent.first(), Some(ClientMessage::Attach { .. })),
                    "the panel sent messages before attach: {sent:?}"
                );
                let keys: Vec<_> = sent
                    .iter()
                    .filter_map(|message| match message {
                        ClientMessage::Key { surface, .. } => Some(*surface),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    keys,
                    [SurfaceId(if index == 0 { 2 } else { 1 }); 3],
                    "messages from the restored window: {sent:?}"
                );
                if index == 0 {
                    connection.update(cx, |connection, cx| {
                        connection.receive(
                            HostMessage::Reply(Box::new(Ok(
                                deck_protocol::control::Reply::Opened(SurfaceId(3)),
                            ))),
                            cx,
                        );
                    });
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                    window
                        .update(cx, |_, window, cx| {
                            window
                                .dispatch_keystroke(Keystroke::parse("b").expect("valid key"), cx);
                        })
                        .expect("typing in the requested tab");
                    assert!(messages.try_iter().any(|message| matches!(
                        message,
                        ClientMessage::Key {
                            surface: SurfaceId(3),
                            ..
                        }
                    )));
                }
                if index == 1 {
                    // Close during the debounce interval. The stale tab must
                    // not reappear even briefly on the next launch.
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .expect("closing window");
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    let path = folder.path().join("1/layout.json");
                    let layout: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(path).expect("reading saved layout"))
                            .expect("valid layout");
                    assert_eq!(
                        layout["center"]["children"][0]["children"]
                            .as_array()
                            .expect("tabs")
                            .len(),
                        1
                    );
                }
            }
            test_only_selection(cx).await;
            test_editor(cx).await;
            if std::env::var_os("DECK_FUZZ_ROUNDS").is_some() {
                for seed in seeds() {
                    fuzz_windows(seed, folder.path(), cx).await;
                }
            }
            result.set(true);
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    assert!(passed.get(), "the window closed before the test finished");
}

async fn test_editor(cx: &mut AsyncApp) {
    use deck_protocol::{Grid, Viewport, frames::Frame, palette};
    use gpui_kit::{
        MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput, point, px,
    };
    let (sender, messages) = mpsc::channel();
    let client = cx.new(|_| test_only_connection(sender));
    let surface = SurfaceId(1);
    client.update(cx, |connection, cx| {
        connection.receive(
            HostMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
                surfaces: vec![
                    SurfaceInfo {
                        kind: SurfaceKind::Neovim,
                        icon: SurfaceIcon::Neovim,
                        ..terminal(1)
                    },
                    SurfaceInfo {
                        kind: SurfaceKind::Markdown {
                            path: "notes.md".into(),
                        },
                        icon: SurfaceIcon::Markdown,
                        ..terminal(2)
                    },
                ],
            },
            cx,
        );
        let mut grid = Grid::blank(40, 80, palette::FOREGROUND, palette::BACKGROUND);
        grid.viewport = Some(Viewport {
            top: 1,
            bottom: 40,
            total: 10000,
        });
        connection.receive(
            HostMessage::Grid {
                surface,
                seq: 1,
                frame: Frame::of(&grid),
                title: "Editor".into(),
            },
            cx,
        );
    });
    let opened = cx.update(|cx| {
        let _viewer = crate::surface_panel::build(SurfaceId(2), client.clone(), cx);
        assert!(messages.try_iter().any(|message| matches!(
            message,
            ClientMessage::Attach {
                surface: SurfaceId(2)
            }
        )));
        gpui_kit::open_window(WindowOptions::default(), cx, move |_, cx| {
            crate::surface_panel::build(surface, client, cx)
        })
    });
    let (window, _panel) = opened.await.expect("opening editor");
    cx.background_executor()
        .timer(Duration::from_millis(250))
        .await;
    window
        .update(cx, |_, window, cx| {
            let size = window.viewport_size();
            let press = |position| {
                PlatformInput::MouseDown(MouseDownEvent {
                    position,
                    button: MouseButton::Left,
                    click_count: 1,
                    ..Default::default()
                })
            };
            let release = |position| {
                PlatformInput::MouseUp(MouseUpEvent {
                    position,
                    button: MouseButton::Left,
                    click_count: 1,
                    ..Default::default()
                })
            };
            let text = point(px(50.), px(55.));
            window.dispatch_event(press(text), cx);
            window.dispatch_event(release(text), cx);
            assert!(
                messages
                    .try_iter()
                    .any(|m| matches!(m, ClientMessage::EditorClick { .. }))
            );
            let start = point(size.width - px(6.), px(12.));
            let end = point(size.width * 0.6, size.height * 0.7);
            window.dispatch_event(press(start), cx);
            for position in [start, end] {
                window.dispatch_event(
                    PlatformInput::MouseMove(MouseMoveEvent {
                        position,
                        pressed_button: Some(MouseButton::Left),
                        ..Default::default()
                    }),
                    cx,
                );
            }
            window.dispatch_event(release(end), cx);
            window.draw(cx).clear(cx);
            let sent: Vec<_> = messages
                .try_iter()
                .filter_map(|m| match m {
                    ClientMessage::EditorScroll { top, .. } => Some(top),
                    ClientMessage::EditorClick { .. } => panic!("thumb moved the cursor"),
                    _ => None,
                })
                .collect();
            assert!(matches!(&sent[..], [top] if *top > 5000), "{sent:?}");
            window.remove_window();
        })
        .expect("clicking and dragging in the editor");
}

async fn test_only_selection(cx: &mut AsyncApp) {
    use deck_protocol::{Grid, frames::Frame, palette};
    use gpui_kit::{
        MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput, point, px,
    };
    let (sender, messages) = mpsc::channel();
    let client = cx.new(|_| test_only_connection(sender));
    let surface = SurfaceId(1);
    client.update(cx, |connection, cx| {
        connection.receive(welcome(&[1]), cx);
        let mut grid = Grid::blank(4, 20, palette::FOREGROUND, palette::BACKGROUND);
        for row in grid.cells.chunks_mut(20) {
            for (cell, text) in row.iter_mut().zip("select this".chars()) {
                cell.text = text;
            }
        }
        connection.receive(
            HostMessage::Grid {
                surface,
                seq: 1,
                frame: Frame::of(&grid),
                title: "Selection".into(),
            },
            cx,
        );
    });
    let opened = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, move |_, cx| {
            crate::surface_panel::build(surface, client, cx)
        })
    });
    let (window, panel) = opened.await.expect("opening selection window");
    cx.background_executor()
        .timer(Duration::from_millis(250))
        .await;
    window.update(cx, |_, window, cx| {
        let cell = crate::grid_view::cell_size(window,cx);
        let start = point(px(1.), cell.height * 1.5);
        let position = point(cell.width * 6., start.y);
        window.dispatch_event(PlatformInput::MouseDown(MouseDownEvent {
            position: start, button: MouseButton::Left, click_count: 1, ..Default::default()
        }), cx);
        window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent {
            position, pressed_button: Some(MouseButton::Left), ..Default::default()
        }), cx);
        window.dispatch_event(PlatformInput::MouseUp(MouseUpEvent {
            position, button: MouseButton::Left, click_count: 1, ..Default::default()
        }), cx);
        assert_eq!(panel.read(cx).test_only_selection().as_deref(), Some("select"));
        // Only exercise the system clipboard on xtask's private Xvfb display.
        if cfg!(target_os = "linux") && std::env::var("DISPLAY").as_deref() == Ok(":7712") {
            window.dispatch_keystroke(Keystroke::parse("ctrl-c").expect("copy shortcut"), cx);
            assert_eq!(panel.read(cx).test_only_selection().as_deref(), Some("select"));
            window.dispatch_keystroke(Keystroke::parse("ctrl-c").expect("repeated copy"), cx);
            assert!(!messages.try_iter().any(|message| matches!(message, ClientMessage::Key { .. })));
            window.dispatch_keystroke(Keystroke::parse("ctrl-shift-v").expect("paste shortcut"), cx);
            assert!(messages.try_iter().any(|message|
                matches!(message, ClientMessage::Paste { surface: SurfaceId(1), text } if text == "select")));
        } else {
            window.dispatch_keystroke(Keystroke::parse("escape").expect("escape key"), cx);
        }
        assert!(panel.read(cx).test_only_selection().is_none());
        window.dispatch_keystroke(Keystroke::parse("ctrl-c").expect("interrupt shortcut"), cx);
        assert!(messages.try_iter().any(|message|
            matches!(message, ClientMessage::Key { surface: SurfaceId(1), key } if key.name == "c" && key.control)));
        window.remove_window();
    }).expect("checking mouse selection in the test window");
}

#[expect(
    clippy::print_stderr,
    reason = "print the replay command before a native crash"
)]
async fn fuzz_windows(seed: u64, root: &std::path::Path, cx: &mut AsyncApp) {
    eprintln!("windows: cargo xtask fuzz {seed} 1");
    let mut choices = Choices::new(seed);
    let path = root.join(format!("round-{seed}"));
    let mut ids = vec![1, 2];
    let mut next = 3;
    for visit in 0..2 + choices.below(3) {
        let (sender, messages) = mpsc::channel();
        let connection = cx.new(|_| test_only_connection(sender));
        let opened = cx.update(|cx| open_window(path.clone(), connection.clone(), false, cx));
        let (window, _) = opened.await.expect("opening a fuzz window");
        connection.update(cx, |connection, cx| connection.receive(welcome(&ids), cx));
        for _ in 0..4 + choices.below(12) {
            let event = match choices.below(5) {
                0 => welcome(&ids),
                1 | 2 if !ids.is_empty() => {
                    let id = ids.remove(choices.below(ids.len()));
                    HostMessage::Closed {
                        surface: SurfaceId(id),
                    }
                }
                _ => {
                    ids.push(next);
                    next += 1;
                    HostMessage::Opened {
                        surface: terminal(next - 1),
                    }
                }
            };
            connection.update(cx, |connection, cx| connection.receive(event, cx));
        }
        cx.background_executor()
            .timer(Duration::from_millis(60))
            .await;
        window
            .update(cx, |_, window, _| window.remove_window())
            .expect("closing fuzz window");
        cx.background_executor()
            .timer(Duration::from_millis(30))
            .await;
        for message in messages.try_iter() {
            assert!(
                !matches!(message, ClientMessage::Close { .. }),
                "spurious {message:?}"
            );
        }
        let bytes = std::fs::read(path.join("layout.json")).expect("saving before closing");
        let layout: serde_json::Value = serde_json::from_slice(&bytes).expect("valid saved layout");
        let mut stored = Vec::new();
        collect_tabs(&layout["center"], &mut stored);
        stored.sort_unstable();
        assert_eq!(stored, ids, "seed {seed} visit {visit}");
        // Other clients can change the tab set before this window reopens.
        if !ids.is_empty() && choices.below(2) == 0 {
            ids.remove(choices.below(ids.len()));
        }
    }
}

fn collect_tabs(node: &serde_json::Value, ids: &mut Vec<u64>) {
    if let Some(id) = node["info"]["panel"]["surface"].as_u64() {
        ids.push(id);
    }
    if let Some(children) = node["children"].as_array() {
        if let Some(active) = node["info"]["tabs"]["active_index"].as_u64() {
            assert!(children.is_empty() || active < children.len() as u64);
        }
        for child in children {
            collect_tabs(child, ids);
        }
    }
}

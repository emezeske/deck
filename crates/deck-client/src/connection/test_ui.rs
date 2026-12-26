//! A native window with a temporary saved layout and a connection whose
//! messages the test receives. GPUI dispatches input inside that window
//! alone. No system input permissions or running host are needed.

use std::cell::Cell;
use std::rc::Rc;

use deck_protocol::test_support::{Choices, seeds};
use deck_protocol::{SurfaceIcon, SurfaceKind};
use gpui_kit::{
    App, AppContext as _, AsyncApp, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, PlatformInput, Point, Window, WindowOptions, point, px,
};

use super::{
    BTreeMap, ClientMessage, Connection, Connections, Duration, HostMessage, PROTOCOL_VERSION,
    Screens, Status, SurfaceId, SurfaceInfo, mpsc,
};
use crate::workspace::{self, Target, Workspace};

/// Exercise real native windows without taking the desktop's focus.
/// Input is dispatched directly to GPUI, including in the fuzz runner.
pub(crate) fn test_only_open<V: gpui_kit::Render>(
    mut options: WindowOptions,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut App) -> gpui_kit::Entity<V> + 'static,
) -> gpui_kit::Task<anyhow::Result<(gpui_kit::AnyWindowHandle, gpui_kit::Entity<V>)>> {
    // Linux runs on a private display. Both desktop platforms need a
    // mapped window for GPUI's next-frame focus callbacks. On macOS,
    // show_behind orders the window in without first ordering it front.
    if !cfg!(target_os = "linux") {
        options.focus = false;
        options.show = cfg!(windows);
    }
    gpui_kit::open_window(options, cx, move |window, cx| {
        #[cfg(any(windows, target_os = "macos"))]
        crate::window_state::show_behind(window)
            .expect("showing the test window behind other apps");
        build(window, cx)
    })
}

fn test_only_connection(sender: mpsc::Sender<ClientMessage>) -> Connection {
    Connection {
        machine: String::new(),
        controls: None,
        dock: None,
        status: Status::Connecting,
        local: true,
        host: None,
        new_host: None,
        new_host_expiry: None,
        surfaces: BTreeMap::new(),
        notice: None,
        screens: Screens::default(),
        opens: std::collections::VecDeque::new(),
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
    test_only_open(crate::workspace::window_options(), cx, move |window, cx| {
        cx.global_mut::<Connections>()
            .0
            .insert(window.window_handle().window_id(), client.clone());
        let workspace = cx.new(|cx| {
            Workspace::new(
                client,
                Target::Local,
                None,
                crate::window_state::Placement::read(Some(path), false),
                window,
                cx,
            )
        });
        window.set_window_title("UI test");
        // Simulate the native window losing its initial focus before
        // the tab has been drawn. The other window keeps its focus.
        if blur {
            window.blur(cx);
        }
        workspace
    })
}

pub(crate) fn run(monitor: deck_crash::Guard) {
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
        crate::track_quit(cx, monitor);
        gpui_kit::init(cx);
        crate::style::init(cx);
        workspace::register(cx);
        // A family that did not load resolves to the same font as a made-up
        // one. The machine running this may not have the code font installed.
        let mut missing = crate::grid_view::styled_font(deck_protocol::Style::empty());
        let code = cx.text_system().resolve_font(&missing);
        missing.family = "No such family".into();
        assert_ne!(code, cx.text_system().resolve_font(&missing));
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
            test_splits(folder.path(), cx).await;
            crate::reading::test_reflow(cx).await;
            crate::home::search::test_reader(cx).await;
            crate::surface_panel::test_composer(cx).await;
            crate::home::test_chat(cx).await;
            test_only_output(cx).await;
            test_only_selection(cx).await;
            test_editor(cx).await;
            test_desktop_drop(folder.path(), cx).await;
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

fn press(position: Point<Pixels>) -> PlatformInput {
    PlatformInput::MouseDown(MouseDownEvent {
        position,
        button: MouseButton::Left,
        click_count: 1,
        ..Default::default()
    })
}

fn release(position: Point<Pixels>) -> PlatformInput {
    PlatformInput::MouseUp(MouseUpEvent {
        position,
        button: MouseButton::Left,
        click_count: 1,
        ..Default::default()
    })
}

pub(crate) fn drag(start: Point<Pixels>, end: Point<Pixels>, window: &mut Window, cx: &mut App) {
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
}

pub(crate) fn right_click(position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    window.dispatch_event(
        PlatformInput::MouseDown(MouseDownEvent {
            button: MouseButton::Right,
            position,
            click_count: 1,
            ..Default::default()
        }),
        cx,
    );
    window.dispatch_event(
        PlatformInput::MouseUp(MouseUpEvent {
            button: MouseButton::Right,
            position,
            click_count: 1,
            ..Default::default()
        }),
        cx,
    );
}

/// Keyboard copy needs a dispatch path even when a pointer selection
/// exists. Check it before the context menu moves focus.
pub(crate) fn copy_and_open_menu(
    expected: &str,
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let key = if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    };
    let shortcut = Keystroke::parse(key).expect("copy shortcut");
    let start = std::time::Instant::now();
    if cfg!(target_os = "linux") && std::env::var("DISPLAY").as_deref() == Ok(":7712") {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
            "clipboard sentinel".into(),
        ));
        window.dispatch_keystroke(shortcut, cx);
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(expected),
            "{key} must copy the selection"
        );
    } else {
        // Keep the owner's clipboard intact on a shared desktop.
        let copy = gpui_kit::base::input::Copy;
        let bound = window.bindings_for_action(&copy).iter().any(|binding| {
            binding.match_keystrokes(std::slice::from_ref(&shortcut)) == Some(false)
        });
        assert!(
            window.is_action_available(&copy, cx) && bound,
            "{key} has no Copy action for the selection, contexts {:?}",
            window.context_stack()
        );
    }
    if deck_protocol::profiling() {
        tracing::info!(elapsed=?start.elapsed(),"selected text copy check");
    }
    right_click(position, window, cx);
}

pub(crate) fn check_copy_menu(expected: &str, window: &mut Window, cx: &mut App) {
    window.draw(cx).clear(cx);
    assert!(
        window
            .context_stack()
            .iter()
            .any(|context| context.contains("PopupMenu")),
        "right-click should open the selection menu"
    );
    // Only the isolated test display owns its clipboard.
    if cfg!(target_os = "linux") && std::env::var("DISPLAY").as_deref() == Ok(":7712") {
        // A broken menu must not pass on the shortcut's clipboard contents.
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
            "before menu copy".into(),
        ));
        for key in ["down", "enter"] {
            window.dispatch_keystroke(Keystroke::parse(key).expect("valid menu key"), cx);
        }
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(expected)
        );
    } else {
        window.dispatch_keystroke(Keystroke::parse("escape").expect("Escape"), cx);
    }
}

async fn test_splits(root: &std::path::Path, cx: &mut AsyncApp) {
    let path = root.join("splits");
    let (sender, messages) = mpsc::channel();
    let connection = cx.new(|_| test_only_connection(sender));
    let opened = cx.update(|cx| open_window(path.clone(), connection.clone(), false, cx));
    let (window, workspace) = opened.await.expect("opening split test");
    connection.update(cx, |client, cx| client.receive(welcome(&[1, 2]), cx));
    #[cfg(windows)]
    connection.update(cx, |client, _| {
        client.host = Some((vec![1; 32], "127.0.0.1:1".into()));
    });
    let key = |key: &'static str, cx: &mut AsyncApp| {
        window
            .update(cx, |_, window, cx| {
                window.dispatch_keystroke(Keystroke::parse(key).expect("valid shortcut"), cx);
            })
            .expect("sending shortcut");
    };
    let frame = Duration::from_millis(100);
    cx.background_executor().timer(frame).await;
    key("ctrl-alt-right", cx);
    window
        .update(cx, |_, window, cx| {
            // Lay out the new panes and paint the divider's hitbox even
            // when macOS throttles frames for a covered test window.
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            let size = window.viewport_size();
            let start = point(size.width * 0.5, size.height * 0.5);
            let end = point(size.width * 0.6, start.y);
            drag(start, end, window, cx);
            window.draw(cx).clear(cx);
        })
        .expect("resizing the split");
    cx.background_executor().timer(frame).await;
    // A split on a lone tab needs a session. A simultaneous open from a
    // different client and a refused request must not steal its destination.
    key("ctrl-alt-down", cx);
    key("ctrl-alt-down", cx);
    let sent: Vec<_> = messages.try_iter().collect();
    assert_eq!(
        sent.iter()
            .filter(|m| matches!(m, ClientMessage::Command(_)))
            .count(),
        2,
        "{sent:?}"
    );
    connection.update(cx, |client, cx| {
        client.receive(HostMessage::Reply(Box::new(Err("refused".into()))), cx);
        for id in [3, 4] {
            client.receive(
                HostMessage::Opened {
                    surface: terminal(id),
                },
                cx,
            );
        }
    });
    let opened = |id, cx: &mut AsyncApp| {
        connection.update(cx, |client, cx| {
            client.receive(
                HostMessage::Reply(Box::new(Ok(deck_protocol::control::Reply::Opened(
                    SurfaceId(id),
                )))),
                cx,
            );
        });
    };
    opened(4, cx);
    cx.background_executor().timer(frame).await;
    key("ctrl-alt-t", cx);
    connection.update(cx, |client, cx| {
        client.receive(
            HostMessage::Opened {
                surface: terminal(5),
            },
            cx,
        );
    });
    opened(5, cx);
    cx.background_executor().timer(frame).await;
    // Check the first focus before a click or activation can repair it.
    #[cfg(windows)]
    window
        .update(cx, |_, window, cx| {
            crate::surface_panel::sotto::Endpoint::test_only_focused(window, cx)
        })
        .expect("checking Sotto on a new terminal before typing");
    #[cfg(windows)]
    {
        let panel = cx.update(|cx| {
            workspace
                .read(cx)
                .panel(SurfaceId(5), cx)
                .expect("new terminal")
        });
        test_only_preview(window, cx, Some("cargo test\n--workspace")).await;
        cx.background_executor().timer(frame).await;
        window
            .update(cx, |_, window, cx| {
                let close = panel.read(cx).test_only_close_button(cx);
                drag(close, close, window, cx);
                crate::surface_panel::sotto::Endpoint::test_only_focused(window, cx);
            })
            .expect("clicking discard");
        cx.background_executor().timer(frame).await;
        window
            .update(cx, |_, window, cx| {
                panel.read(cx).test_only_discarded(window);
                crate::surface_panel::sotto::Endpoint::test_only_focused(window, cx);
            })
            .expect("checking terminal focus after discard");
        test_only_preview(window, cx, None).await;
        cx.background_executor().timer(frame).await;
        test_only_preview(window, cx, None).await;
    }
    key("x", cx);
    assert!(messages.try_iter().any(|m| matches!(
        m,
        ClientMessage::Key {
            surface: SurfaceId(5),
            ..
        }
    )));
    // A singleton returned without an Opened broadcast keeps its pane.
    key("ctrl-alt-t", cx);
    opened(3, cx);
    // A tab menu can target a different pane from the one with keyboard focus.
    let origin = cx.update(|cx| {
        workspace
            .read(cx)
            .panel(SurfaceId(4), cx)
            .expect("source tab")
    });
    origin.update(cx, |panel, cx| panel.edit_markdown(cx));
    // Release the test handles so closing the window flushes its layout.
    drop((origin, workspace));
    assert!(messages.try_iter().any(|message| matches!(
        message, ClientMessage::Command(command) if matches!(*command,
            deck_protocol::control::Command::File(deck_protocol::files::FileCommand::Follow {
                surface: SurfaceId(4), ref path
            }) if path.is_empty())
    )));
    connection.update(cx, |client, cx| {
        client.receive(
            HostMessage::Opened {
                surface: terminal(6),
            },
            cx,
        );
    });
    opened(6, cx);
    window
        .update(cx, |_, window, _| window.remove_window())
        .expect("closing split test");
    cx.background_executor()
        .timer(Duration::from_millis(50))
        .await;
    let saved = || -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path.join("layout.json")).expect("split layout"))
            .expect("valid layout")
    };
    let layout = saved();
    let center = &layout["center"];
    let sizes = &center["info"]["stack"]["sizes"];
    assert!(
        sizes[0].as_f64() > sizes[1].as_f64(),
        "divider did not move: {layout}"
    );
    let right = &center["children"][1];
    assert_eq!(right["info"]["stack"]["axis"], 1, "{layout}");
    let mut tabs = Vec::new();
    collect_tabs(&right["children"][1], &mut tabs);
    assert_eq!(tabs, [4, 5, 6], "{layout}");
    tabs.clear();
    collect_tabs(&center["children"][0], &mut tabs);
    assert!(tabs.contains(&3), "{layout}");
    let reopened = cx.update(|cx| open_window(path.clone(), connection.clone(), false, cx));
    let (window, _) = reopened.await.expect("restoring split test");
    connection.update(cx, |client, cx| {
        client.receive(welcome(&[1, 2, 3, 4, 5, 6]), cx);
    });
    cx.background_executor().timer(frame).await;
    connection.update(cx, |client, cx| {
        for id in [4, 5, 6] {
            client.receive(
                HostMessage::Closed {
                    surface: SurfaceId(id),
                },
                cx,
            );
        }
    });
    window
        .update(cx, |_, window, _| window.remove_window())
        .expect("closing restored split");
    cx.background_executor()
        .timer(Duration::from_millis(50))
        .await;
    let restored = saved();
    let right = &restored["center"]["children"][1];
    assert_eq!(right["panel_name"], "TabPanel", "{restored}");
    assert_eq!(
        right["children"]
            .as_array()
            .expect("single remaining tab")
            .len(),
        1
    );
    assert!(
        !messages
            .try_iter()
            .any(|m| matches!(m, ClientMessage::Close { .. }))
    );
}

fn test_dialogs(window: &mut Window, cx: &mut App) {
    use gpui_kit::component::WindowExt as _;

    let start = std::time::Instant::now();
    crate::home::search::confirm_import(window, cx, |_| {
        panic!("keyboard dismissal must not resume an imported conversation");
    });
    window.draw(cx).clear(cx);
    assert!(window.has_active_dialog(cx));
    let resume_us = start.elapsed().as_micros();
    window.dispatch_keystroke(Keystroke::parse("enter").expect("enter key"), cx);
    if window.has_active_dialog(cx) {
        window.dispatch_keystroke(Keystroke::parse("escape").expect("escape key"), cx);
    }
    assert!(!window.has_active_dialog(cx));
    let start = std::time::Instant::now();
    crate::style::alert(
        "Cannot open file",
        "File not found.\n".repeat(80),
        window,
        cx,
    );
    window.draw(cx).clear(cx);
    assert!(window.has_active_dialog(cx));
    if deck_protocol::profiling() {
        tracing::info!(
            resume_us,
            alert_us = start.elapsed().as_micros(),
            "dialog first draw"
        );
    }
    window.dispatch_keystroke(Keystroke::parse("escape").expect("escape key"), cx);
    assert!(!window.has_active_dialog(cx));
}

async fn test_desktop_drop(folder: &std::path::Path, cx: &mut AsyncApp) {
    use gpui_kit::{ExternalPaths, FileDropEvent, component::WindowExt as _};
    let file = folder.join("dropped file.txt");
    assert!(file.is_absolute());
    std::fs::write(&file, "test").expect("drop fixture");
    let (sender, messages) = mpsc::channel();
    let client = cx.new(|_| test_only_connection(sender));
    client.update(cx, |connection, _| {
        connection.machine = "Test".into();
        connection.host = Some((vec![42; 32], "127.0.0.1:0".into()));
    });
    let path = folder.join("drop");
    std::fs::create_dir(&path).expect("drop window state");
    let opened = cx.update(|cx| open_window(path, client.clone(), false, cx));
    let (window, workspace) = opened.await.expect("opening drop target");
    client.update(cx, |connection, cx| connection.receive(welcome(&[1]), cx));
    cx.background_executor()
        .timer(Duration::from_millis(250))
        .await;
    window
        .update(cx, |_, window, cx| {
            window.draw(cx).clear(cx);
            let position = point(px(100.), px(100.));
            let paths = ExternalPaths([file].into_iter().collect());
            for event in [
                FileDropEvent::Entered { position, paths },
                FileDropEvent::Pending { position },
                FileDropEvent::Submit { position },
            ] {
                window.dispatch_event(PlatformInput::FileDrop(event), cx);
            }
            assert!(
                window.has_active_dialog(cx),
                "desktop drops require confirmation"
            );
            window.draw(cx).clear(cx);
            window.dispatch_keystroke(Keystroke::parse("enter").expect("enter key"), cx);
            assert!(window.has_active_dialog(cx), "Enter must not accept a drop");
            window.close_dialog(cx);
            test_dialogs(window, cx);
        })
        .expect("dropping a desktop file on a terminal");
    test_worktree_dialog(window, cx).await;
    window
        .update(cx, |_, window, cx| {
            crate::controls::test_only_shortcuts(&workspace, &client, window, cx);
        })
        .expect("project shortcut dispatch");
    window
        .update(cx, |_, window, _| window.remove_window())
        .expect("closing drop target");
    assert!(
        !messages
            .try_iter()
            .any(|message| matches!(message, ClientMessage::Paste { .. }))
    );
}

async fn test_worktree_dialog(window: gpui_kit::AnyWindowHandle, cx: &mut AsyncApp) {
    use gpui_kit::component::WindowExt as _;

    // The worktree field takes focus on the next frame. A blank name exercises
    // the same submit path as Create without contacting a real host.
    let (focused, frame) = futures::channel::oneshot::channel();
    window
        .update(cx, |_, window, cx| {
            crate::worktree::prompt(Target::Local, "demo".into(), Some(SurfaceId(1)), window, cx);
            window.on_next_frame(move |_, _| focused.send(()).expect("waiting for worktree focus"));
        })
        .expect("opening the fork dialog");
    match futures::future::select(
        frame,
        cx.background_executor().timer(Duration::from_secs(2)),
    )
    .await
    {
        futures::future::Either::Left((result, _)) => result.expect("worktree frame"),
        futures::future::Either::Right(_) => panic!("worktree dialog did not draw"),
    }
    let start = std::time::Instant::now();
    window
        .update(cx, |_, window, cx| {
            window.dispatch_keystroke(Keystroke::parse("enter").expect("Enter"), cx);
        })
        .expect("submitting the worktree name");
    window
        .update(cx, |_, window, cx| {
            window.draw(cx).clear(cx);
            if deck_protocol::profiling() {
                tracing::info!(elapsed = ?start.elapsed(), "worktree Enter to validation draw");
            }
            window.close_dialog(cx);
            assert!(
                window.has_active_dialog(cx),
                "Enter should show validation above the fork dialog"
            );
            window.close_dialog(cx);
            assert!(!window.has_active_dialog(cx), "Enter submitted twice");
        })
        .expect("checking worktree validation");
}

#[cfg(windows)]
async fn test_only_preview(
    window: gpui_kit::AnyWindowHandle,
    cx: &mut AsyncApp,
    transcript: Option<&str>,
) {
    let started = std::time::Instant::now();
    let finish = window
        .update(cx, |_, window, cx| {
            crate::surface_panel::sotto::Endpoint::test_only_preview(window, cx)
        })
        .expect("starting dictation");
    window
        .update(cx, |_, window, cx| window.draw(cx).clear(cx))
        .expect("drawing Sotto preview");
    if deck_protocol::profiling() {
        tracing::info!(elapsed=?started.elapsed(),"inline dictation preview to first draw");
    }
    // The visible-preview marker follows the painted frame every 50 ms.
    cx.background_executor()
        .timer(Duration::from_millis(120))
        .await;
    window
        .update(cx, |_, window, cx| {
            finish(transcript, window, cx);
        })
        .expect("ending dictation");
}

async fn test_editor(cx: &mut AsyncApp) {
    use deck_protocol::{Grid, Viewport, frames::Frame, palette};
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
        #[cfg(windows)]
        {
            grid.editor_path = Some(r"C:\Some ClientName Other\src\RenderEngine.rs".into());
            connection.host = Some((vec![1; 32], "127.0.0.1:1".into()));
            grid.cursor = Some(deck_protocol::Cursor {
                row: 0,
                column: 78,
                shape: deck_protocol::CursorShape::Bar,
            });
            for (cell, character) in grid
                .cells
                .iter_mut()
                .skip(54)
                .zip("A short paragraph about ".chars())
            {
                cell.text = character;
            }
        }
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
        test_only_open(WindowOptions::default(), cx, move |_, cx| {
            crate::surface_panel::build(surface, client, cx)
        })
    });
    let (window, panel) = opened.await.expect("opening editor");
    cx.background_executor()
        .timer(Duration::from_millis(250))
        .await;
    #[cfg(windows)]
    {
        window
            .update(cx, |_, window, cx| {
                use gpui_kit::Focusable as _;
                window.focus(&panel.read(cx).focus_handle(cx), cx);
                window.draw(cx).clear(cx);
            })
            .expect("focusing Neovim");
        test_only_preview(window, cx, None).await;
    }
    window
        .update(cx, |_, window, cx| {
            let size = window.viewport_size();
            let text = point(px(50.), px(55.));
            #[cfg(windows)]
            assert_eq!(
                crate::surface_panel::test_only_visible(window, cx),
                ["RenderEngine.rs"]
            );
            let generation = panel.read(cx).test_only_input_generation();
            window.dispatch_event(press(text), cx);
            window.dispatch_event(release(text), cx);
            assert!(
                messages
                    .try_iter()
                    .any(|m| matches!(m, ClientMessage::EditorClick { .. }))
            );
            let after_click = panel.read(cx).test_only_input_generation();
            assert_ne!(
                after_click, generation,
                "a cursor move must cancel delayed pastes"
            );
            let start = point(size.width - px(6.), px(12.));
            let end = point(size.width * 0.6, size.height * 0.7);
            drag(start, end, window, cx);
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
            assert_ne!(panel.read(cx).test_only_input_generation(), after_click);
            window.remove_window();
        })
        .expect("clicking and dragging in the editor");
}

async fn test_only_output(cx: &mut AsyncApp) {
    let (sender, _messages) = mpsc::channel();
    let client = cx.new(|_| test_only_connection(sender));
    let controls = cx.new(|_| crate::controls::test_only_log(&client));
    client.update(cx, |client, cx| {
        client.controls = Some(controls.clone());
        let mut output = terminal(1);
        output.icon = SurfaceIcon::Output;
        output.kind = SurfaceKind::Output;
        client.receive(
            HostMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
                surfaces: vec![output],
            },
            cx,
        );
    });
    let opened = cx.update(|cx| {
        test_only_open(WindowOptions::default(), cx, move |_, cx| {
            crate::surface_panel::build(SurfaceId(1), client, cx)
        })
    });
    let (window, _) = opened.await.expect("opening Output");
    window
        .update(cx, |_, window, cx| {
            crate::controls::test_only_output(&controls, window, cx);
        })
        .expect("selecting Output");
    window
        .update(cx, |_, window, cx| {
            check_copy_menu(crate::controls::TEST_ONLY_OUTPUT, window, cx);
            window.remove_window();
        })
        .expect("checking Output copy menu");
}

async fn test_only_selection(cx: &mut AsyncApp) {
    use deck_protocol::{Grid, frames::Frame, palette};
    let (sender, messages) = mpsc::channel();
    let client = cx.new(|_| test_only_connection(sender));
    let surface = SurfaceId(1);
    client.update(cx, |connection, cx| {
        connection.receive(welcome(&[1]), cx);
        #[cfg(windows)]
        {
            connection.host = Some((vec![1; 32], "127.0.0.1:1".into()));
        }
        let mut grid = Grid::blank(4, 20, palette::FOREGROUND, palette::BACKGROUND);
        grid.cursor = Some(deck_protocol::Cursor {
            row: 3,
            column: 12,
            shape: deck_protocol::CursorShape::Block,
        });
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
        test_only_open(WindowOptions::default(), cx, move |_, cx| {
            crate::surface_panel::build(surface, client, cx)
        })
    });
    let (window, panel) = opened.await.expect("opening selection window");
    cx.background_executor()
        .timer(Duration::from_millis(250))
        .await;
    window.update(cx, |_, window, cx| {
        let cell = crate::grid_view::cell_size(window,cx);
        let left = crate::surface_panel::GRID_MARGIN;
        let start = point(left + px(1.), cell.height * 1.5);
        let position = point(left + cell.width * 6., start.y);
        drag(start, position, window, cx);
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
    }).expect("checking mouse selection in the test window");
    window
        .update(cx, |_, window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(
                panel.read(cx).test_only_blinking(),
                window.is_window_active()
            );
        })
        .expect("checking the terminal cursor");
    #[cfg(windows)]
    {
        use crate::surface_panel::sotto::{Endpoint, Outcome};
        test_only_preview(window, cx, Some("cargo test\n--workspace")).await;
        let started = std::time::Instant::now();
        window
            .update(cx, |_, window, cx| {
                let draft = panel.read(cx).test_only_review(cx);
                if !window.is_window_active() {
                    draft.update(cx, |input, cx| input.focus(window, cx));
                }
                window.draw(cx).clear(cx);
            })
            .expect("focusing the draft");
        if deck_protocol::profiling() {
            tracing::info!(elapsed = ?started.elapsed(), "drawing terminal review after dictation");
        }
        test_only_preview(window, cx, None).await;
        window
            .update(cx, |_, window, cx| {
                let draft = panel.read(cx).test_only_review(cx);
                let stale = Endpoint::test_only_dictate("stale", window, cx, |window, cx| {
                    draft.update(cx, |input, cx| input.set_value("echo café", window, cx));
                });
                assert_eq!(stale, Outcome::Held);
                let result = Endpoint::test_only_dictate("done", window, cx, |_, _| {});
                assert_eq!(result, Outcome::Inserted);
                assert_eq!(draft.read(cx).value().as_ref(), "echo café done");
                window.dispatch_keystroke(Keystroke::parse("enter").expect("Enter"), cx);
                let commands = || {
                    messages
                        .try_iter()
                        .filter(|message| {
                            matches!(
                                message,
                                ClientMessage::Key { .. } | ClientMessage::Paste { .. }
                            )
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(commands(), Vec::<ClientMessage>::new());
                panel.update(cx, |panel, cx| panel.test_only_paste(window, cx));
                assert_eq!(
                    commands(),
                    [ClientMessage::Paste {
                        surface,
                        text: "echo café done".into(),
                    }]
                );
            })
            .expect("editing and pasting a single command");
    }
    window
        .update(cx, |_, window, _| window.remove_window())
        .expect("closing selection window");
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
        if ids.len() > 1 {
            cx.background_executor()
                .timer(Duration::from_millis(60))
                .await;
            let key = if choices.below(2) == 0 {
                "ctrl-alt-right"
            } else {
                "ctrl-alt-down"
            };
            window
                .update(cx, |_, window, cx| {
                    window.dispatch_keystroke(Keystroke::parse(key).expect("split shortcut"), cx);
                })
                .expect("splitting a fuzz window");
        }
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

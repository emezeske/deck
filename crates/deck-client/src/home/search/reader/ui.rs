//! Render through the normal GPUI root, with synthetic indexed records only.
use super::*;
use deck_protocol::archive::Summary;
use gpui_kit::{
    Bounds, Keystroke, MouseButton, MouseDownEvent, MouseUpEvent, PlatformInput, WindowBounds,
    WindowOptions, component::text::CaretAffinity, point, size,
};

fn sample(icon: SurfaceIcon) -> Conversation {
    let tool = match icon {
        SurfaceIcon::Codex => r#"spawn_agent {"message":"Check the frame timings"}"#,
        _ => r#"Agent {"description":"Check the frame timings"}"#,
    };
    let mut messages = vec![];
    let mut push = |role: &str, text: &str| {
        messages.push(Message {
            id: i64::try_from(messages.len()).expect("small fixture"),
            role: role.into(),
            text: text.into(),
        });
    };
    push("You", "Compare the renderer benchmarks.");
    push("Tool", tool);
    push("Tool", "No missed frames at 60 Hz.");
    push(
        "Agent",
        "The new renderer fits the **16 ms** budget. Reusing `TextLayout` made the largest difference. See the [profiling guide](https://example.org).\n\n| Scene | Before | After |\n|---|---:|---:|\n| Standard | 12.8 ms | 5.2 ms |\n| Dense | 25.1 ms | 9.4 ms |\n\n```diff\n- let layout = shape(text);\n+ let layout = cache.shape(text);\n```",
    );
    for _ in 0..10 {
        push("You", "How did you measure that?");
        push(
            "Agent",
            &"Measured the time from input until the first useful frame. ".repeat(18),
        );
    }
    push("You", "And the result?");
    push("Agent", "Measured again.");
    Conversation {
        summary: Summary {
            key: "test".into(),
            title: "Performance".into(),
            directory: "/project".into(),
            project: None,
            icon,
            updated: 0,
            open: None,
            imported: true,
            available: false,
            excerpt: String::new(),
            hit: 0,
        },
        earlier: false,
        later: true,
        parent: None,
        children: Vec::new(),
        messages,
    }
}

pub(crate) async fn test_reader(cx: &mut gpui_kit::AsyncApp) {
    struct Panel {
        reader: Entity<Reader>,
        width: gpui_kit::Pixels,
    }
    impl gpui_kit::Render for Panel {
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            _: &mut Context<'_, Self>,
        ) -> impl IntoElement {
            style::page()
                .w(self.width)
                .h(px(520.))
                .child(self.reader.clone())
        }
    }
    for icon in [SurfaceIcon::ClaudeCode, SurfaceIcon::Codex] {
        let opened = cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(580.), px(560.)),
                    cx,
                ))),
                ..WindowOptions::default()
            };
            gpui_kit::open_window(options, cx, move |_, cx| {
                let reader =
                    cx.new(|cx| Reader::new("fixture".into(), None, sample(icon), false, cx));
                cx.new(|_| Panel {
                    reader,
                    width: px(540.),
                })
            })
        });
        let (window, panel) = opened.await.expect("opening the history reader");
        window
            .update(cx, |_, window, cx| {
                let reader = panel.read(cx).reader.clone();
                let mut messages = sample(icon).messages;
                messages.truncate(1);
                messages.push(Message {
                    id: 50,
                    role: "Agent".into(),
                    text: "The command completed and the next one started.\n\n".repeat(80),
                });
                reader.update(cx, |reader, cx| reader.stream(messages.clone(), cx));
                window.draw(cx).clear(cx);
                let scroll = reader.read(cx).scroll.handle().clone();
                scroll.scroll_to_bottom();
                window.draw(cx).clear(cx);
                let before = scroll.offset().y;
                assert!(before < -px(500.));
                // A short progress update and an asynchronously parsed reply
                // can arrive together between two draws.
                messages.push(Message {
                    id: 51,
                    role: "Command".into(),
                    text: "cargo test".into(),
                });
                messages.push(Message {
                    id: 52,
                    role: "Agent".into(),
                    text: "The results are in.\n\n".repeat(280),
                });
                reader.update(cx, |reader, cx| reader.stream(messages.clone(), cx));
                window.draw(cx).clear(cx);
                assert_eq!(scroll.offset().y, -scroll.max_offset().y);
            })
            .expect("streaming a command followed by a long reply");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while cx.update(|cx| {
            panel.read(cx).reader.read(cx).blocks[3]
                .text
                .as_ref()
                .expect("reply")
                .read(cx)
                .is_parsing()
        }) {
            assert!(
                std::time::Instant::now() < deadline,
                "reply parse timed out"
            );
            cx.background_executor()
                .timer(std::time::Duration::from_millis(5))
                .await;
        }
        window
            .update(cx, |_, window, cx| {
                let reader = panel.read(cx).reader.clone();
                let mut messages = reader.read(cx).page.messages.clone();
                let scroll = reader.read(cx).scroll.handle().clone();
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                assert_eq!(scroll.offset().y, -scroll.max_offset().y, "clipped reply");
                reader.update(cx, |reader, cx| reader.toggle(2, cx));
                window.draw(cx).clear(cx);
                scroll.set_offset(point(px(0.), -scroll.max_offset().y));
                reader.update(cx, |reader, cx| {
                    reader.working(Some((Phase::Command, 1)), cx);
                });
                window.draw(cx).clear(cx);
                assert_eq!(
                    scroll.offset().y,
                    -scroll.max_offset().y,
                    "progress after reading a command"
                );
                reader.update(cx, |reader, cx| {
                    reader.working(None, cx);
                });
                window.draw(cx).clear(cx);
                reader.update(cx, |reader, cx| {
                    reader.working(Some((Phase::Command, 2)), cx);
                });
                // Wheel input can also arrive after the event, before paint.
                scroll.set_offset(point(px(0.), -px(140.)));
                window.draw(cx).clear(cx);
                assert_eq!(scroll.offset().y, -px(140.), "reading before the next draw");
                scroll.set_offset(point(px(0.), -scroll.max_offset().y));
                window.draw(cx).clear(cx);
                messages.truncate(2);
                reader.update(cx, |reader, cx| {
                    reader.working(None, cx);
                    reader.stream(messages.clone(), cx);
                });
                window.draw(cx).clear(cx);
                let before = scroll.offset().y;
                // Cross the synchronous Markdown limit. The previous layout must
                // remain visible until the larger reply finishes parsing.
                messages[1]
                    .text
                    .push_str(&"Another command completed.\n\n".repeat(20));
                reader.update(cx, |reader, cx| reader.stream(messages, cx));
                window.draw(cx).clear(cx);
                assert!(
                    scroll.offset().y <= before + px(1.),
                    "stream jumped from {before:?} to {:?}",
                    scroll.offset().y
                );
            })
            .expect("keeping streamed Markdown in view");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while cx.update(|cx| {
            panel.read(cx).reader.read(cx).blocks[1]
                .text
                .as_ref()
                .expect("streamed reply has a Markdown view")
                .read(cx)
                .is_parsing()
        }) {
            assert!(
                std::time::Instant::now() < deadline,
                "reply parse timed out"
            );
            cx.background_executor()
                .timer(std::time::Duration::from_millis(5))
                .await;
        }
        window
            .update(cx, |_, window, cx| {
                let reader = panel.read(cx).reader.clone();
                let scroll = reader.read(cx).scroll.handle().clone();
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                assert_eq!(scroll.offset().y, -scroll.max_offset().y);
                scroll.set_offset(point(px(0.), -px(140.)));
                window.draw(cx).clear(cx);
                let mut messages = reader.read(cx).page.messages.clone();
                let mut frames = vec![];
                for step in 0..20 {
                    let start = std::time::Instant::now();
                    let (role, text) = match (icon, step % 4) {
                        (SurfaceIcon::Codex, 0) => ("File changes", "completed\nsrc/lib.rs"),
                        (SurfaceIcon::Codex, 2) => ("Tool output", "Still running"),
                        (SurfaceIcon::Codex, _) => ("Command", "cargo test\ncompleted\n12 passed"),
                        (_, 0) => ("Tool", r#"Edit {"file_path":"src/lib.rs"}"#),
                        (_, 2) => ("Tool", "Still running"),
                        _ => ("Tool", r#"Bash {"command":"cargo test"}"#),
                    };
                    messages.push(Message {
                        id: 51 + step,
                        role: role.into(),
                        text: text.into(),
                    });
                    reader.update(cx, |reader, cx| reader.stream(messages.clone(), cx));
                    window.draw(cx).clear(cx);
                    frames.push(start.elapsed().as_micros());
                    assert_eq!(scroll.offset().y, -px(140.));
                }
                if deck_protocol::profiling() {
                    tracing::info!(?icon, draw_us=?frames,"streaming command frames");
                }
                assert_eq!(reader.read(cx).blocks.len(), 3);
                assert_eq!(
                    reader.read(cx).blocks[2].activity.as_deref(),
                    Some("Ran commands, File changes")
                );
            })
            .expect("reading earlier text during a command burst");
        window
            .update(cx, |_, window, cx| {
                let reader = panel.read(cx).reader.clone();
                let mut messages = sample(icon).messages;
                messages.truncate(1);
                let role = if icon == SurfaceIcon::Codex {
                    "Command"
                } else {
                    "Background command"
                };
                messages.push(Message {
                    id: 1,
                    role: role.into(),
                    text: "cargo test\n12 passed".into(),
                });
                messages.push(Message {
                    id: 2,
                    role: "Agent".into(),
                    text: "All **12 tests** passed.".into(),
                });
                reader.update(cx, |reader, cx| {
                    reader.stream(messages, cx);
                    reader.working(Some((Phase::Command, 12)), cx);
                });
                window.draw(cx).clear(cx);
                assert!(reader.read(cx).blocks[1].text.is_none());
                reader.update(cx, |reader, cx| reader.toggle(1, cx));
                window.draw(cx).clear(cx);
                assert!(reader.read(cx).blocks[1].text.is_some());
            })
            .expect("showing command progress");
        window
            .update(cx, |_, window, cx| {
                let reader = panel.read(cx).reader.clone();
                let picture = deck_protocol::live::Picture {
                    name: "app-icon.png".into(),
                    hash: [9; 32],
                };
                let hash = blake3::Hash::from_bytes(picture.hash).to_string();
                let rows = [
                    ("Image", hash.as_str()),
                    ("You", "Can you check the new icon in a split window?"),
                    ("Agent", "I’ll run the layout tests at both widths."),
                    ("Command", "cargo test narrow\ncompleted\n12 passed"),
                    ("Tool output", "12 tests passed"),
                    (
                        "File changes",
                        "completed\nsrc/layout.rs\n- let gap = 4;\n+ let gap = 8;",
                    ),
                    ("Command", "cargo test wide\ncompleted\n8 passed"),
                    ("Tool output", "8 tests passed"),
                    ("Tool", r#"view_image {"path":"C:\\work\\narrow.png"}"#),
                    (
                        "Agent",
                        "Both layouts passed. The icon stays aligned with the title.",
                    ),
                ]
                .into_iter()
                .enumerate()
                .map(|(index, (role, text))| Message {
                    id: i64::try_from(index).expect("small fixture"),
                    role: role.into(),
                    text: text.into(),
                })
                .collect();
                let start = std::time::Instant::now();
                reader.update(cx, |reader, cx| {
                    reader.pictures.insert(
                        &picture,
                        include_bytes!(concat!(
                            env!("CARGO_MANIFEST_DIR"),
                            "/../../assets/app-icon/linux/deck-48.png"
                        ))
                        .to_vec(),
                    );
                    reader.stream(rows, cx);
                    reader.working(None, cx);
                });
                window.draw(cx).clear(cx);
                let first = start.elapsed();
                assert_eq!(visible_rows(&reader.read(cx).blocks).len(), 5);
                let mut frames = vec![];
                for _ in 0..10 {
                    let now = std::time::Instant::now();
                    let open = !reader.read(cx).blocks[3].group_open;
                    reader.update(cx, |reader, cx| reader.set_group_open(3..5, open, cx));
                    window.draw(cx).clear(cx);
                    assert_eq!(
                        visible_rows(&reader.read(cx).blocks).len(),
                        if open { 7 } else { 5 }
                    );
                    frames.push(now.elapsed().as_micros());
                }
                if deck_protocol::profiling() {
                    tracing::info!(?icon,?first,draw_us=?frames,"work disclosure");
                }
                reader.update(cx, |reader, cx| reader.set_group_open(3..5, true, cx));
                frames.clear();
                for _ in 0..10 {
                    let now = std::time::Instant::now();
                    reader.update(cx, |reader, cx| reader.toggle(3, cx));
                    window.draw(cx).clear(cx);
                    frames.push(now.elapsed().as_micros());
                }
                if deck_protocol::profiling() {
                    tracing::info!(?icon,?first,draw_us=?frames,"image and command disclosure");
                }
                let parts = &reader.read(cx).blocks;
                assert_eq!(parts.len(), 6);
                assert!(parts[0].text.is_none());
                assert!(parts[3].text.is_none());
                if icon == SurfaceIcon::Codex {
                    assert_eq!(parts[4].activity.as_deref(), Some("Viewed narrow.png"));
                    assert_eq!(
                        group_label(&parts[3..5], &reader.read(cx).page.messages),
                        "Ran commands, File changes, Viewed narrow.png"
                    );
                    assert!(parts[4].view.is_some());
                    reader.update(cx, |reader, cx| reader.toggle(4, cx));
                    window.draw(cx).clear(cx);
                    assert!(reader.read(cx).blocks[4].expanded());
                    let mut rows = reader.read(cx).page.messages.clone();
                    rows.remove(0);
                    let mut reply = rows.pop().expect("final reply");
                    rows.push(Message {
                        id: reply.id,
                        role: "Subagent".into(),
                        text: "Checking the layout".into(),
                    });
                    reply.id += 1;
                    rows.push(reply);
                    reader.update(cx, |reader, cx| reader.stream(rows, cx));
                    assert!(reader.read(cx).blocks[3].expanded());
                    assert!(matches!(
                        visible_rows(&reader.read(cx).blocks)[2],
                        Row::Group(_, true)
                    ));
                    reader.update(cx, |reader, cx| reader.toggle(3, cx));
                    assert!(!reader.read(cx).blocks[3].expanded());
                    reader.update(cx, |reader, cx| reader.set_group_open(2..5, false, cx));
                    assert_eq!(visible_rows(&reader.read(cx).blocks).len(), 4);
                }
            })
            .expect("displaying a posted image beside command activity");
        window
            .update(cx, |_, window, cx| {
                let reader = panel.read(cx).reader.clone();
                let mut rows = vec![
                    Message {
                        id: 501,
                        role: "Command".into(),
                        text: "cargo test".into(),
                    },
                    Message {
                        id: 502,
                        role: "Agent".into(),
                        text: "The latest tests passed.".into(),
                    },
                ];
                reader.update(cx, |reader, cx| {
                    reader.limited_history = true;
                    reader.stream(rows.clone(), cx);
                    reader.scroll.to_bottom();
                });
                window.draw(cx).clear(cx);
                let scroll = reader.read(cx).scroll.handle().clone();
                assert_eq!(scroll.max_offset().y, px(0.));
                let text = "I checked the recording against the reference and compared the \
                changes in the pitch tracker. "
                    .repeat(4);
                rows.splice(
                    ..0,
                    (-63..0).flat_map(|id| {
                        [
                            Message {
                                id: id * 2,
                                role: "Agent".into(),
                                text: text.clone(),
                            },
                            Message {
                                id: id * 2 + 1,
                                role: deck_protocol::archive::ACTIVITY.into(),
                                text: "Ran commands".into(),
                            },
                        ]
                    }),
                );
                let start = std::time::Instant::now();
                reader.update(cx, |reader, cx| reader.stream(rows.clone(), cx));
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                let elapsed = start.elapsed();
                assert!(scroll.max_offset().y > px(4000.));
                assert_eq!(scroll.offset().y, -scroll.max_offset().y);
                let mut frames = Vec::new();
                for i in 1_u16..=8 {
                    scroll.set_offset(point(px(0.), -px(f32::from(i) * 80.)));
                    let start = std::time::Instant::now();
                    window.draw(cx).clear(cx);
                    frames.push(start.elapsed().as_micros());
                }
                let distance = scroll.max_offset().y + scroll.offset().y;
                rows.insert(
                    0,
                    Message {
                        id: -127,
                        role: "Agent".into(),
                        text,
                    },
                );
                reader.update(cx, |reader, cx| reader.stream(rows, cx));
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                assert!((scroll.max_offset().y + scroll.offset().y - distance).abs() <= px(1.));
                if deck_protocol::profiling() {
                    tracing::info!(?icon, ?elapsed, ?frames, "scrollback draw");
                }
            })
            .expect("keeping the latest reply in view when earlier dialogue arrives");
        window
            .update(cx, |_, _, cx| {
                panel.update(cx, |panel, cx| {
                    panel.reader =
                        cx.new(|cx| Reader::new("fixture".into(), None, sample(icon), false, cx));
                });
            })
            .expect("restoring the long conversation");
        window
            .update(cx, |_, window, cx| {
                window.draw(cx).clear(cx);
                let reader = panel.read(cx).reader.clone();
                let scroll = reader.read(cx).scroll.handle().clone();
                let text = reader.read(cx).blocks[0]
                    .text
                    .clone()
                    .expect("visible prompt");
                let caret = |offset| {
                    text.read(cx)
                        .bounds_for_source_offset(offset, CaretAffinity::Downstream)
                        .expect("visible word")
                        .center()
                };
                let range = (caret(0), caret(7));
                assert!(
                    range.0.x > scroll.bounds().left() + px(100.),
                    "short prompt should sit on the right"
                );
                assert!(range.1.x < scroll.bounds().right());
                crate::connection::test_ui::drag(range.0, range.1, window, cx);
                window.draw(cx).clear(cx);
                // The plain-text serializer adds a paragraph terminator.
                // Check the precise selection against the source instead.
                assert_eq!(text.read(cx).selected_source_range(), Some(0..7));
                let limit = scroll.max_offset().y;
                assert!(
                    limit > px(500.),
                    "scrollable distance {limit:?}, viewport {:?}",
                    scroll.bounds()
                );
                reader.update(cx, |reader, cx| reader.toggle(1, cx));
                window.draw(cx).clear(cx);
                assert!(scroll.max_offset().y > limit);
                assert_eq!(text.read(cx).selected_source_range(), Some(0..7));
                reader.update(cx, |reader, cx| reader.toggle(1, cx));
                window.draw(cx).clear(cx);
                assert_eq!(scroll.max_offset().y, limit);
                panel.update(cx, |panel, cx| {
                    panel.width = px(330.);
                    cx.notify();
                });
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                assert!(scroll.max_offset().y > limit);
                assert_eq!(text.read(cx).selected_source_range(), Some(0..7));
                let limit = scroll.max_offset().y;
                let mut frames = Vec::with_capacity(20);
                for step in 1..=20_u16 {
                    let start = std::time::Instant::now();
                    scroll.set_offset(point(px(0.), -limit * f32::from(step) / 20.));
                    window.draw(cx).clear(cx);
                    frames.push(start.elapsed().as_micros());
                }
                if deck_protocol::profiling() {
                    tracing::info!(?icon, draw_us=?frames, "history scroll frames");
                }
                assert!((scroll.offset().y + limit).abs() < px(1.));
                let last = reader
                    .read(cx)
                    .blocks
                    .last()
                    .expect("last reply")
                    .text
                    .as_ref()
                    .expect("visible reply");
                assert!(last.read(cx).bounds().intersects(&scroll.bounds()));
                let point = |offset| {
                    last.read(cx)
                        .bounds_for_source_offset(offset, CaretAffinity::Downstream)
                        .expect("reply text")
                        .center()
                };
                let position = point(4);
                crate::connection::test_ui::drag(point(0), point(8), window, cx);
                window.draw(cx).clear(cx);
                let transcript = reader.read(cx);
                assert!(
                    transcript.focus.contains_focused(window, cx),
                    "reply selection lost the Sotto target"
                );
                #[cfg(windows)]
                assert_eq!(
                    transcript.quote(window, cx).as_deref().map(str::trim),
                    Some("Measured")
                );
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
            })
            .expect("opening the transcript menu");
        window
            .update(cx, |_, window, cx| {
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
                    for key in ["down", "enter"] {
                        window
                            .dispatch_keystroke(Keystroke::parse(key).expect("valid menu key"), cx);
                    }
                    assert_eq!(
                        cx.read_from_clipboard()
                            .and_then(|item| item.text())
                            .as_deref(),
                        Some("Measured")
                    );
                }
            })
            .expect("checking the transcript menu");
        window
            .update(cx, |_, window, _| window.remove_window())
            .expect("closing the conversation");
    }
}

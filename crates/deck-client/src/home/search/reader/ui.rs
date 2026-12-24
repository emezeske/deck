//! Render through the normal GPUI root, with synthetic indexed records only.
use super::*;
use deck_protocol::archive::Summary;
use gpui_kit::{
    Bounds, WindowBounds, WindowOptions,
    component::{WindowExt as _, text::CaretAffinity},
    point, size,
};

fn chat_and_edit(icon: SurfaceIcon) -> Vec<Message> {
    let key = "a".repeat(64);
    let send = format!(
        "deck send wintermute/19 'Can you send a test greeting?'\ncompleted\n{key}:1  GLADOS/39 -> wintermute/19  Can you send a test greeting?"
    );
    let inbox = format!(
        "deck inbox --unread\ncompleted\n{key}:2  wintermute/19 -> GLADOS/39  Meow from Wintermute! Notification landed on all four paws."
    );
    let change = if icon == SurfaceIcon::ClaudeCode {
        (
            "Tool",
            r#"Edit {"file_path":"src/audio.rs","old_string":"fn render() {\n    run(1);\n}","new_string":"fn render() {\n    run(2);\n}"}"#,
        )
    } else {
        (
            "File changes",
            "completed\nsrc/audio.rs\n@@ -1,3 +1,3 @@\n fn render() {\n-    run(1);\n+    run(2);\n }",
        )
    };
    [
        ("Command", send.as_str()),
        ("You", deck_protocol::control::INBOX_NOTICE),
        ("Command", inbox.as_str()),
        ("Agent", "I updated the renderer."),
        change,
    ]
    .into_iter()
    .zip(0..)
    .map(|((role, text), id)| Message {
        id,
        role: role.into(),
        text: text.into(),
    })
    .collect()
}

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
    push(
        "Agent",
        "Measured again. [Listen](<listening comparison.html>)",
    );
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
        working: None,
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
            crate::connection::test_ui::test_only_open(options, cx, move |_, cx| {
                let reader =
                    cx.new(|cx| Reader::new("fixture".into(), None, sample(icon), false, cx));
                cx.new(|_| Panel {
                    reader,
                    width: px(540.),
                })
            })
        });
        let (window, panel) = opened.await.expect("opening the history reader");
        window.update(cx, |_, window, cx| {
            let reader = panel.read(cx).reader.clone();
            window.draw(cx).clear(cx);
            let start = std::time::Instant::now();
            let first = reader.read(cx).blocks[0].text.clone().expect("prompt");
            let top = first.read(cx).bounds().top();
            reader.update(cx, |reader, cx| {
                reader.test_only_page(true, vec![Message { id: -1, role: "Agent".into(), text: "Earlier reply.".repeat(12) }], cx);
            });
            window.draw(cx).clear(cx);
            let after = first.read(cx).bounds().top();
            assert!((top - after).abs() <= px(1.), "first frame jumped from {top:?} to {after:?}");
            window.draw(cx).clear(cx);
            assert!((top - first.read(cx).bounds().top()).abs() <= px(1.));
            if deck_protocol::profiling() {
                tracing::info!(?icon, elapsed = ?start.elapsed(), "prepending a conversation page");
            }
            reader.update(cx, |reader, cx| {
                reader.test_only_page(false, vec![Message { id: 100, role: "Agent".into(), text: "A later reply.".into() }], cx);
                assert_eq!(reader.page.messages.last().expect("appended reply").id, 100);
            });
            window.draw(cx).clear(cx);
            assert!((top - first.read(cx).bounds().top()).abs() <= px(1.));
            let mut hit = sample(icon);
            hit.messages.remove(0);
            let hit = cx.new(|cx| Reader::new("fixture".into(), None, hit, true, cx));
            let mut records = sample(icon);
            records.messages.truncate(1);
            records.messages[0].role = "Tool".into();
            hit.update(cx, |reader, cx| {
                assert!(reader.blocks[0].expanded());
                reader.test_only_page(true, records.messages, cx);
                assert!(reader.blocks[1].expanded(), "tool hit collapsed");
            });
            panel.update(cx, |panel, cx| {
                panel.reader = cx.new(|cx| Reader::new("fixture".into(), None, sample(icon), false, cx));
            });
        }).expect("preserving the search result on the first frame");
        window
            .update(cx, |_, window, cx| {
                let reader = panel.read(cx).reader.clone();
                // A completed wake can replace an ordinary text block at the same index.
                reader.update(cx, |reader, cx| {
                    let mut messages = reader.page.messages[..3].to_vec();
                    messages[0].text = deck_protocol::control::INBOX_NOTICE.into();
                    reader.stream(messages, cx);
                    assert!(!reader.blocks[0].expanded());
                    reader.toggle(0, cx);
                    assert!(reader.blocks[0].expanded());
                });
                window.draw(cx).clear(cx);
            })
            .expect("expanding a collaborator notice");
        window
            .update(cx, |_, window, cx| {
                let reader = panel.read(cx).reader.clone();
                reader.update(cx, |reader, cx| reader.stream(chat_and_edit(icon), cx));
                window.draw(cx).clear(cx);
                for index in [0, 1, 3] {
                    let start = std::time::Instant::now();
                    reader.update(cx, |reader, cx| reader.toggle(index, cx));
                    window.draw(cx).clear(cx);
                    assert!(reader.read(cx).blocks[index].detail.is_some());
                    if deck_protocol::profiling() {
                        let elapsed = start.elapsed();
                        tracing::info!(?icon, index, ?elapsed, "chat or diff expansion");
                    }
                }
            })
            .expect("expanding received and sent chat and edits");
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
                reader.update(cx, |reader, cx| reader.stream(rows.clone(), cx));
                window.draw(cx).clear(cx);
                window.draw(cx).clear(cx);
                assert!((scroll.max_offset().y + scroll.offset().y - distance).abs() <= px(1.));
                reader.update(cx, |reader, cx| {
                    reader.test_only_page(
                        true,
                        vec![Message {
                            id: -128,
                            role: "Agent".into(),
                            text: "Earlier".into(),
                        }],
                        cx,
                    );
                });
                window.draw(cx).clear(cx);
                let offset = scroll.offset().y;
                reader.update(cx, |reader, cx| {
                    rows.push(Message {
                        id: 503,
                        role: "Agent".into(),
                        text: "Incoming reply".into(),
                    });
                    reader.stream(rows, cx);
                    assert_eq!(reader.page.messages[0].id, -128);
                    assert_eq!(reader.page.messages.last().expect("new reply").id, 503);
                });
                window.draw(cx).clear(cx);
                assert!((scroll.offset().y - offset).abs() <= px(1.));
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
        let ((start, position, end), started) = window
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
                let points = (point(0), point(4), point(8));
                let link = point(19);
                // End the earlier selection of "Compare" before exercising
                // the link menu. A selection has its own Copy menu.
                crate::connection::test_ui::drag(points.1, points.1, window, cx);
                window.draw(cx).clear(cx);
                let started = std::time::Instant::now();
                crate::connection::test_ui::right_click(link, window, cx);
                assert!(reader.read(cx).link_menu.is_some());
                let chat = reader.read(cx);
                assert!(chat.edit_link("notes.MD#L8").is_some());
                assert!(chat.edit_link("https://example.org/notes.md").is_none());
                assert!(chat.edit_link("listening comparison.html").is_none());
                assert_eq!(chat.link_items("listening comparison.html").len(), 1);
                assert!(chat.link_items("https://example.org/notes.md").is_empty());
                assert!(
                    !window.has_active_dialog(cx),
                    "right-click must not follow an offline link"
                );
                (points, started)
            })
            .expect("right-clicking a report link");
        window
            .update(cx, |_, window, cx| {
                window.draw(cx).clear(cx);
                if deck_protocol::profiling() {
                    tracing::info!(?icon,elapsed=?started.elapsed(),"link menu first draw");
                }
                crate::connection::test_ui::check_copy_menu(
                    "listening comparison.html",
                    window,
                    cx,
                );
            })
            .expect("copying the link without opening it");
        window
            .update(cx, |_, window, cx| {
                window.draw(cx).clear(cx);
                let reader = panel.read(cx).reader.clone();
                assert!(reader.read(cx).link_menu.is_none());
                crate::connection::test_ui::drag(start, end, window, cx);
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
                crate::connection::test_ui::copy_and_open_menu("Measured", position, window, cx);
            })
            .expect("opening the transcript menu");
        window
            .update(cx, |_, window, cx| {
                crate::connection::test_ui::check_copy_menu("Measured", window, cx);
                crate::transfers::open_media(
                    Target::Remote {
                        machine: "studio".into(),
                        addresses: vec![],
                        key: None,
                    },
                    "/project/listening comparison.html".into(),
                    "listening comparison.html".into(),
                    100 * 1024 * 1024 + 1,
                    window,
                    cx,
                );
                assert!(
                    window.has_active_dialog(cx),
                    "ask before downloading a large report"
                );
                window.close_dialog(cx);
            })
            .expect("checking the transcript menu");
        window
            .update(cx, |_, window, _| window.remove_window())
            .expect("closing the conversation");
    }
}

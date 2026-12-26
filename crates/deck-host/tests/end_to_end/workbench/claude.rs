//! Exercise the installed Claude CLI against a disposable loopback model.
use super::{C, Link, Reply, TIMEOUT, TempDir, fs, local, until};
use deck_protocol::{
    SurfaceId, SurfaceKind, archive,
    live::{Action, AgentAction, Page, messages},
};
use serde_json::json;
use std::{
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::TcpListener,
    time::{Duration, Instant},
};

fn model(listener: &TcpListener, index: u32) -> bool {
    let mut stream = None;
    until(|| {
        stream = listener.accept().ok().map(|(socket, _)| socket);
        stream.is_some()
    });
    let mut socket = stream.expect("loopback model");
    // Except on Linux, it starts out non-blocking like its listener, and a
    // read fails when the request has not all arrived.
    socket.set_nonblocking(false).expect("blocking socket");
    socket
        .set_read_timeout(Some(TIMEOUT))
        .expect("read timeout");
    socket
        .set_write_timeout(Some(TIMEOUT))
        .expect("write timeout");
    let mut reader = BufReader::new(&socket);
    let mut size = None;
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).expect("fixture request") > 0);
        if line.trim().is_empty() {
            break;
        }
        if let Some(length) = line.to_lowercase().strip_prefix("content-length:") {
            size = Some(length.trim().parse::<usize>().expect("request length"));
        }
    }
    let mut bytes = vec![0; size.expect("Claude request")];
    reader.read_exact(&mut bytes).expect("fixture body");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("Claude input");
    let title = body
        .pointer("/output_config/format/schema/properties/title")
        .is_some();
    let prompt = body["messages"].to_string();
    if title {
        assert!(prompt.contains("first message") && !prompt.contains("image/png"));
    } else {
        let (model, effort) = if index == 5 {
            ("opus", "low")
        } else {
            ("sonnet", "high")
        };
        assert!(
            body["model"].as_str().is_some_and(|s| s.contains(model)),
            "{:?}",
            body["model"]
        );
        assert_eq!(body["output_config"]["effort"], effort);
        if index == 1 {
            assert!(prompt.contains("image/png") && prompt.contains("iVBOR"));
        }
        assert!(
            prompt.contains(match index {
                1 => "first message",
                2 => "second message",
                3 => "after model command",
                4 => "resumed message",
                _ => deck_protocol::control::INBOX_NOTICE,
            }),
            "{prompt}"
        );
        assert!(body["system"].to_string().contains("running inside Deck"));
    }
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
    .expect("fixture response");
    let id = format!("msg_{index}_{title}");
    let text = if title {
        json!({"title":"Audio engine review"}).to_string()
    } else {
        format!("Reply **{index}**")
    };
    for event in [
        json!({"type":"message_start","message":{"id":id,"type":"message","role":"assistant","content":[],"model":body["model"],"usage":{"input_tokens":8,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":8}}),
        json!({"type":"message_stop"}),
    ] {
        writeln!(
            socket,
            "event: {}\ndata: {event}\n",
            event["type"].as_str().expect("event")
        )
        .expect("fixture event");
        socket.flush().expect("flush event");
        std::thread::sleep(Duration::from_millis(50));
    }
    title
}

fn read(link: &mut Link, id: SurfaceId) -> Page {
    let start = Instant::now();
    loop {
        match link.live(id, Action::Read { after: None }) {
            Ok(page) => {
                let status = page
                    .state
                    .as_ref()
                    .and_then(|s| s.agent.as_ref())
                    .expect("interactive");
                assert!(status.failure.is_none(), "{page:?}");
                return page;
            }
            Err(error) => {
                assert!(
                    error.to_string().contains("Starting agent") && start.elapsed() < TIMEOUT,
                    "{error:#}"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

#[test]
fn claude_queue_restart_and_fork() {
    let state = TempDir::new().unwrap();
    let root = dunce::canonicalize(state.path()).unwrap();
    let root = root.as_path();
    let other = TempDir::new().unwrap();
    let peer = super::Identity::load_or_create_at(&other.path().join("identity.key")).unwrap();
    super::pair(root, &super::key(other.path()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = listener.local_addr().unwrap();
    let server = std::thread::Builder::new()
        .name("claude-fixture".into())
        .spawn(move || {
            let mut index = 1;
            for _ in 0..6 {
                if !model(&listener, index) {
                    index += 1;
                }
            }
            assert_eq!(index, 6);
        })
        .unwrap();
    fs::create_dir(root.join("claude")).unwrap();
    // Deck drops a key in the host's environment, but not one that Claude's
    // own settings name.
    fs::write(
        root.join("claude/settings.json"),
        r#"{"env":{"ANTHROPIC_API_KEY":"deck-local-test"}}"#,
    )
    .unwrap();
    let mut command = super::super::server_command(root, root, Some(root));
    command
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("CLAUDE_CODE_EFFORT_LEVEL", "max")
        .env("DISABLE_AUTOUPDATER", "1")
        .env("ANTHROPIC_BASE_URL", format!("http://{endpoint}"))
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("NO_PROXY", "127.0.0.1,localhost");
    let host = super::super::launch(command, root);
    let mut link = local(&host, root);
    let Reply::Opened(id) = link.call(C::OpenGeneral(SurfaceKind::Claude)).unwrap() else {
        panic!("Claude tab")
    };
    let start = read(&mut link, id);
    let models = &start.state.as_ref().unwrap().agent.as_ref().unwrap().models;
    let model = models.iter().find(|m| m.name.contains("sonnet")).unwrap();
    assert!(model.efforts.iter().any(|e| e == "high"));
    let choice = deck_protocol::live::Selection {
        model: model.name.clone(),
        effort: Some("high".into()),
    };
    link.call(C::SelectAgentModel {
        surface: id,
        launch: start.launch.clone(),
        selection: choice.clone(),
    })
    .unwrap();
    let (_, restored) = local(&host, root).conversation(id, None).unwrap();
    assert_eq!(restored.as_ref(), Some(&choice));
    let mut edit = super::pictured(&start.launch, "first message");
    let picture = edit.draft.images[0].clone();
    edit.draft.revision = super::dictate(&host, root, &peer, id, &edit.draft.text).revision;
    edit.submit = Some(
        start
            .state
            .unwrap()
            .agent
            .unwrap()
            .submission(start.launch.provider, restored.as_ref())
            .unwrap(),
    );
    link.live(id, Action::Compose(Box::new(edit))).unwrap();
    until(|| {
        let page = read(&mut link, id);
        let status = page.state.unwrap().agent.unwrap();
        if status.submitting || status.turn.is_none() {
            return false;
        }
        link.live(
            id,
            Action::Control {
                launch: start.launch.clone(),
                revision: status.revision,
                command: AgentAction::Queue("second message".into()),
            },
        )
        .unwrap();
        true
    });
    until(|| {
        let page = read(&mut link, id);
        let status = page.state.unwrap().agent.unwrap();
        let rows = messages(&page.entries);
        !status.submitting
            && status.turn.is_none()
            && rows.iter().any(|m| m.text.contains("Reply **2**"))
    });
    let page = read(&mut link, id);
    assert_eq!(
        messages(&page.entries)
            .iter()
            .filter(|m| m.role == "Agent")
            .count(),
        2,
        "{page:?}"
    );
    until(|| link.directory().unwrap().local.sessions[0].title == "Audio engine review");
    let (pages, _) = link.conversation(id, None).unwrap();
    let hash = blake3::Hash::from_bytes(picture.hash).to_hex().to_string();
    assert!(pages.iter().any(|page| {
        messages(&page.entries)
            .iter()
            .any(|message| message.role == "Image" && message.text == hash)
    }));
    let Reply::Thumbnails(cards) = link
        .call(C::Thumbnails {
            key: start.launch.archive_key(),
            hashes: vec![picture.hash],
        })
        .unwrap()
    else {
        panic!("missing thumbnail reply")
    };
    assert_eq!(cards[0].picture, picture);
    // Claude can change its model internally between two identical picker
    // selections. The following prompt still belongs to the saved model.
    for text in ["/model opus", "after model command"] {
        let state = read(&mut link, id).state.unwrap();
        let mut draft = state.draft;
        draft.text = text.into();
        let mut submit = state
            .agent
            .unwrap()
            .submission(start.launch.provider, Some(&choice))
            .unwrap();
        if text == "after model command" {
            // A surviving viewer may omit an unchanged selection.
            submit.selection = None;
        }
        link.live(
            id,
            Action::Compose(Box::new(deck_protocol::live::Edit {
                launch: start.launch.clone(),
                draft,
                uploads: vec![],
                submit: Some(submit),
            })),
        )
        .unwrap();
        until(|| {
            let state = read(&mut link, id).state.unwrap().agent.unwrap();
            !state.submitting && state.turn.is_none()
        });
    }
    link.call(C::RestartSession { id, message: None }).unwrap();
    let resumed = read(&mut link, id);
    until(|| link.directory().unwrap().local.sessions[0].title == "Audio engine review");
    assert_eq!(
        link.conversation(id, None).unwrap().1.as_ref(),
        Some(&choice)
    );
    assert_eq!(start.launch.conversation, resumed.launch.conversation);
    assert_ne!(start.launch.generation, resumed.launch.generation);
    assert!(
        messages(&resumed.entries)
            .iter()
            .any(|m| m.text == "Reply **2**"),
        "{resumed:?}"
    );
    let Reply::Opened(fork) = link.call(C::Archive(archive::Request::Fork(id))).unwrap() else {
        panic!("fork Claude")
    };
    let forked = read(&mut link, fork);
    assert_eq!(link.conversation(fork, None).unwrap().1, None);
    assert_ne!(start.launch.conversation, forked.launch.conversation);
    assert!(
        messages(&forked.entries)
            .iter()
            .any(|m| m.text == "first message"),
        "{forked:?}"
    );
    link.call(C::Close(fork)).unwrap();
    link.call(C::Rename(id, "First-class EWI support".into()))
        .expect("rename the source before forking");
    super::check_fork_title(&mut link, id, "First-class EWI support", |_, _| {});
    link.call(C::Close(id)).unwrap();
    let Reply::Opened(reopened) = link
        .call(C::Archive(archive::Request::Launch {
            key: format!("claude:{}", start.launch.conversation),
            fork: false,
            directory: None,
        }))
        .unwrap()
    else {
        panic!("reopen Claude")
    };
    let page = read(&mut link, reopened);
    let (_, restored) = link.conversation(reopened, None).unwrap();
    assert_eq!(restored.as_ref(), Some(&choice));
    assert_eq!(page.launch.conversation, start.launch.conversation);
    assert!(
        messages(&page.entries)
            .iter()
            .any(|m| m.text == "Reply **2**")
    );
    let state = page.state.unwrap();
    let mut draft = state.draft;
    draft.text = "resumed message".into();
    let submit = state
        .agent
        .unwrap()
        .submission(page.launch.provider, restored.as_ref())
        .unwrap();
    link.live(
        reopened,
        Action::Compose(Box::new(deck_protocol::live::Edit {
            launch: page.launch,
            draft,
            uploads: vec![],
            submit: Some(submit),
        })),
    )
    .unwrap();
    until(|| {
        let page = read(&mut link, reopened);
        let state = page.state.unwrap().agent.unwrap();
        state.turn.is_none()
            && !state.submitting
            && messages(&page.entries)
                .iter()
                .any(|m| m.text == "Reply **4**")
    });
    link.call(C::SelectAgentModel {
        surface: reopened,
        launch: read(&mut local(&host, root), reopened).launch,
        selection: deck_protocol::live::Selection {
            model: "opus".into(),
            effort: Some("low".into()),
        },
    })
    .unwrap();
    link.call(C::Send {
        session: None,
        to: format!("local/{}", reopened.0),
        text: "fixture wake".into(),
    })
    .unwrap();
    server.join().unwrap();
    until(|| {
        let agent = read(&mut link, reopened).state.unwrap().agent.unwrap();
        if agent.inbox_ack.is_none() || agent.submitting || agent.turn.is_some() {
            return false;
        }
        assert!(agent.selected.model.contains("opus"));
        assert_eq!(agent.selected.effort.as_deref(), Some("low"));
        true
    });
    let caption = format!(
        "Received chat from Captain/{}",
        link.directory().unwrap().local.name
    );
    assert!(
        messages(&read(&mut link, reopened).entries)
            .iter()
            .any(|row| row.role == "You"
                && deck_protocol::control::inbox_label(&row.text) == Some(caption.as_str()))
    );
    let delivered = read(&mut link, reopened);
    super::check_received_chat(&mut link, &delivered);
    link.call(C::Close(reopened)).unwrap();
}

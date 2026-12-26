//! Real installed CLI, disposable home, local deterministic Responses stream.
use super::{C, Link, Reply, TIMEOUT, TempDir, fs, local, until};
use deck_protocol::{
    SurfaceId, SurfaceKind, archive,
    live::{Action, Event, ItemKind, Page, Selection},
};
use std::{
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::TcpListener,
    time::Duration,
};

fn model(listener: &TcpListener) -> serde_json::Value {
    listener.set_nonblocking(true).expect("local model fixture");
    let mut stream = None;
    until(|| {
        stream = listener.accept().ok().map(|(stream, _)| stream);
        stream.is_some()
    });
    let mut stream = stream.expect("local model fixture");
    // Except on Linux, it starts out non-blocking like its listener, and a
    // read fails when the request has not all arrived.
    stream.set_nonblocking(false).expect("local model fixture");
    stream
        .set_read_timeout(Some(TIMEOUT))
        .expect("local model fixture");
    stream
        .set_write_timeout(Some(TIMEOUT))
        .expect("local model fixture");
    let mut reader = BufReader::new(&stream);
    let mut size = None;
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).expect("local model fixture") > 0);
        if line.trim().is_empty() {
            break;
        }
        if let Some(length) = line.to_lowercase().strip_prefix("content-length:") {
            size = Some(length.trim().parse::<usize>().expect("local model fixture"));
        }
    }
    let mut body = vec![0; size.expect("local model fixture")];
    reader.read_exact(&mut body).expect("local model fixture");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
    .expect("local model fixture");
    for event in [
        r#"{"type":"response.created","response":{"id":"r_1"}}"#,
        r#"{"type":"response.output_item.added","item":{"type":"message","role":"assistant","id":"msg_1","content":[]},"output_index":0}"#,
        r#"{"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"**Hello**"}"#,
        r#"{"type":"response.output_item.done","item":{"type":"message","role":"assistant","id":"msg_1","content":[{"type":"output_text","text":"**Hello**"}]},"output_index":0}"#,
        r#"{"type":"response.completed","response":{"id":"r_1","status":"completed","usage":{"input_tokens":5,"output_tokens":3,"total_tokens":8}}}"#,
    ] {
        writeln!(stream, "data: {event}\n").expect("local model fixture");
        stream.flush().expect("local model fixture");
        std::thread::sleep(Duration::from_millis(25));
    }
    serde_json::from_slice(&body).expect("Codex model request")
}

// The app-server can acknowledge developerInstructions without including
// them in the model request. Check the first turn of the inherited thread.
fn check_checkout(link: &mut Link, id: SurfaceId, listener: &TcpListener, fork: bool) {
    let page = read(link, id);
    let state = page.state.expect("inherited session");
    let submit = state
        .agent
        .expect("inherited agent")
        .submission(page.launch.provider, None)
        .expect("first user prompt");
    let mut draft = state.draft;
    draft.text = "Where are we?".into();
    link.live(
        id,
        Action::Compose(Box::new(deck_protocol::live::Edit {
            launch: page.launch,
            draft,
            uploads: vec![],
            submit: Some(submit),
        })),
    )
    .expect("submit a prompt to the inherited thread");
    let request = model(listener);
    assert!(
        request["input"]
            .as_array()
            .expect("model input")
            .iter()
            .any(|item| {
                let text = item["content"].to_string();
                item["role"] == "developer"
                    && text.contains("supersede earlier Deck checkout and branch instructions")
                    && text.contains("This conversation is a fork.") == fork
                    && text.contains("Project example, primary checkout") == fork
            })
    );
    until(|| {
        let agent = read(link, id)
            .state
            .and_then(|state| state.agent)
            .expect("inherited agent state");
        assert!(agent.failure.is_none(), "{:?}", agent.failure);
        agent.turn.is_none() && !agent.submitting
    });
}

fn read(link: &mut Link, id: SurfaceId) -> Page {
    let start = std::time::Instant::now();
    loop {
        match link.live(id, Action::Read { after: None }) {
            Ok(page) => return page,
            Err(error) => {
                assert!(
                    error.to_string().contains("Starting agent") && start.elapsed() < TIMEOUT,
                    "{error:#}"
                );
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }
}

fn answer(page: &Page) -> bool {
    page.entries.iter().any(|entry|matches!(&entry.event,Event::Item{kind:ItemKind::Assistant,text,..} if text=="**Hello**"))
}

#[test]
fn closing_during_initialize_stops_the_private_server() {
    let state = TempDir::new().unwrap();
    let home = dunce::canonicalize(state.path()).unwrap();
    let root = home.as_path();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    // The server deliberately outlives stdin. Only stopping the group
    // before the owner exits can prevent it continuing after close.
    #[cfg(windows)]
    fs::write(
        bin.join("codex.cmd"),
        "@echo off\r\nset /p hello=\r\necho ready>ready\r\nset /p more=\r\necho leaked>leaked\r\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let script = bin.join("codex");
        fs::write(
            &script,
            "#!/bin/sh\nread -r hello\n: >ready\nread -r more\n: >leaked\n",
        )
        .unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut command = super::super::server_command(root, root, Some(root));
    command.env("PATH", &bin).env_remove("SHELL");
    let host = super::super::launch(command, root);
    let mut link = local(&host, root);
    let Reply::Opened(id) = link.call(C::OpenGeneral(SurfaceKind::Codex)).unwrap() else {
        panic!("no tab")
    };
    until(|| root.join("ready").exists());
    link.call(C::Close(id)).unwrap();
    let lock = fs::File::options()
        .write(true)
        .open(root.join("host/sessions/1/lock"))
        .unwrap();
    until(|| lock.try_lock().is_ok());
    std::thread::sleep(Duration::from_millis(100));
    assert!(!root.join("leaked").exists());
}

#[test]
fn codex_turn_survives_restart_fork_and_archive_resume() {
    let state = TempDir::new().unwrap();
    let home = dunce::canonicalize(state.path()).unwrap();
    let root = home.as_path();
    let other = TempDir::new().unwrap();
    let peer = super::Identity::load_or_create_at(&other.path().join("identity.key")).unwrap();
    super::pair(root, &super::key(other.path()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = listener.local_addr().unwrap();
    let inherited = listener.try_clone().unwrap();
    let server = std::thread::Builder::new()
        .name("fixture-model".into())
        .spawn(move || [model(&listener), model(&listener)])
        .unwrap();
    fs::create_dir(root.join("codex")).unwrap();
    fs::write(
        root.join("codex/config.toml"),
        format!(
            r#"
model_provider="decktest"
model="gpt-5.4"
model_reasoning_effort="medium"
[model_providers.decktest]
name="Offline fixture"
base_url="http://{endpoint}/v1"
wire_api="responses"
request_max_retries=0
stream_max_retries=0
[projects.{}]
trust_level="trusted"
"#,
            serde_json::to_string(root).unwrap()
        ),
    )
    .unwrap();
    let mut command = super::super::server_command(root, root, Some(root));
    command
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("HTTP_PROXY", "http://127.0.0.1:1");
    let host = super::super::launch(command, root);
    let mut link = local(&host, root);
    let Reply::Opened(id) = link.call(C::OpenGeneral(SurfaceKind::Codex)).unwrap() else {
        panic!("no tab")
    };
    let empty = read(&mut link, id);
    link.call(C::Archive(archive::Request::Search(
        archive::Query::default(),
    )))
    .unwrap();
    let mut edit = super::pictured(&empty.launch, "Say hello");
    edit.draft.revision = super::dictate(&host, root, &peer, id, &edit.draft.text).revision;
    let save = Action::Compose(Box::new(edit.clone()));
    let saved = link.live(id, save.clone()).unwrap().state.unwrap().draft;
    assert!(link.live(id, save).is_err());
    let mut chosen = None;
    until(|| {
        let state = read(&mut link, id).state.unwrap().agent.unwrap();
        assert!(state.model_error.is_none(), "{:?}", state.model_error);
        chosen = state
            .models
            .iter()
            .find(|m| {
                m.name != "gpt-5.4"
                    && m.efforts.iter().any(|e| e == "high")
                    && m.efforts.iter().any(|e| e == "low")
            })
            .map(|m| Selection {
                model: m.name.clone(),
                effort: Some("high".into()),
            });
        chosen.is_some()
    });
    let choice = chosen.unwrap();
    link.call(C::SelectAgentModel {
        surface: id,
        launch: empty.launch.clone(),
        selection: choice.clone(),
    })
    .unwrap();
    link.call(C::RestartSession { id, message: None }).unwrap();
    let first = read(&mut link, id);
    assert_ne!(first.launch.conversation, empty.launch.conversation);
    let Reply::Search(history) = link
        .call(C::Archive(archive::Request::Search(
            archive::Query::default(),
        )))
        .unwrap()
    else {
        panic!("missing history")
    };
    assert_eq!(history.rows.len(), 1);
    assert_eq!(
        history.rows[0].key,
        format!("codex:{}", first.launch.conversation)
    );
    assert_eq!(first.state.as_ref().unwrap().draft, saved);
    let (_, restored) = link.conversation(id, None).unwrap();
    assert_eq!(restored.as_ref(), Some(&choice));
    let picture = saved.images[0].clone();
    let Reply::Thumbnails(draft_cards) = link
        .call(C::Thumbnails {
            key: first.launch.archive_key(),
            hashes: vec![picture.hash],
        })
        .unwrap()
    else {
        panic!("missing saved draft thumbnail")
    };
    assert_eq!(draft_cards[0].picture, picture);
    edit.launch = first.launch.clone();
    edit.draft = saved;
    edit.uploads.clear();
    until(|| {
        let state = read(&mut link, id).state.unwrap().agent.unwrap();
        assert!(state.model_error.is_none(), "{:?}", state.model_error);
        if state.models.is_empty() {
            return false;
        }
        edit.submit = Some(
            state
                .submission(first.launch.provider, restored.as_ref())
                .unwrap(),
        );
        true
    });
    let command = Action::Compose(Box::new(edit));
    let sent = link.live(id, command.clone()).unwrap().state.unwrap().draft;
    assert_eq!(sent.revision, 3);
    assert_eq!(sent.text, "");
    assert_eq!(sent.images.len(), 0);
    assert!(link.live(id, command).is_err());
    until(|| {
        let page = read(&mut link, id);
        let state = page.state.as_ref().unwrap().agent.as_ref().unwrap();
        assert!(state.failure.is_none(), "{page:?}");
        if !state.submitting && state.turn.is_none() {
            assert!(answer(&page), "{page:?}");
            assert_eq!(state.tokens, Some(8));
            assert!(
                page.entries
                    .iter()
                    .any(|entry| matches!(entry.event, Event::Text { .. }))
            );
            true
        } else {
            false
        }
    });
    let (pages, _) = link.conversation(id, None).unwrap();
    let hash = pages
        .iter()
        .flat_map(|page| &page.entries)
        .find_map(|entry| match &entry.event {
            Event::Item {
                kind: ItemKind::Image,
                text,
                ..
            } => Some(text),
            _ => None,
        })
        .expect("posted image");
    let hash = *blake3::Hash::from_hex(hash).unwrap().as_bytes();
    let Reply::Thumbnails(cards) = link
        .call(C::Thumbnails {
            key: format!("codex:{}", first.launch.conversation),
            hashes: vec![hash],
        })
        .unwrap()
    else {
        panic!("missing thumbnail reply")
    };
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].picture.hash, hash);
    assert_eq!(cards, draft_cards);
    let Reply::Text(screen) = link.call(C::Screen(id)).unwrap() else {
        panic!("no screen")
    };
    assert!(
        screen.contains("Say hello") && screen.contains("**Hello**"),
        "{screen:?}"
    );
    let title = serde_json::json!({
        "id":first.launch.conversation, "thread_name":"Greeting test",
        "updated_at":"2026-01-01T00:00:00Z"
    });
    writeln!(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("codex/session_index.jsonl"))
            .unwrap(),
        "{title}"
    )
    .unwrap();
    until(|| link.directory().unwrap().local.sessions[0].title == "Greeting test");
    link.call(C::RestartSession { id, message: None }).unwrap();
    let next = read(&mut link, id);
    assert_eq!(first.launch.conversation, next.launch.conversation);
    until(|| link.directory().unwrap().local.sessions[0].title == "Greeting test");
    assert_ne!(first.launch.generation, next.launch.generation);
    until(|| answer(&read(&mut link, id)));
    let choice = Selection {
        effort: Some("low".into()),
        ..choice
    };
    link.call(C::SelectAgentModel {
        surface: id,
        launch: next.launch.clone(),
        selection: choice.clone(),
    })
    .unwrap();
    link.call(C::Send {
        session: None,
        to: format!("local/{}", id.0),
        text: "fixture wake".into(),
    })
    .unwrap();
    let [body, wake] = server.join().unwrap();
    assert!(body["input"].to_string().contains("data:image/png;base64,"));
    assert_eq!(body["model"], choice.model);
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(wake["model"], choice.model);
    assert_eq!(wake["reasoning"]["effort"], "low");
    assert!(!wake["input"].to_string().contains("Received chat from"));
    assert!(
        !wake["input"]
            .to_string()
            .contains("This conversation is a fork.")
    );
    assert!(
        wake["input"]
            .to_string()
            .contains(deck_protocol::control::INBOX_NOTICE)
    );
    until(|| {
        let agent = read(&mut link, id).state.unwrap().agent.unwrap();
        if agent.inbox_ack.is_none() || agent.turn.is_some() || agent.submitting {
            return false;
        }
        assert_eq!(agent.selected, choice);
        true
    });
    let caption = format!(
        "Received chat from Captain/{}",
        link.directory().unwrap().local.name
    );
    assert!(read(&mut link, id).entries.iter().any(|entry| matches!(
        &entry.event,Event::Item {kind:ItemKind::User,text,..}
            if deck_protocol::control::inbox_label(text)==Some(caption.as_str())
    )));
    let delivered = read(&mut link, id);
    super::check_received_chat(&mut link, &delivered);
    let Reply::Opened(fork) = link.call(C::Archive(archive::Request::Fork(id))).unwrap() else {
        panic!("missing fork")
    };
    assert_ne!(
        read(&mut link, fork).launch.conversation,
        next.launch.conversation
    );
    until(|| answer(&read(&mut link, fork)));
    assert_eq!(link.conversation(fork, None).unwrap().1, None);
    link.call(C::Close(fork)).unwrap();
    super::check_fork_title(&mut link, id, "Greeting test", |link, fork| {
        until(|| answer(&read(link, fork)));
        check_checkout(link, fork, &inherited, true);
    });
    link.call(C::Close(id)).unwrap();
    let key = format!("codex:{}", next.launch.conversation);
    let Reply::Opened(restored) = link
        .call(C::Archive(archive::Request::Launch {
            key,
            fork: false,
            directory: None,
        }))
        .unwrap()
    else {
        panic!("missing archive")
    };
    assert_eq!(
        read(&mut link, restored).launch.conversation,
        next.launch.conversation
    );
    until(|| answer(&read(&mut link, restored)));
    assert_eq!(link.conversation(restored, None).unwrap().1, Some(choice));
    let (replay, _) = link.conversation(restored, None).unwrap();
    assert!(replay.iter().flat_map(|p| &p.entries).any(|entry| matches!(&entry.event,
        Event::Item{kind:ItemKind::Image, text,..} if text == blake3::Hash::from_bytes(hash).to_hex().as_str()
    )), "missing posted attachment after resume");
    check_checkout(&mut link, restored, &inherited, false);
    link.call(C::Close(restored)).unwrap();
}

//! Host integration tests use separate keys, state, job logs and scratch repositories.
use super::{Host, Identity, TIMEOUT, secure, start_host};
use deck_protocol::control::{Command as C, Link, Message, Project, Reply};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::TempDir;
#[cfg(feature = "test-support")]
#[path = "workbench/claude.rs"]
mod claude;
#[cfg(feature = "test-support")]
#[path = "workbench/codex.rs"]
mod codex;

#[cfg(feature = "test-support")]
fn check_received_chat(link: &mut Link, page: &deck_protocol::live::Page) {
    let rows = deck_protocol::live::messages(&page.entries);
    let receipt = rows
        .iter()
        .filter(|row| row.role == "You")
        .find_map(|row| deck_protocol::control::displayed_receipt(&row.text))
        .expect("the wake message carries a receipt");
    let Reply::ChatReceipt(lines) = link
        .call(C::ChatReceipt(receipt.to_owned()))
        .expect("fetch chat receipt")
    else {
        panic!("missing delivered messages")
    };
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].text, "fixture wake");
    assert_eq!(
        lines[0].from,
        format!(
            "Captain/{}",
            link.directory().expect("read test directory").local.name
        )
    );
}

#[cfg(feature = "test-support")]
fn dictate(
    host: &Host,
    root: &Path,
    peer: &Identity,
    id: deck_protocol::SurfaceId,
    text: &str,
) -> deck_protocol::live::Draft {
    use deck_protocol::live::{Action, Draft, Viewer};
    let remote = || {
        Link::connect(
            host.address.parse().expect("test host address"),
            &key(root),
            peer,
        )
        .expect("paired connection")
    };
    let mut viewer = Viewer::default();
    viewer.refresh(&mut remote(), id).expect("first read");
    let cursor = viewer.cursor().expect("attached viewer").clone();
    let draft = Draft {
        text: text.into(),
        ..viewer.state().expect("current draft").draft.clone()
    };
    let commit = Action::Dictate { cursor, draft };
    let mut connection = remote();
    connection
        .live(id, commit.clone())
        .expect("saving dictation");
    drop(connection);
    let mut next = remote();
    assert!(next.live(id, commit).is_err());
    viewer.refresh(&mut next, id).expect("reading receipt");
    let state = viewer.state().expect("updated draft");
    assert_eq!(state.draft.text, text);
    assert_eq!(state.draft.revision, 1);
    let agent = state.agent.as_ref().expect("native agent");
    assert!(agent.turn.is_none() && !agent.submitting);
    state.draft.clone()
}

#[cfg(feature = "test-support")]
fn pictured(launch: &deck_protocol::live::Launch, text: &str) -> deck_protocol::live::Edit {
    use base64::Engine as _;
    use deck_protocol::live::{Draft, Edit, Picture};
    let bytes=base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=").expect("fixture PNG");
    let image = Picture {
        hash: *blake3::hash(&bytes).as_bytes(),
        name: "Screenshot.png".into(),
    };
    Edit {
        launch: launch.clone(),
        draft: Draft {
            revision: 0,
            text: text.into(),
            images: vec![image],
        },
        uploads: vec![bytes],
        submit: None,
    }
}

fn key(root: &Path) -> String {
    secure::key_to_hex(
        Identity::load_or_create_at(&root.join("identity.key"))
            .expect("workbench test fixture")
            .public_key(),
    )
}

#[cfg(feature = "test-support")]
#[test]
fn live_approval_survives_host_replacement_and_only_one_viewer_can_answer() {
    use super::{launch, open_test_agent, park_sessions, server_command};
    use deck_protocol::live::{Action, Decision, Draft, Event, Outcome, Request, Viewer};
    let state = TempDir::new().unwrap();
    let root = state.path();
    let other = TempDir::new().unwrap();
    let peer = Identity::load_or_create_at(&other.path().join("identity.key")).unwrap();
    pair(root, &key(other.path()));
    let mut command = server_command(root, root, None);
    command.env("DECK_TEST_LIVE_APPROVAL", "1");
    let host = launch(command, root);
    let id = open_test_agent(&host, root);
    let remote =
        |host: &Host| Link::connect(host.address.parse().unwrap(), &key(root), &peer).unwrap();
    let mut one = local(&host, root);
    let mut two = remote(&host);
    let mut viewer = Viewer::default();
    viewer.refresh(&mut two, id).unwrap();
    let initial = viewer.cursor().unwrap().clone();
    let launch = initial.launch.clone();
    let pending = viewer.state().unwrap().pending[0].clone();
    let save = |text: &str| Action::Save {
        launch: launch.clone(),
        draft: Draft {
            images: vec![],
            revision: 0,
            text: text.into(),
        },
    };
    let answer = Action::Answer {
        launch: launch.clone(),
        ticket: pending.ticket,
        decision: Decision::ClaudeAllowOnce,
    };
    let incompatible = C::Live {
        surface: id,
        request: Box::new(Request {
            version: 99,
            action: answer.clone(),
        }),
    };
    let refusal = two.call(incompatible).unwrap_err().to_string();
    assert!(
        refusal.contains("version 99")
            && refusal.contains(&format!("expected {}", deck_protocol::live::VERSION)),
        "{refusal}"
    );
    one.live(id, save("first\n音")).unwrap();
    assert!(two.live(id, save("second")).is_err());
    drop((one, two, host));
    assert_eq!(super::offer_terminal_protocol(root, id).unwrap(), 2);

    // No approval fixture on the replacement host. Only the original
    // detached owner can supply the same launch, pending ticket and delta.
    let host = super::agent_host(root, root);
    let mut one = local(&host, root);
    let mut two = remote(&host);
    let delta = two
        .live(
            id,
            Action::Read {
                after: Some(initial),
            },
        )
        .unwrap();
    assert!(!delta.reset);
    assert_eq!(delta.entries.len(), 1);
    assert_eq!(delta.entries[0].event, Event::DraftChanged);
    viewer.refresh(&mut two, id).unwrap();
    let current = viewer.state().unwrap();
    assert_eq!(current.pending, [pending]);
    assert_eq!(current.draft.text, "first\n音");
    let duplicate = answer.clone();
    let (a, b) = std::thread::scope(|scope| {
        let first = std::thread::Builder::new()
            .name("decision".into())
            .spawn_scoped(scope, || one.live(id, duplicate))
            .unwrap();
        let second = two.live(id, answer.clone());
        (first.join().unwrap(), second)
    });
    assert_ne!(a.is_ok(), b.is_ok(), "{a:?} {b:?}");
    drop((one, two));
    let mut one = local(&host, root);
    viewer.refresh(&mut one, id).unwrap();
    assert_eq!(viewer.state().unwrap().pending, []);
    assert!(matches!(
        viewer.entries().last().unwrap().event,
        Event::Resolved {
            outcome: Outcome::Answered(Decision::ClaudeAllowOnce),
            ..
        }
    ));
    let transcript = root.join("claude/projects/test");
    fs::create_dir_all(&transcript).unwrap();
    fs::write(
        transcript.join(format!("{}.jsonl", launch.conversation)),
        "",
    )
    .unwrap();
    one.call(C::RestartSession { id, message: None }).unwrap();
    super::model_snapshot(&host, root, id);
    viewer.refresh(&mut one, id).unwrap();
    let fresh = &viewer.cursor().unwrap().launch;
    assert_ne!(fresh.generation, launch.generation);
    assert_eq!(fresh.conversation, launch.conversation);
    assert!(viewer.state().unwrap().interactive);
    assert_eq!(viewer.state().unwrap().pending, []);
    assert_eq!(viewer.state().unwrap().draft.text, "first\n音");
    assert!(one.live(id, answer).is_err());
    assert!(
        one.live(
            id,
            Action::Save {
                launch: launch.clone(),
                draft: Draft {
                    images: vec![],
                    revision: 1,
                    text: "wrong process".into()
                }
            }
        )
        .is_err()
    );
    assert_eq!(
        fs::read_to_string(root.join("host/test-decisions"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let mut edit = pictured(fresh, "written on the paired machine");
    edit.draft.revision = viewer.state().unwrap().draft.revision;
    let mut conflicting = edit.clone();
    conflicting.draft.text = "another draft".into();
    let mut paired = remote(&host);
    let receipt = paired.live(id, Action::Compose(Box::new(edit))).unwrap();
    assert!(
        one.live(id, Action::Compose(Box::new(conflicting)))
            .is_err()
    );
    viewer.refresh(&mut one, id).unwrap();
    assert_eq!(viewer.state().unwrap().draft, receipt.state.unwrap().draft);
    assert_eq!(viewer.state().unwrap().draft.images.len(), 1);
    assert_eq!(
        viewer.state().unwrap().draft.text,
        "written on the paired machine"
    );
    park_sessions(&host);
}

#[test]
fn history_imports_both_agents_and_survives_restart_without_native_files() {
    use deck_protocol::archive::{GENERAL, Query, Request};
    let root = TempDir::new().unwrap();
    let checkout = root.path().join("example");
    let claude = root.path().join("claude/projects/example");
    let codex = root.path().join("codex/sessions/2026/12/15");
    for dir in [&checkout, &claude, &codex] {
        fs::create_dir_all(dir).unwrap();
    }
    let id = uuid::Uuid::new_v4().to_string();
    let claude = claude.join(format!("{id}.jsonl"));
    let codex = codex.join(format!("rollout-2026-12-15T12-00-00-{id}.jsonl"));
    let user = serde_json::json!({"sessionId":id,"cwd":checkout,"type":"user",
        "message":{"role":"user","content":"Why does the oscillator clip?"}});
    let meta = serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":checkout}});
    let answer = serde_json::json!({"type":"response_item","payload":{"type":"message",
        "role":"assistant","content":[{"type":"output_text","text":"Reduce oscillator gain."}]}});
    let bash = serde_json::json!({"sessionId":id,"type":"assistant","message":{"role":"assistant",
        "content":[{"type":"tool_use","name":"Bash","input":{"command":"check levels"}}]}});
    let command = serde_json::json!({"type":"response_item","payload":{"type":"function_call",
        "name":"exec_command","arguments":"{\"cmd\":\"check levels\"}"}});
    fs::write(&claude, format!("{user}\n{bash}\n")).unwrap();
    fs::write(&codex, format!("{meta}\n{answer}\n{command}\n")).unwrap();
    let project = project();
    let search = |link: &mut Link, project| {
        let Reply::Search(page) = link
            .call(C::Archive(Request::Search(Query {
                text: "oscillator".into(),
                project,
                ..Query::default()
            })))
            .unwrap()
        else {
            panic!("missing search response")
        };
        page.rows
    };
    {
        let host = start_host(root.path());
        let mut link = local(&host, root.path());
        until(|| search(&mut link, Some(GENERAL.into())).len() == 2);
        register(&mut link, root.path(), &project);
        assert_eq!(search(&mut link, Some(project.id.clone())).len(), 2);
        assert_eq!(search(&mut link, Some(GENERAL.into())), []);
        assert_eq!(search(&mut link, Some("another project".into())), []);
        assert!(
            search(&mut link, None)
                .iter()
                .all(|row| row.available && row.imported)
        );
    }
    fs::remove_file(claude).unwrap();
    fs::remove_file(codex).unwrap();
    let host = start_host(root.path());
    let mut link = local(&host, root.path());
    let rows = search(&mut link, Some(project.id));
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert!(!row.available);
        let Reply::ArchiveRows(recent) = link
            .call(C::Archive(Request::Scrollback {
                key: row.key.clone(),
            }))
            .unwrap()
        else {
            panic!("missing scrollback")
        };
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[1].role, deck_protocol::archive::ACTIVITY);
        assert_eq!(recent[1].text, "Ran commands");
        let Reply::ArchiveRows(earlier) = link
            .call(C::Archive(Request::Earlier {
                key: row.key.clone(),
                before: recent[1].id,
            }))
            .unwrap()
        else {
            panic!("missing earlier messages")
        };
        assert_eq!(earlier, recent[..1]);
        let Reply::ArchiveRows(work) = link
            .call(C::Archive(Request::Activity {
                key: row.key.clone(),
                from: recent[1].id,
                backwards: false,
            }))
            .unwrap()
        else {
            panic!("missing archived command")
        };
        assert_eq!(work.len(), 1);
        assert!(work[0].text.contains("check levels"));
        let Reply::Conversation(page) = link
            .call(C::Archive(Request::Read {
                key: row.key,
                from: row.hit,
                backwards: false,
                tools: false,
            }))
            .unwrap()
        else {
            panic!("missing conversation")
        };
        assert_eq!(page.messages.len(), 1);
        assert!(page.messages[0].text.contains("oscillator"));
    }
}

#[test]
fn files_navigate_together_watch_the_directory_and_restore_it() {
    use deck_protocol::{
        ClientMessage, HostMessage, SurfaceKind,
        files::{FileCommand, Navigation},
    };
    let root = TempDir::new().unwrap();
    let folder = root.path().join("example");
    let child = folder.join("child");
    fs::create_dir_all(&child).unwrap();
    let host = start_host(root.path());
    let mut client = local(&host, root.path());
    let project = project();
    register(&mut client, root.path(), &project);
    let Reply::Opened(surface) = client
        .call(C::Open {
            project: project.id,
            kind: SurfaceKind::Files,
        })
        .unwrap()
    else {
        panic!("no Files tab")
    };
    let attach = || {
        let mut peer = super::connect(&host, root.path());
        peer.hello();
        peer.send(&ClientMessage::Attach { surface });
        peer
    };
    let mut first = attach();
    let mut second = attach();
    let wait = |peer: &mut super::Peer, path: &Path, name: Option<&str>| {
        let until = Instant::now() + TIMEOUT;
        while Instant::now() < until {
            if let HostMessage::Folder { listing, .. } = peer.receive() {
                assert_eq!(listing.error, None);
                if Path::new(&listing.path).canonicalize().unwrap() == path.canonicalize().unwrap()
                    && name.is_none_or(|name| listing.entries.iter().any(|e| e.name == name))
                {
                    return;
                }
            }
        }
        panic!("missing directory update");
    };
    wait(&mut first, &folder, Some("child"));
    wait(&mut second, &folder, Some("child"));
    for (navigation, target) in [
        (Navigation::To(child.display().to_string()), &child),
        (Navigation::Back, &folder),
        (Navigation::Forward, &child),
    ] {
        client
            .call(C::File(FileCommand::Navigate(surface, navigation)))
            .unwrap();
        wait(&mut first, target, None);
        wait(&mut second, target, None);
    }
    fs::write(child.join("added"), "watched").unwrap();
    wait(&mut first, &child, Some("added"));
    wait(&mut second, &child, Some("added"));
    let expected = format!("{}\nadded", dunce::canonicalize(&child).unwrap().display());
    assert_eq!(
        client.call(C::Screen(surface)).unwrap(),
        Reply::Text(expected.clone())
    );
    let mut inspector = super::connect(&host, root.path());
    inspector.hello();
    inspector.send(&ClientMessage::SurfaceScreen { surface });
    assert_eq!(
        inspector.receive(),
        HostMessage::Screen {
            surface,
            text: expected
        }
    );
    drop(inspector);
    drop((first, second, client, host));
    let host = start_host(root.path());
    let mut peer = super::connect(&host, root.path());
    assert!(
        peer.hello()
            .iter()
            .any(|info| info.id == surface && info.running)
    );
    peer.send(&ClientMessage::Attach { surface });
    wait(&mut peer, &child, Some("added"));
}

#[test]
fn unattended_downloads_allow_new_copies_but_never_replacement_or_deletion() {
    use deck_protocol::files::FileCommand as F;
    let state = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let downloads = dunce::canonicalize(home.path()).unwrap().join("Downloads");
    fs::create_dir(&downloads).unwrap();
    let host = super::start_host_at(state.path(), state.path(), Some(home.path()));
    let mut client = local(&host, state.path());
    let directory = downloads.display().to_string();
    let write = |folder: &Path, name: &str| {
        C::File(F::Write {
            directory: folder.display().to_string(),
            name: name.into(),
            size: 3,
        })
    };
    for invalid in [".env", "../escape", ".git", "credentials.json"] {
        assert!(client.call(write(&downloads, invalid)).is_err());
    }
    assert!(client.call(write(home.path(), "outside")).is_err());
    let name = "file.txt".to_owned();
    client.call(write(&downloads, &name)).unwrap();
    client.call(C::File(F::Append(b"abc".to_vec()))).unwrap();
    client.call(C::File(F::Finish)).unwrap();
    let file = downloads.join(&name);
    client
        .call(C::File(F::Read {
            path: file.display().to_string(),
            size: 3,
            preview: false,
        }))
        .unwrap();
    assert_eq!(
        client.call(C::File(F::Next)).unwrap(),
        Reply::Chunk(b"abc".to_vec())
    );
    assert!(client.call(write(&downloads, &name)).is_err());
    assert!(
        client
            .call(C::File(F::Rename {
                directory: directory.clone(),
                name: name.clone(),
                new_name: "renamed".into()
            }))
            .is_err()
    );
    assert!(client.call(C::File(F::Delete { directory, name })).is_err());
    assert_eq!(fs::read(file).unwrap(), b"abc");
    let export = |path| C::Export {
        project: deck_protocol::control::DOWNLOADS.into(),
        path,
        scope: vec![],
    };
    assert!(client.call(export(None)).is_err());
    assert!(client.call(export(Some("../private".into()))).is_err());
    let Reply::Manifest(mut copy) = client.call(export(Some("file.txt".into()))).unwrap() else {
        panic!("expected a file manifest");
    };
    copy.revision = Some("HEAD".into());
    assert!(client.call(C::Plan(copy.clone())).is_err());
    copy.revision = None;
    copy.changes[0].digest = None;
    assert!(client.call(C::Plan(copy)).is_err());
    #[cfg(unix)]
    {
        let link = downloads.join("escape");
        std::os::unix::fs::symlink(state.path(), &link).unwrap();
        assert!(client.call(write(&link, "outside")).is_err());
        fs::rename(&downloads, home.path().join("saved")).unwrap();
        std::os::unix::fs::symlink(state.path(), &downloads).unwrap();
        assert!(client.call(write(&downloads, "outside")).is_err());
    }
}

#[test]
fn desktop_drop_scopes_reads_and_standalone_markdown_assets() {
    use deck_protocol::files::FileCommand as F;
    let state = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let root = dunce::canonicalize(home.path()).unwrap();
    let docs = root.join("docs");
    fs::create_dir(&docs).unwrap();
    let file = docs.join("example.md");
    let second = root.join("other.txt");
    let outside = root.join("outside.png");
    for path in [&file, &second, &outside, &docs.join("inside.png")] {
        fs::write(path, "abc").unwrap();
    }
    let peer = TempDir::new().unwrap();
    pair(state.path(), &key(peer.path()));
    let host = super::start_host_at(state.path(), state.path(), Some(home.path()));
    let mut client = local(&host, state.path());
    let path = file.display().to_string();
    let identity = Identity::load_or_create_at(&peer.path().join("identity.key")).unwrap();
    let mut remote =
        Link::connect(host.address.parse().unwrap(), &key(state.path()), &identity).unwrap();
    let refused = remote
        .call(C::File(F::NativeSource(vec![path.clone()])))
        .unwrap_err();
    assert!(refused.to_string().contains("originate locally"));
    client
        .call(C::File(F::Read {
            path: outside.display().to_string(),
            size: 3,
            preview: true,
        }))
        .unwrap();
    for action in [F::NativeSource(vec![path.clone()]), F::Temporary] {
        assert!(client.call(C::File(action)).is_err());
    }
    client.call(C::File(F::Next)).unwrap();
    client
        .call(C::File(F::NativeSource(vec![
            path.clone(),
            second.display().to_string(),
        ])))
        .unwrap();
    let read = |file: &Path| {
        C::File(F::Read {
            path: file.display().to_string(),
            size: 3,
            preview: false,
        })
    };
    assert!(client.call(read(&outside)).is_err());
    for path in [&file, &second] {
        client.call(read(path)).unwrap();
        assert_eq!(
            client.call(C::File(F::Next)).unwrap(),
            Reply::Chunk(b"abc".to_vec())
        );
    }
    let mut viewer = local(&host, state.path());
    let Reply::Opened(surface) = viewer
        .call(C::File(F::Preview {
            directory: String::new(),
            path,
        }))
        .unwrap()
    else {
        panic!("expected standalone document")
    };
    assert!(
        matches!(viewer.call(C::File(F::Document { surface, known: None })).unwrap(),
        Reply::Document { text, .. } if text == "abc")
    );
    let asset = |path: &str| {
        C::File(F::Asset {
            surface,
            path: path.into(),
        })
    };
    assert_eq!(
        viewer.call(asset("inside.png")).unwrap(),
        Reply::Chunk(b"abc".to_vec())
    );
    assert!(viewer.call(asset("../outside.png")).is_err());
}

#[test]
fn temporary_drop_requires_explicit_completion_to_survive_disconnect() {
    use deck_protocol::files::FileCommand as F;
    let state = TempDir::new().unwrap();
    let host = start_host(state.path());
    for keep in [false, true] {
        let mut client = local(&host, state.path());
        let Reply::Text(directory) = client.call(C::File(F::Temporary)).unwrap() else {
            panic!("expected temporary folder")
        };
        let path = Path::new(&directory).join("file.txt");
        client
            .call(C::File(F::Write {
                directory: directory.clone(),
                name: "file.txt".into(),
                size: 3,
            }))
            .unwrap();
        client.call(C::File(F::Append(b"abc".to_vec()))).unwrap();
        client.call(C::File(F::Finish)).unwrap();
        if keep {
            client.call(C::File(F::KeepTemporary)).unwrap();
        }
        drop(client);
        if keep {
            assert_eq!(fs::read(&path).unwrap(), b"abc");
            fs::remove_file(path).unwrap();
            fs::remove_dir(directory).unwrap();
        } else {
            until(|| !Path::new(&directory).exists());
        }
    }
}

#[test]
fn files_can_paste_after_navigating_the_source_tab() {
    use deck_protocol::files::{FileCommand as F, Navigation};
    let state = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let music = dunce::canonicalize(home.path()).unwrap().join("Music");
    let source = music.join("Songs");
    let destination = music.join("Archive");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&destination).unwrap();
    let path = source.join("song.wav");
    fs::write(&path, b"abc").unwrap();
    let host = super::start_host_at(state.path(), state.path(), Some(home.path()));
    let mut client = local(&host, state.path());
    let Reply::Opened(surface) = client
        .call(C::File(F::Browse {
            path: music.display().to_string(),
            terminal: false,
        }))
        .unwrap()
    else {
        panic!("expected a Files tab");
    };
    for navigation in [
        Navigation::To(source.display().to_string()),
        Navigation::Back,
        Navigation::To(destination.display().to_string()),
    ] {
        client
            .call(C::File(F::Navigate(surface, navigation)))
            .unwrap();
    }
    let mut reader = local(&host, state.path());
    let bind = |directory: &Path| {
        C::File(F::CopySource {
            surface,
            directory: directory.display().to_string(),
        })
    };
    assert!(reader.call(bind(home.path())).is_err());
    reader.call(bind(&source)).unwrap();
    let read = |path: &Path| {
        C::File(F::Read {
            path: path.display().to_string(),
            size: 3,
            preview: false,
        })
    };
    let other = home.path().join("other.wav");
    fs::write(&other, b"xyz").unwrap();
    assert!(reader.call(read(&other)).is_err());
    assert!(
        reader
            .call(C::File(F::Delete {
                directory: source.display().to_string(),
                name: "song.wav".into(),
            }))
            .is_err()
    );
    client.call(C::File(F::FromFiles(surface))).unwrap();
    client
        .call(C::File(F::Write {
            directory: destination.display().to_string(),
            name: "song.wav".into(),
            size: 3,
        }))
        .unwrap();
    reader.call(read(&path)).unwrap();
    let Reply::Chunk(bytes) = reader.call(C::File(F::Next)).unwrap() else {
        panic!("expected file data");
    };
    client.call(C::File(F::Append(bytes))).unwrap();
    client.call(C::File(F::Finish)).unwrap();
    assert_eq!(fs::read(path).unwrap(), b"abc");
    assert_eq!(fs::read(destination.join("song.wav")).unwrap(), b"abc");
}

#[test]
fn simultaneous_replacements_of_the_same_original_publish_only_once() {
    use deck_protocol::files::FileCommand as F;
    let state = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let directory = dunce::canonicalize(home.path())
        .unwrap()
        .display()
        .to_string();
    let name = "song.wav".to_owned();
    fs::write(home.path().join(&name), b"old").unwrap();
    let host = super::start_host_at(state.path(), state.path(), Some(home.path()));
    let Reply::Opened(surface) = local(&host, state.path())
        .call(C::OpenGeneral(deck_protocol::SurfaceKind::Files))
        .unwrap()
    else {
        panic!("expected a Files tab");
    };
    let mut uploads = Vec::new();
    for byte in 0..8 {
        let mut writer = local(&host, state.path());
        for action in [
            F::FromFiles(surface),
            F::CheckTargets {
                directory: directory.clone(),
                names: vec![name.clone()],
            },
            F::Replace {
                directory: directory.clone(),
                name: name.clone(),
                size: 1,
            },
            F::Append(vec![byte]),
        ] {
            writer.call(C::File(action)).unwrap();
        }
        let (start, ready) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .name(format!("transfer-{byte}"))
            .spawn(move || {
                ready.recv_timeout(TIMEOUT).unwrap();
                writer.call(C::File(F::Finish))
            })
            .unwrap();
        uploads.push((start, worker, byte));
    }
    for (start, _, _) in &uploads {
        start.send(()).unwrap();
    }
    let mut winners = Vec::new();
    for (_, worker, byte) in uploads {
        match worker.join().unwrap() {
            Ok(reply) => {
                assert_eq!(reply, Reply::Done);
                winners.push(byte);
            }
            Err(error) => assert!(
                error.to_string().contains("Destination changed"),
                "{error:#}"
            ),
        }
    }
    assert_eq!(winners.len(), 1);
    assert_eq!(fs::read(home.path().join(name)).unwrap(), winners);
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 1);
}

#[test]
fn files_confirmation_is_bound_to_the_directory_file_and_connection() {
    use deck_protocol::files::FileCommand as F;
    let state = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let folder = dunce::canonicalize(home.path()).unwrap().join("Music");
    fs::create_dir(&folder).unwrap();
    let host = super::start_host_at(state.path(), state.path(), Some(home.path()));
    let mut client = local(&host, state.path());
    let directory = folder.display().to_string();
    let name = "song.wav".to_owned();
    let path = folder.join(&name);
    fs::write(&path, b"old").unwrap();
    let check = |target: &str| {
        C::File(F::CheckTargets {
            directory: target.into(),
            names: vec![name.clone()],
        })
    };
    let replace = || {
        C::File(F::Replace {
            directory: directory.clone(),
            name: name.clone(),
            size: 3,
        })
    };
    assert!(client.call(check(&directory)).is_err());
    let Reply::Opened(surface) = client
        .call(C::File(F::Browse {
            path: directory.clone(),
            terminal: false,
        }))
        .unwrap()
    else {
        panic!("expected a Files tab");
    };
    client.call(C::File(F::FromFiles(surface))).unwrap();
    assert!(client.call(check(home.path().to_str().unwrap())).is_err());
    assert!(client.call(replace()).is_err());
    assert!(
        client
            .call(C::File(F::CheckTargets {
                directory: directory.clone(),
                names: vec![name.clone(), ".env".into()],
            }))
            .is_err()
    );
    assert!(client.call(replace()).is_err());
    client.call(check(&directory)).unwrap();
    assert!(client.call(check(home.path().to_str().unwrap())).is_err());
    assert!(client.call(replace()).is_err());
    assert_eq!(
        client.call(check(&directory)).unwrap(),
        Reply::Conflicts(vec![name.clone()])
    );
    assert!(local(&host, state.path()).call(replace()).is_err());
    fs::write(&path, b"edited").unwrap();
    assert!(client.call(replace()).is_err());
    client.call(check(&directory)).unwrap();
    client.call(replace()).unwrap();
    client.call(C::File(F::Append(b"new".to_vec()))).unwrap();
    fs::write(&path, b"edited again").unwrap();
    assert!(client.call(C::File(F::Finish)).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"edited again");
    assert!(client.call(replace()).is_err());
    client.call(check(&directory)).unwrap();
    client.call(replace()).unwrap();
    client.call(C::File(F::Append(b"new".to_vec()))).unwrap();
    client.call(C::File(F::Finish)).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"new");
    client
        .call(C::File(F::Rename {
            directory: directory.clone(),
            name,
            new_name: "moved".into(),
        }))
        .unwrap();
    client
        .call(C::File(F::Delete {
            directory,
            name: "moved".into(),
        }))
        .unwrap();
    assert_eq!(fs::read_dir(folder).unwrap().count(), 0);
}

#[test]
fn cli_copy_pages_a_folder_and_publishes_only_verified_bytes() {
    use deck_protocol::files::{COPY_PAGE, FileCommand as F};
    let state = TempDir::new().unwrap();
    let base = state.path().join("example");
    fs::create_dir_all(base.join("in")).unwrap();
    for index in 0..=COPY_PAGE {
        fs::write(base.join(format!("in/{index}")), b"xyz").unwrap();
    }
    let host = start_host(state.path());
    let project = project();
    let mut source = local(&host, state.path());
    register(&mut source, state.path(), &project);
    source
        .call(C::File(F::CopyStart {
            project: project.clone(),
            source: Some("in".into()),
        }))
        .unwrap();
    let Reply::Copies {
        entries,
        more: true,
    } = source.call(C::File(F::CopyPage)).unwrap()
    else {
        panic!("missing first page")
    };
    assert_eq!(entries.len(), COPY_PAGE);
    let Reply::Copies {
        mut entries,
        more: false,
    } = source.call(C::File(F::CopyPage)).unwrap()
    else {
        panic!("missing last page")
    };
    assert_eq!(entries.len(), 1);
    let mut entry = entries.pop().unwrap();
    source.call(C::File(F::CopyRead(entry.clone()))).unwrap();
    assert_eq!(
        source.call(C::File(F::Next)).unwrap(),
        Reply::Chunk(b"xyz".to_vec())
    );
    let mut target = local(&host, state.path());
    target
        .call(C::File(F::CopyStart {
            project,
            source: None,
        }))
        .unwrap();
    entry.path = "out/file".into();
    let plan = C::File(F::CopyPlan(vec![entry.clone()]));
    let write = C::File(F::CopyWrite(entry));
    assert!(
        matches!(target.call(plan.clone()).unwrap(),Reply::Copies{entries,..} if entries.len()==1)
    );
    assert!(!base.join("out").exists());
    target.call(write.clone()).unwrap();
    target.call(C::File(F::Append(b"bad".to_vec()))).unwrap();
    assert!(target.call(C::File(F::Finish)).is_err());
    assert!(!base.join("out/file").exists());
    target.call(write.clone()).unwrap();
    target.call(C::File(F::Append(b"xyz".to_vec()))).unwrap();
    target.call(C::File(F::Finish)).unwrap();
    assert!(
        matches!(target.call(plan.clone()).unwrap(),Reply::Copies{entries,..} if entries.is_empty())
    );
    fs::write(base.join("out/file"), b"new").unwrap();
    assert!(target.call(plan).is_err());
    assert!(target.call(write).is_err());
    assert_eq!(fs::read(base.join("out/file")).unwrap(), b"new");
}

#[test]
fn streamed_copy_rejects_escape_conflicts_and_partial_delivery() {
    use deck_protocol::files::{CHUNK, FileCommand as F};
    let root = TempDir::new().unwrap();
    let folder = root.path().join("example");
    fs::create_dir(&folder).unwrap();
    let host = start_host(root.path());
    let mut client = local(&host, root.path());
    register(&mut client, root.path(), &project());
    let directory = dunce::canonicalize(&folder).unwrap().display().to_string();
    let write = |name: &str| {
        C::File(F::Write {
            directory: directory.clone(),
            name: name.into(),
            size: CHUNK as u64 + 1,
        })
    };
    for name in ["../escape", ".env", "a/b", "X:note", ".git", ".."] {
        assert!(client.call(write(name)).is_err());
    }
    let outside = root.path().join("outside");
    fs::write(&outside, b"secret").unwrap();
    assert!(
        client
            .call(C::File(F::Delete {
                directory: root.path().display().to_string(),
                name: "outside".into()
            }))
            .is_err()
    );
    assert!(outside.exists());
    client.call(write("file")).unwrap();
    client.call(C::File(F::Append(vec![1; CHUNK]))).unwrap();
    assert!(client.call(C::File(F::Finish)).is_err());
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    client.call(write("file")).unwrap();
    let temporary = fs::read_dir(&folder)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    client.call(C::File(F::Append(vec![1; CHUNK]))).unwrap();
    client.call(C::File(F::Append(vec![2]))).unwrap();
    fs::rename(&temporary, folder.join("moved")).unwrap();
    fs::write(&temporary, b"unrelated").unwrap();
    assert!(client.call(C::File(F::Finish)).is_err());
    assert_eq!(fs::read(&temporary).unwrap(), b"unrelated");
    fs::remove_file(temporary).unwrap();
    fs::remove_file(folder.join("moved")).unwrap();
    client.call(write("file")).unwrap();
    client.call(C::File(F::Append(vec![1; CHUNK]))).unwrap();
    client.call(C::File(F::Append(vec![2]))).unwrap();
    client.call(C::File(F::Finish)).unwrap();
    assert!(client.call(write("file")).is_err());
    client
        .call(C::File(F::Read {
            path: Path::new(&directory).join("file").display().to_string(),
            size: CHUNK as u64 + 1,
            preview: false,
        }))
        .unwrap();
    assert_eq!(
        client.call(C::File(F::Next)).unwrap(),
        Reply::Chunk(vec![1; CHUNK])
    );
    assert_eq!(
        client.call(C::File(F::Next)).unwrap(),
        Reply::Chunk(vec![2])
    );
    client
        .call(C::File(F::Rename {
            directory: directory.clone(),
            name: "file".into(),
            new_name: "other".into(),
        }))
        .unwrap();
    client
        .call(C::File(F::Delete {
            directory,
            name: "other".into(),
        }))
        .unwrap();
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
}

#[test]
fn upload_cannot_publish_after_a_project_moves() {
    use deck_protocol::files::FileCommand as F;
    let root = TempDir::new().unwrap();
    let original = root.path().join("example");
    let replacement = root.path().join("new");
    fs::create_dir(&original).unwrap();
    fs::create_dir(&replacement).unwrap();
    let host = start_host(root.path());
    let mut client = local(&host, root.path());
    let project = project();
    register(&mut client, root.path(), &project);
    client
        .call(C::File(F::Write {
            directory: dunce::canonicalize(&original)
                .unwrap()
                .display()
                .to_string(),
            name: "file".into(),
            size: 0,
        }))
        .unwrap();
    local(&host, root.path())
        .call(C::Register {
            project,
            path: Some(replacement.display().to_string()),
            clone: false,
        })
        .unwrap();
    assert!(client.call(C::File(F::Finish)).is_err());
    assert_eq!(fs::read_dir(&original).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&replacement).unwrap().count(), 0);
}

#[test]
fn editor_opens_at_a_location_and_consumes_the_wheel() {
    use deck_protocol::{ClientMessage, control::Reply, files::FileCommand};
    let root = TempDir::new().unwrap();
    let name = root.path().join("file with space.txt");
    use std::fmt::Write as _;
    let mut lines = String::new();
    for n in 1..=220 {
        writeln!(lines, "line {n:03}").unwrap();
    }
    fs::write(&name, lines).unwrap();
    let host = start_host(root.path());
    let mut client = local(&host, root.path());
    let Reply::Opened(surface) = client
        .call(C::File(FileCommand::Edit {
            path: name.display().to_string(),
            line: 185,
            column: 3,
        }))
        .unwrap()
    else {
        panic!("no editor")
    };
    let mut peer = super::connect(&host, root.path());
    peer.hello();
    peer.send(&ClientMessage::Attach { surface });
    super::wait_for_text(&mut peer, surface, "line 185");
    peer.send(&ClientMessage::Wheel {
        surface,
        lines: 90,
        row: 3,
        column: 3,
    });
    super::wait_for_text(&mut peer, surface, "line 100");
    peer.send(&ClientMessage::EditorScroll { surface, top: 4 });
    super::wait_for_text(&mut peer, surface, "line 004");
    super::type_keys(&mut peer, surface, "gg0iUNSAVED\x1b");
    super::wait_for_text(&mut peer, surface, "UNSAVED");
    let file = root.path().join(format!("host/output/{}.txt", surface.0));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !fs::read_to_string(&file).is_ok_and(|text| text.contains("UNSAVED")) {
        assert!(
            std::time::Instant::now() < deadline,
            "missing editor checkpoint"
        );
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    let response = client
        .call(C::File(FileCommand::Edit {
            path: name.display().to_string(),
            line: 1,
            column: 1,
        }))
        .unwrap();
    assert_eq!(response, Reply::Opened(surface));
    super::type_keys(&mut peer, surface, "0iCHECK\x1b");
    super::wait_for_text(&mut peer, surface, "CHECKUNSAVED");
}

#[cfg(unix)]
#[test]
fn wheel_reaches_a_mouse_tracking_program() {
    use deck_protocol::{ClientMessage, HostMessage, SurfaceKind};
    let root = TempDir::new().unwrap();
    let host = start_host(root.path());
    let mut peer = super::connect(&host, root.path());
    peer.hello();
    peer.send(&ClientMessage::Open{kind:SurfaceKind::Terminal{program:Some("/bin/sh".into()),arguments:vec!["-c".into(),
        "stty raw -echo; printf '\\033[?1049h\\033[?1000h\\033[?1006hready'; dd bs=1 count=10 2>/dev/null | od -An -tx1 | tr -d ' '; sleep 10".into()]},directory:Some(root.path().display().to_string())});
    let HostMessage::Opened { surface } = peer.receive() else {
        panic!("no terminal")
    };
    let surface = surface.id;
    peer.send(&ClientMessage::Attach { surface });
    super::wait_for_text(&mut peer, surface, "ready");
    peer.send(&ClientMessage::Wheel {
        surface,
        lines: 3,
        row: 3,
        column: 3,
    });
    super::wait_for_text(&mut peer, surface, "1b5b3c36343b343b344d");
}

pub(super) fn local(host: &Host, root: &Path) -> Link {
    let identity =
        Identity::load_or_create_at(&root.join("identity.key")).expect("workbench test fixture");
    Link::connect(
        host.address.parse().expect("workbench test fixture"),
        &key(root),
        &identity,
    )
    .expect("workbench test fixture")
}
fn pair(root: &Path, peer: &str) {
    fs::create_dir_all(root.join("host")).expect("workbench test fixture");
    fs::write(
        root.join("host/peers.json"),
        serde_json::to_vec(&serde_json::json!([{"key":peer,"machine":"peer"}]))
            .expect("workbench test fixture"),
    )
    .expect("workbench test fixture");
}
fn until(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < TIMEOUT, "expected change before timeout");
        std::thread::sleep(Duration::from_millis(50));
    }
}
fn inbox(link: &mut Link, unread: bool) -> Vec<Message> {
    let Reply::Messages(items) = link
        .call(C::Inbox {
            session: None,
            unread,
            all: false,
            after: None,
        })
        .expect("workbench test fixture")
    else {
        panic!("expected messages")
    };
    items
}
#[test]
fn a_background_link_cannot_displace_a_pending_pairing_code() {
    let root = TempDir::new().expect("host state");
    let other = TempDir::new().expect("peer state");
    let host = start_host(root.path());
    let path = other.path().join("identity.key");
    let identity = Identity::load_or_create_at(&path).expect("peer identity");
    let deck_protocol::HostMessage::PairingRequired { code } =
        super::connect_as(&host, &path).say_hello(deck_protocol::PROTOCOL_VERSION)
    else {
        panic!("expected an interactive pairing request");
    };
    let address = host.address.parse().expect("loopback address");
    assert!(Link::connect(address, &key(root.path()), &identity).is_err());
    let mut owner = super::connect(&host, root.path());
    owner.hello();
    owner.send(&deck_protocol::ClientMessage::ListPairings);
    let deck_protocol::HostMessage::Pairings { requests, .. } = owner.receive() else {
        panic!("expected the list of pairing requests");
    };
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].code, code);
}

#[test]
fn diagnostics_include_host_startup_warnings() {
    let state = TempDir::new().unwrap();
    fs::create_dir_all(state.path().join("host/host.pid")).unwrap();
    let host = start_host(state.path());
    let request = deck_protocol::diagnostics::Request::Log {
        host: true,
        previous: false,
    };
    let reply = local(&host, state.path())
        .call(C::Diagnostics(request))
        .unwrap();
    assert!(
        matches!(reply, Reply::Text(text) if text.contains("could not record the host's process id"))
    );
}

#[test]
fn one_connection_catches_up_in_both_directions_and_does_not_replay_after_restart() {
    let left = TempDir::new().expect("workbench test fixture");
    let right = TempDir::new().expect("workbench test fixture");
    let a = key(left.path());
    let b = key(right.path());
    pair(left.path(), &b);
    pair(right.path(), &a);
    let first = start_host(left.path());
    let mut one = local(&first, left.path());
    one.call(C::Subscribe {
        session: None,
        room: "#global".into(),
        enabled: true,
    })
    .expect("workbench test fixture");
    one.call(C::Send {
        session: None,
        to: format!("{b}/owner"),
        text: "offline".into(),
    })
    .expect("workbench test fixture");
    let second = start_host(right.path());
    let mut two = local(&second, right.path());
    two.call(C::Send {
        session: None,
        to: "#global".into(),
        text: "hello".into(),
    })
    .expect("workbench test fixture");
    // Only one side can initiate, like a host behind a firewall.
    two.call(C::Bind {
        key: a.clone(),
        address: first.address.parse().expect("workbench test fixture"),
    })
    .expect("workbench test fixture");
    until(|| inbox(&mut two, true).len() == 1 && inbox(&mut one, true).len() == 1);
    let unread = inbox(&mut two, true);
    assert_eq!(unread[0].text, "offline");
    two.call(C::Acknowledge {
        session: None,
        ids: vec![unread[0].id()],
    })
    .expect("workbench test fixture");
    let identity = Identity::load_or_create_at(&right.path().join("identity.key"))
        .expect("workbench test fixture");
    let mut remote = Link::connect(
        first.address.parse().expect("workbench test fixture"),
        &a,
        &identity,
    )
    .expect("workbench test fixture");
    let id = "1797571893298029000-host-7";
    fs::write(
        left.path().join(format!("crashes/{id}.txt")),
        "test\ntime\nStack\ntrace",
    )
    .unwrap();
    let diagnostic = |id: &str| {
        C::Diagnostics(deck_protocol::diagnostics::Request::Report {
            id: id.into(),
            stack: true,
        })
    };
    assert!(matches!(remote.call(diagnostic(id)).unwrap(), Reply::Text(text) if text == "trace"));
    assert!(remote.call(diagnostic("../identity.key")).is_err());
    assert!(
        remote
            .call(C::SetSource(left.path().display().to_string()))
            .is_err()
    );
    assert!(
        remote
            .call(C::Send {
                session: None,
                to: "#global".into(),
                text: "impersonation".into()
            })
            .is_err()
    );
    drop(two);
    drop(second);
    let restored = start_host(right.path());
    let mut two = local(&restored, right.path());
    one.call(C::Send {
        session: None,
        to: "#global".into(),
        text: format!("again @{b}/owner"),
    })
    .expect("workbench test fixture");
    until(|| inbox(&mut two, false).len() >= 3);
    assert_eq!(inbox(&mut two, false).len(), 3);
    assert_eq!(inbox(&mut two, true).len(), 1);
    assert_eq!(inbox(&mut two, true)[0].sequence, 2);
}

fn project() -> Project {
    Project {
        id: uuid::Uuid::new_v4().to_string(),
        worktree: uuid::Uuid::new_v4().to_string(),
        name: "example".into(),
        remote: None,
    }
}
fn register(link: &mut Link, source: &Path, project: &Project) {
    link.call(C::SetSource(source.display().to_string()))
        .expect("workbench test fixture");
    let Reply::Checkout(item) = link
        .call(C::Register {
            project: project.clone(),
            path: None,
            clone: false,
        })
        .expect("workbench test fixture")
    else {
        panic!("expected checkout")
    };
    assert_eq!(item.project.id, project.id);
    assert_eq!(
        Path::new(&item.path)
            .canonicalize()
            .expect("workbench test fixture"),
        source
            .join("example")
            .canonicalize()
            .expect("workbench test fixture")
    );
}

#[cfg(feature = "test-support")]
fn check_fork_title(
    link: &mut Link,
    surface: deck_protocol::SurfaceId,
    expected: &str,
    inspect: impl FnOnce(&mut Link, deck_protocol::SurfaceId),
) {
    let source = TempDir::new().expect("temporary source directory");
    let destination = project();
    fs::create_dir(source.path().join("example")).expect("fork destination");
    register(link, source.path(), &destination);
    let Reply::Opened(fork) = link
        .call(C::Archive(deck_protocol::archive::Request::ForkInto {
            surface,
            project: destination.id.clone(),
        }))
        .expect("fork into another checkout")
    else {
        panic!("expected a fork in the destination checkout")
    };
    let directory = link.directory().expect("read the fork's title");
    let session = directory
        .local
        .sessions
        .iter()
        .find(|s| s.id == fork)
        .expect("new tab in the directory");
    assert_eq!(session.project.as_ref(), Some(&destination.id));
    assert_eq!(session.title, expected);
    inspect(link, fork);
    link.call(C::Close(fork)).expect("close the checkout fork");
}

#[test]
fn worktree_delivery_between_paired_hosts_advances_only_the_task() {
    use deck_protocol::worktree::Request;
    let one = TempDir::new().unwrap();
    let two = TempDir::new().unwrap();
    let project = project();
    let source = one.path().join("example");
    let destination = two.path().join("example");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    pair(one.path(), &key(two.path()));
    pair(two.path(), &key(one.path()));
    let first = start_host(one.path());
    let second = start_host(two.path());
    let mut sender = local(&first, one.path());
    let mut receiver = local(&second, two.path());
    register(&mut sender, one.path(), &project);
    register(&mut receiver, two.path(), &project);
    let git = |link: &mut Link, id: &str, args: &[&str]| {
        let Reply::Job(job) = link
            .call(C::Run {
                service: false,
                project: id.into(),
                arguments: [
                    "git",
                    "-c",
                    "user.name=Example",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ]
                .into_iter()
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect(),
                seconds: 15,
                origin: None,
                description: None,
            })
            .unwrap()
        else {
            panic!("expected job")
        };
        until(|| {
            let Reply::Log { job, bytes, .. } = link
                .call(C::Log {
                    job: job.id.clone(),
                    offset: 0,
                })
                .unwrap()
            else {
                panic!("expected job output")
            };
            if job.state == "running" {
                return false;
            }
            assert_eq!(
                job.state,
                "succeeded",
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            true
        });
    };
    git(&mut sender, &project.id, &["init", "-b", "main"]);
    fs::write(source.join("file"), "base").unwrap();
    fs::write(source.join(".gitignore"), ".env.local\nsecret.key\n").unwrap();
    git(&mut sender, &project.id, &["add", "file", ".gitignore"]);
    git(&mut sender, &project.id, &["commit", "-m", "base"]);
    git(
        &mut receiver,
        &project.id,
        &["clone", "--local", source.to_str().unwrap(), "."],
    );
    let mut peer = Link::connect(
        second.address.parse().unwrap(),
        &key(two.path()),
        &Identity::load_or_create_at(&one.path().join("identity.key")).unwrap(),
    )
    .unwrap();
    // The receiver uses its own primary's rules and values, even when
    // neither project's .deck file is part of the commit.
    for (root, name, value) in [
        (&source, ".env.local", "sender"),
        (&destination, "secret.key", "receiver"),
    ] {
        fs::write(
            root.join(".deck"),
            format!("version=1\n[worktree]\ncopy=['{name}']\n"),
        )
        .unwrap();
        fs::write(root.join(name), value).unwrap();
    }
    let task = sender.create_worktree(&project.id, "tone".into()).unwrap();
    let path = Path::new(&task.path);
    assert_eq!(fs::read(path.join(".env.local")).unwrap(), b"sender");
    fs::write(path.join(".env.local"), "custom").unwrap();
    assert_eq!(fs::read(source.join(".env.local")).unwrap(), b"sender");
    assert!(sender.worktree(&project.id, Request::Provision).is_err());
    sender
        .worktree(&task.project.id, Request::Provision)
        .unwrap();
    assert_eq!(fs::read(path.join(".env.local")).unwrap(), b"custom");
    fs::remove_file(path.join(".env.local")).unwrap();
    sender
        .worktree(&task.project.id, Request::Provision)
        .unwrap();
    assert_eq!(fs::read(path.join(".env.local")).unwrap(), b"sender");
    // A task can change its own config and local values, but cannot
    // redirect the source of files for a new fork.
    fs::write(
        path.join(".deck"),
        "version=1\n[worktree]\ncopy=['secret.key']",
    )
    .unwrap();
    fs::write(path.join(".env.local"), "custom").unwrap();
    let child = sender
        .create_worktree(&task.project.id, "nested".into())
        .unwrap();
    assert_eq!(
        fs::read(Path::new(&child.path).join(".env.local")).unwrap(),
        b"sender"
    );
    fs::remove_file(path.join(".deck")).unwrap();
    for (content, exists) in [("one", false), ("two", true)] {
        fs::write(path.join("file"), content).unwrap();
        git(&mut sender, &task.project.id, &["commit", "-am", content]);
        let copy = sender
            .send_worktree(&mut peer, &project.id, &task.project, exists)
            .unwrap();
        assert_eq!(copy.project, task.project);
        let remote = Path::new(&copy.path);
        assert!(peer.worktree(&copy.project.id, Request::Provision).is_err());
        assert!(!remote.join(".env.local").exists());
        assert_eq!(
            fs::read_to_string(remote.join("secret.key")).unwrap(),
            if exists { "custom" } else { "receiver" }
        );
        fs::write(remote.join("secret.key"), "custom").unwrap();
        assert_eq!(
            fs::read_to_string(Path::new(&copy.path).join("file")).unwrap(),
            content
        );
        assert_eq!(
            fs::read_to_string(destination.join("file")).unwrap(),
            "base"
        );
    }
    // After a rebase the pack holds everything new on main as well, which
    // can be more than one message carries. Random bytes do not compress.
    let mut state = 1_u64;
    let large: Vec<u8> = std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    })
    .take((33 << 20) / 8)
    .flatten()
    .collect();
    fs::write(path.join("large"), &large).unwrap();
    git(&mut sender, &task.project.id, &["add", "large"]);
    git(&mut sender, &task.project.id, &["commit", "-m", "large"]);
    let copy = sender
        .send_worktree(&mut peer, &project.id, &task.project, true)
        .unwrap();
    assert!(fs::read(Path::new(&copy.path).join("large")).unwrap() == large);
    // A sync of more than one batch, and a file larger than one.
    let copied = Path::new(&copy.path).join("large");
    let mut sync = |expected: &[&str]| {
        let id = &task.project.id;
        let Reply::Manifest(changes) = sender
            .call(C::Export {
                project: id.clone(),
                path: None,
                scope: vec![],
            })
            .unwrap()
        else {
            panic!("expected changes")
        };
        let Reply::Manifest(plan) = peer.call(C::Plan(changes)).unwrap() else {
            panic!("expected a plan")
        };
        let names: Vec<_> = plan.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(names, expected);
        sender.send_changes(&mut peer, &plan).unwrap();
    };
    fs::write(path.join("file"), "synced").unwrap();
    fs::write(path.join("large"), &large[8..]).unwrap();
    fs::write(path.join("small"), "added").unwrap();
    sync(&["file", "large", "small"]);
    assert!(fs::read(&copied).unwrap() == large[8..]);
    assert_eq!(fs::read(copied.with_file_name("file")).unwrap(), b"synced");
    assert_eq!(fs::read(copied.with_file_name("small")).unwrap(), b"added");
    // Reverted here, so the counterpart asks for the committed bytes.
    fs::write(path.join("large"), &large).unwrap();
    sync(&["large"]);
    assert!(fs::read(&copied).unwrap() == large);
    // Without the last chunk nothing is imported.
    peer.worktree(&project.id, Request::PackAppend(vec![0; 8]))
        .unwrap();
    let import = Request::PackImport {
        head: "0".repeat(40),
        bytes: 9,
    };
    let error = peer.worktree(&project.id, import).unwrap_err();
    assert!(error.to_string().contains("received 8 of 9"), "{error:#}");
    check_worktree_preparation(&mut sender, &project.id);
}

fn check_worktree_preparation(sender: &mut Link, primary: &str) {
    use deck_protocol::worktree::Request;
    let Reply::Job(job) = sender
        .worktree(
            primary,
            Request::Prepare {
                arguments: vec![
                    "git".into(),
                    "archive".into(),
                    "--format=tar".into(),
                    "--output=build.bin".into(),
                    // The build must see the provisioned input at launch.
                    "--add-file=.env.local".into(),
                    "HEAD".into(),
                ],
                seconds: 15,
            },
        )
        .expect("start preparation")
    else {
        panic!("expected preparation job")
    };
    until(|| {
        let Reply::Log { job, bytes, .. } = sender
            .call(C::Log {
                job: job.id.clone(),
                offset: 0,
            })
            .expect("read job")
        else {
            panic!("expected job log")
        };
        if job.state == "running" {
            return false;
        }
        assert_eq!(
            job.state,
            "succeeded",
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        true
    });
    let Reply::Worktrees(spares) = sender
        .worktree(primary, Request::Archived)
        .expect("list spares")
    else {
        panic!("missing archive")
    };
    assert_eq!(spares.len(), 1);
    assert!(
        sender
            .worktree(
                primary,
                Request::Prepare {
                    arguments: vec!["git".into(), "status".into()],
                    seconds: 15
                }
            )
            .is_err()
    );
    let root = Path::new(&spares[0].path);
    assert_eq!(
        fs::read(root.join(".env.local")).expect("provisioned spare"),
        b"sender"
    );
    fs::write(root.join(".git/info/exclude"), "build.bin\n").expect("ignore output");
    let output = fs::read(root.join("build.bin")).expect("build output");
    assert!(output.len() >= 512, "expected at least one tar block");
    let claim = || Request::Claim {
        name: "warm".into(),
    };
    fs::write(root.join("file"), "dirty").expect("dirty spare");
    assert!(sender.worktree(primary, claim()).is_err());
    fs::write(root.join("file"), "base").expect("restore tracked file");
    let Reply::Checkout(item) = sender.worktree(primary, claim()).expect("claim spare") else {
        panic!("expected assigned spare")
    };
    assert_eq!(item.path, spares[0].path);
    assert_eq!(item.project.name, "example/warm");
    assert_eq!(
        fs::read(root.join("build.bin")).expect("read artifact"),
        output
    );
    assert_eq!(
        fs::read_to_string(root.join(".git/HEAD"))
            .expect("read assigned branch")
            .trim(),
        "ref: refs/heads/deck/warm"
    );
    sender
        .worktree(&item.project.id, Request::Archive)
        .expect("archive task");
    assert!(sender.worktree(primary, Request::RetireSpare).is_err());
    assert!(
        sender
            .worktree(
                primary,
                Request::Claim {
                    name: "second".into()
                }
            )
            .is_err()
    );
}

#[test]
fn a_terminal_uses_the_hosts_project_registration() {
    let root = TempDir::new().expect("host state");
    let repo = root.path().join("example");
    fs::create_dir(&repo).expect("project folder");
    let host = start_host(root.path());
    let project = project();
    let mut client = local(&host, root.path());
    register(&mut client, root.path(), &project);
    fs::remove_file(root.path().join("host/projects.json")).expect("remove on-disk copy");
    fs::write(repo.join(".deck"), "version=1\n[ports]\nweb=3157\n").unwrap();
    let (program, arguments) = if cfg!(windows) {
        (
            "cmd.exe",
            vec![
                "/d",
                "/k",
                "set DECK_PROJECT & set DECK_PORT_WEB & set UV_CACHE_DIR",
            ],
        )
    } else {
        (
            "sh",
            vec![
                "-c",
                "echo $DECK_PROJECT; echo $DECK_PORT_WEB; echo $UV_CACHE_DIR; exec sleep 10",
            ],
        )
    };
    let kind = deck_protocol::SurfaceKind::Terminal {
        program: Some(program.to_owned()),
        arguments: arguments.into_iter().map(str::to_owned).collect(),
    };
    let Reply::Opened(id) = client
        .call(C::Open {
            project: project.id.clone(),
            kind,
        })
        .expect("terminal")
    else {
        panic!("expected a terminal");
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let Reply::Text(screen) = client.call(C::Screen(id)).expect("screen") else {
            panic!("expected screen text");
        };
        // A long path wraps.
        let text = screen.replace(['\r', '\n'], "");
        if text.contains(&project.id) && text.contains("3157") && text.contains("uv-cache") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "project missing from terminal: {screen}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    client.call(C::Close(id)).expect("close terminal");
    let ignore = repo.join(".agent-data/.gitignore");
    assert_eq!(fs::read_to_string(ignore).unwrap(), "*\n");
}

#[test]
fn output_is_shared_per_checkout_and_closing_it_allows_reopening() {
    use deck_protocol::SurfaceKind;
    let folder = TempDir::new().unwrap();
    fs::create_dir_all(folder.path().join("example")).unwrap();
    let host = start_host(folder.path());
    let mut client = local(&host, folder.path());
    let original = project();
    register(&mut client, folder.path(), &original);
    let open = C::Open {
        project: original.id.clone(),
        kind: SurfaceKind::Output,
    };
    let Reply::Opened(id) = client.call(open.clone()).unwrap() else {
        panic!("expected output")
    };
    assert_eq!(
        local(&host, folder.path()).call(open.clone()).unwrap(),
        Reply::Opened(id)
    );
    let moved = folder.path().join("moved");
    fs::create_dir(&moved).unwrap();
    client
        .call(C::Register {
            project: original,
            path: Some(moved.display().to_string()),
            clone: false,
        })
        .unwrap();
    assert_eq!(client.call(open.clone()).unwrap(), Reply::Opened(id));

    let other = Project {
        name: "other".into(),
        ..project()
    };
    client
        .call(C::Register {
            project: other.clone(),
            path: Some(folder.path().join("example").display().to_string()),
            clone: false,
        })
        .unwrap();
    let second = C::Open {
        project: other.id,
        kind: SurfaceKind::Output,
    };
    assert!(matches!(client.call(second).unwrap(), Reply::Opened(new) if new != id));
    client.call(C::Close(id)).unwrap();
    assert!(matches!(client.call(open).unwrap(),Reply::Opened(new) if new!=id));
}

#[test]
fn markdown_reuses_the_tab_revalidates_assets_and_tracks_revisions() {
    use deck_protocol::{SurfaceKind, files::FileCommand as F};
    let folder = TempDir::new().unwrap();
    let checkout = folder.path().join("example");
    fs::create_dir_all(checkout.join("docs")).unwrap();
    let file = checkout.join("docs/index.md");
    fs::write(&file, "# Saved").unwrap();
    fs::write(checkout.join("a b.png"), b"image").unwrap();
    fs::write(folder.path().join("outside.png"), b"outside").unwrap();
    let host = start_host(folder.path());
    let mut client = local(&host, folder.path());
    let project = project();
    register(&mut client, folder.path(), &project);
    let counterpart = |worktree: &str, path: &str| {
        C::File(F::Counterparts {
            project: project.id.clone(),
            worktree: worktree.into(),
            paths: vec![path.into()],
        })
    };
    let expected = dunce::canonicalize(&file).unwrap().display().to_string();
    assert_eq!(
        client
            .call(counterpart(&project.worktree, "docs/index.md"))
            .unwrap(),
        Reply::Counterparts(vec![expected])
    );
    for command in [
        counterpart("other", "docs/index.md"),
        counterpart(&project.worktree, "missing.md"),
    ] {
        assert_eq!(client.call(command).unwrap(), Reply::Counterparts(vec![]));
    }
    assert!(
        client
            .call(counterpart(&project.worktree, "../outside.png"))
            .is_err()
    );
    let open = C::Open {
        project: project.id,
        kind: SurfaceKind::Markdown {
            path: "docs/index.md".into(),
        },
    };
    let Reply::Opened(surface) = client.call(open.clone()).unwrap() else {
        panic!("expected preview")
    };
    assert_eq!(
        local(&host, folder.path()).call(open).unwrap(),
        Reply::Opened(surface)
    );
    let Reply::Document {
        revision,
        text,
        modified,
    } = client
        .call(C::File(F::Document {
            surface,
            known: None,
        }))
        .unwrap()
    else {
        panic!("expected document")
    };
    assert_eq!(text, "# Saved");
    assert!(!modified);
    let check = C::File(F::Document {
        surface,
        known: Some(revision),
    });
    assert_eq!(client.call(check.clone()).unwrap(), Reply::Done);
    let asset = |path: &str| {
        C::File(F::Asset {
            surface,
            path: path.into(),
        })
    };
    assert_eq!(
        client.call(asset("../a%20b.png")).unwrap(),
        Reply::Chunk(b"image".to_vec())
    );
    assert!(client.call(asset("../../outside.png")).is_err());
    drop(client);
    drop(host);
    fs::write(&file, "# Changed").unwrap();
    let host = start_host(folder.path());
    let mut client = local(&host, folder.path());
    assert!(matches!(client.call(check).unwrap(),Reply::Document{text,..} if text=="# Changed"));
    client.call(C::Close(surface)).unwrap();
    assert!(client.call(asset("../a%20b.png")).is_err());
}

#[test]
fn subagent_views_open_once_validate_their_fields_and_are_not_agents() {
    use deck_protocol::{SurfaceIcon, SurfaceKind};
    let state = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let host = super::start_host_at(state.path(), state.path(), Some(home.path()));
    let mut client = local(&host, state.path());
    let kind = |parent: &str, agent: &str, title: &str| SurfaceKind::Subagent {
        parent: parent.into(),
        agent: agent.into(),
        title: title.into(),
    };
    let parent = "claude:11111111-2222-4333-8444-555555555555";
    let open = C::OpenGeneral(kind(parent, "a1b2", "Review parser"));
    let Reply::Opened(surface) = client.call(open.clone()).unwrap() else {
        panic!("expected a sub-agent tab")
    };
    assert_eq!(client.call(open).unwrap(), Reply::Opened(surface));
    // The title may have changed since; it is still the same sub-agent.
    let retitled = C::OpenGeneral(kind(parent, "a1b2", "Review the parser"));
    assert_eq!(client.call(retitled).unwrap(), Reply::Opened(surface));
    for invalid in [
        kind("claude:not-a-conversation", "a1b2", ""),
        kind("shell:11111111-2222-4333-8444-555555555555", "a1b2", ""),
        kind(parent, "../a1b2", ""),
        kind(parent, "", ""),
        kind(parent, "a1b2", "two\nlines"),
    ] {
        assert!(client.call(C::OpenGeneral(invalid)).is_err());
    }
    // An agent icon would make chat, forking, restarting and closing treat
    // the view as a live session.
    let Reply::Machine(machine) = client.call(C::Machine).unwrap() else {
        panic!("expected the machine")
    };
    let session = machine
        .sessions
        .iter()
        .find(|session| session.id == surface)
        .expect("the sub-agent tab is listed");
    assert_eq!(
        (session.icon, session.title.as_str()),
        (SurfaceIcon::Subagent, "Review parser")
    );
    assert_ne!(session.state, "online");
}

#[test]
fn opening_a_checkout_discovers_its_kit_and_refreshes_changed_inputs() {
    use deck_protocol::actions::Request;
    let root = TempDir::new().expect("temporary project");
    let folder = root.path().join("example");
    fs::create_dir(&folder).expect("checkout");
    let config = r#"version=1
[select.kit]
prefer_latest=true
discover=['git','-c','deck.kits=[{"value":"old","label":"SDK 14.9"},{"value":"new","label":"SDK 14.10"}]','config','--get','deck.kits']
[action.configure]
label="Configure"
argv=["tool","${kit}"]
configure=true
shortcut="Alt+B"
timeout_seconds=10"#;
    fs::write(folder.join(".deck"), config).expect("action file");
    let project = project();
    let host = start_host(root.path());
    let mut client = local(&host, root.path());
    register(&mut client, root.path(), &project);
    let request = |client: &mut Link, request| {
        let Reply::Bar(controls) = client
            .call(C::Project {
                project: project.id.clone(),
                request,
            })
            .expect("project controls")
        else {
            panic!("expected controls")
        };
        controls
    };
    let mut other = local(&host, root.path());
    let first = std::thread::scope(|scope| {
        let viewer = std::thread::Builder::new()
            .name("other-viewer".into())
            .spawn_scoped(scope, || request(&mut other, Request::Read))
            .expect("start other viewer");
        let first = request(&mut client, Request::Read);
        assert_eq!(first, viewer.join().expect("other viewer"));
        first
    });
    assert_eq!(first.actions["configure"].argv, ["tool", "new"]);
    assert_eq!(first.shortcuts["configure"], 'b');
    fs::write(folder.join(".deck"), config.replace("14.9", "15")).expect("updated kit list");
    let updated = request(&mut client, Request::Read);
    assert_eq!(updated.actions["configure"].argv, ["tool", "old"]);
    request(
        &mut client,
        Request::Select {
            key: "kit".into(),
            value: "new".into(),
            revision: updated.revision,
        },
    );
    assert_eq!(
        request(&mut client, Request::Refresh).actions["configure"].argv,
        ["tool", "new"]
    );
}

#[test]
fn project_controls_reject_stale_actions_and_save_choices() {
    use deck_protocol::actions::Request;
    let root = TempDir::new().unwrap();
    let folder = root.path().join("example");
    fs::create_dir(&folder).unwrap();
    fs::write(
        folder.join(".deck"),
        r#"version=1
[select.option]
choices=["--help","--version"]
[action.check]
label="Version"
argv=["git","${option}"]
configure=true
timeout_seconds=10
[action.run]
label="Run"
argv=["git","--version"]
launch=["git","${option}"]
timeout_seconds=10
[action.missing]
label="Cannot launch"
argv=["git","--version"]
launch=["nonexistent-deck-test-app-71a04"]
timeout_seconds=10
[action.fail]
label="Fail"
argv=["git","invalid-deck-test-command"]
launch=["git","--version"]
timeout_seconds=10"#,
    )
    .unwrap();
    let host = start_host(root.path());
    let project = project();
    let mut client = local(&host, root.path());
    register(&mut client, root.path(), &project);
    let command = |request| C::Project {
        project: project.id.clone(),
        request,
    };
    let Reply::Bar(first) = client.call(command(Request::Read)).unwrap() else {
        panic!("no controls")
    };
    let run = |revision| {
        command(Request::Run {
            revision,
            key: "check".into(),
        })
    };
    client
        .call(command(Request::Select {
            revision: first.revision.clone(),
            key: "option".into(),
            value: "--version".into(),
        }))
        .unwrap();
    assert!(client.call(run(first.revision)).is_err());
    let mut client = local(&host, root.path());
    let Reply::Bar(current) = client.call(command(Request::Read)).unwrap() else {
        panic!("no controls")
    };
    assert!(current.pending);
    assert_eq!(current.actions["check"].argv, ["git", "--version"]);
    let mut viewer = super::connect(&host, root.path());
    viewer.hello();
    let Reply::Job(job) = client.call(run(current.revision)).unwrap() else {
        panic!("no job")
    };
    assert!(
        matches!(viewer.receive(), deck_protocol::HostMessage::ProjectRun(started) if *started==job)
    );
    until(
        || matches!(client.call(C::Log{job:job.id.clone(),offset:0}).unwrap(),Reply::Log{job,bytes,..} if job.state=="succeeded" && bytes.starts_with(b"git version")),
    );
    let Reply::Bar(configured) = client.call(command(Request::Read)).unwrap() else {
        panic!("no controls")
    };
    assert!(!configured.pending);
    for (key, state, launched) in [
        ("run", "succeeded", true),
        ("fail", "failed", false),
        ("missing", "failed", false),
    ] {
        let Reply::Job(job) = client
            .call(command(Request::Run {
                key: key.into(),
                revision: configured.revision.clone(),
            }))
            .unwrap()
        else {
            panic!("no job")
        };
        until(
            || matches!(client.call(C::Log{job:job.id.clone(),offset:0}).unwrap(),Reply::Log{job,..} if job.state==state && job.launched==launched),
        );
    }
}

#[test]
fn jobs_keep_output_bound_runtime_and_survive_a_client_disconnect() {
    let root = TempDir::new().expect("workbench test fixture");
    fs::create_dir(root.path().join("example")).expect("workbench test fixture");
    let host = start_host(root.path());
    let project = project();
    let mut client = local(&host, root.path());
    register(&mut client, root.path(), &project);
    let origin = |machine: &str, session| deck_protocol::control::JobOrigin {
        machine: machine.into(),
        session: deck_protocol::SurfaceId(session),
    };
    let submit = |client: &mut Link,
                  seconds,
                  arguments: &[&str],
                  origin: Option<deck_protocol::control::JobOrigin>| {
        client.call(C::Run {
            service: origin.is_none(),
            project: project.id.clone(),
            arguments: arguments.iter().map(|s| (*s).into()).collect(),
            seconds,
            origin,
            description: Some("Check it".into()),
        })
    };
    let run = |client: &mut Link, seconds, arguments: &[&str], origin| {
        let Reply::Job(job) =
            submit(client, seconds, arguments, origin).expect("workbench test fixture")
        else {
            panic!("expected job")
        };
        job.id
    };
    let ok = run(
        &mut client,
        10,
        &["git", "--version"],
        Some(origin("laptop", 3)),
    );
    drop(client);
    let mut client = local(&host, root.path());
    let sleep = if cfg!(windows) {
        vec!["ping", "-n", "12", "127.0.0.1"]
    } else {
        vec!["sleep", "12"]
    };
    let timeout = run(&mut client, 1, &sleep, Some(origin("laptop", 4)));
    let cancel = run(&mut client, 10, &sleep, None);
    assert!(submit(&mut client, 10, &["git", "--version"], Some(origin("", 3))).is_err());
    let long = "m".repeat(deck_protocol::control::JobOrigin::MAXIMUM_MACHINE_LENGTH + 1);
    assert!(
        submit(
            &mut client,
            10,
            &["git", "--version"],
            Some(origin(&long, 3))
        )
        .is_err()
    );
    let unclear = client.call(C::Run {
        service: false,
        project: project.id.clone(),
        arguments: vec!["git".into(), "--version".into()],
        seconds: 10,
        origin: None,
        description: Some("two\nlines".into()),
    });
    assert!(unclear.unwrap_err().to_string().contains("description"));
    drop(client);
    drop(host);
    let host = start_host(root.path());
    let mut client = local(&host, root.path());
    // The overview needs the owner's process id for the job's usage.
    let owner = root.path().join(format!("host/jobs/{cancel}.pid"));
    until(|| owner.exists());
    let Reply::Overview(overview) = client.call(C::Overview).expect("workbench test fixture")
    else {
        panic!("expected overview")
    };
    let job = overview.jobs.iter().find(|job| job.id == cancel).unwrap();
    assert_eq!(job.state, "running");
    assert_eq!(job.arguments, sleep[1..].join(" "));
    assert_eq!(job.title(), "Check it");
    assert!(job.service);
    client
        .call(C::Cancel(cancel.clone()))
        .expect("workbench test fixture");
    let check = |client: &mut Link, id: &str, expected: &str| {
        until(|| {
            let Reply::Log { job, bytes, .. } = client
                .call(C::Log {
                    job: id.to_owned(),
                    offset: 0,
                })
                .expect("workbench test fixture")
            else {
                panic!("expected log")
            };
            if job.state == "running" {
                return false;
            }
            assert_eq!(job.state, expected, "{}", String::from_utf8_lossy(&bytes));
            if job.state == "succeeded" {
                assert!(bytes.starts_with(b"git version"));
            }
            true
        });
    };
    check(&mut client, &ok, "succeeded");
    check(&mut client, &timeout, "timeout");
    check(&mut client, &cancel, "cancelled");
    assert!(!owner.exists());
    // The origin survives the owner's final save and a host restart.
    // Jobs started outside a session are not attributed.
    let Reply::Jobs(mut listed) = client
        .call(C::AttributedJobs)
        .expect("workbench test fixture")
    else {
        panic!("expected jobs")
    };
    // Both started within the same second; order by session here.
    listed.sort_by_key(|job| job.origin.as_ref().map(|origin| origin.session));
    assert_eq!(
        listed
            .iter()
            .map(|job| (job.id.as_str(), job.origin.clone()))
            .collect::<Vec<_>>(),
        [
            (ok.as_str(), Some(origin("laptop", 3))),
            (timeout.as_str(), Some(origin("laptop", 4)))
        ]
    );
    assert!(
        client
            .call(C::Log {
                job: "../host".into(),
                offset: 0
            })
            .is_err()
    );
    drop(client);
    drop(host);
    let host = start_host(root.path());
    check(&mut local(&host, root.path()), &ok, "succeeded");
}

/// Needs the systemd user manager every Linux desktop login has.
#[cfg(target_os = "linux")]
#[test]
fn a_job_that_uses_up_the_memory_ends_alone_and_says_why() {
    let root = TempDir::new().unwrap();
    fs::create_dir(root.path().join("example")).unwrap();
    let host = start_host(root.path());
    let project = project();
    let mut client = local(&host, root.path());
    register(&mut client, root.path(), &project);
    let mut run = |script: &str| {
        let Reply::Job(job) = client
            .call(C::Run {
                service: false,
                project: project.id.clone(),
                arguments: vec!["sh".into(), "-c".into(), script.into()],
                seconds: 60,
                origin: None,
                description: None,
            })
            .unwrap()
        else {
            panic!("expected job")
        };
        job.id
    };
    let bystander = run("sleep 50");
    // The shell waits for its limit before it takes all the memory it can.
    let hungry = run("until [ -e limited ]; do sleep 0.05; done; x=x; while :; do x=$x$x; done");
    let systemctl = |arguments: &[&str]| {
        let output = std::process::Command::new("systemctl")
            .arg("--user")
            .args(arguments)
            .output()
            .unwrap();
        // Without its limit the job would use up this machine's memory.
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let unit = format!("deck-job-{hungry}.scope");
    let state = || systemctl(&["show", "--value", "--property=LoadState", &unit]);
    until(|| state() == "loaded");
    systemctl(&[
        "set-property",
        "--runtime",
        &unit,
        "MemoryMax=64M",
        "MemorySwapMax=0",
    ]);
    fs::write(root.path().join("example/limited"), "").unwrap();
    let log = |client: &mut Link, id: &str| {
        let Reply::Log { job, bytes, .. } = client
            .call(C::Log {
                job: id.to_owned(),
                offset: 0,
            })
            .unwrap()
        else {
            panic!("expected log")
        };
        (job.state, String::from_utf8(bytes).unwrap())
    };
    until(|| log(&mut client, &hungry).0 != "running");
    let (outcome, output) = log(&mut client, &hungry);
    assert_eq!(outcome, "out of memory", "{output}");
    assert!(output.contains("memory ran out"), "{output}");
    assert_eq!(state(), "not-found");
    assert_eq!(log(&mut client, &bystander).0, "running");
    client.call(C::Cancel(bystander)).unwrap();

    let mut peer = super::connect(&host, root.path());
    peer.hello();
    let id = super::open_terminal(&mut peer, root.path());
    let owner = root
        .path()
        .join(format!("host/sessions/{}/owner.pid", id.0));
    let owner = fs::read_to_string(owner).unwrap();
    let unit = fs::read_to_string(format!("/proc/{}/cgroup", owner.trim())).unwrap();
    assert!(unit.contains(&format!("/deck-session-{}-", id.0)), "{unit}");
}

#[test]
fn wait_ignores_own_mentions_and_expiry_is_bounded() {
    let root = TempDir::new().unwrap();
    let host = start_host(root.path());
    let mut reader = local(&host, root.path());
    let mut sender = local(&host, root.path());
    let before = Instant::now();
    let reply = reader
        .call(C::Await {
            session: None,
            milliseconds: 100,
        })
        .unwrap();
    assert_eq!(reply, Reply::Messages(vec![]));
    assert!(before.elapsed() >= Duration::from_millis(90));
    // New messages from this owner do not wake the sender.
    sender
        .call(C::Send {
            session: None,
            to: "#global".into(),
            text: "@local/owner".into(),
        })
        .unwrap();
    assert_eq!(inbox(&mut reader, true), Vec::new());
    assert!(
        reader
            .call(C::Await {
                session: None,
                milliseconds: u64::MAX
            })
            .is_err()
    );
}

#[cfg(feature = "test-support")]
#[test]
fn fuzz_chat_history_and_receipts() {
    use deck_protocol::test_support::{Choices, seeds};
    for seed in seeds() {
        eprintln!("chat: cargo xtask fuzz {seed} 1");
        let mut choices = Choices::new(seed);
        let root = TempDir::new().unwrap();
        let mut host = start_host(root.path());
        let mut client = local(&host, root.path());
        let mut expected = Vec::new();
        for index in 0..32 {
            match choices.below(8) {
                0 => {
                    drop(client);
                    drop(host);
                    host = start_host(root.path());
                    client = local(&host, root.path());
                }
                1 => {
                    assert!(
                        client
                            .call(C::Send {
                                session: None,
                                to: "#room/..".into(),
                                text: "invalid".into()
                            })
                            .is_err()
                    );
                }
                2 => {
                    assert!(
                        client
                            .call(C::Acknowledge {
                                session: None,
                                ids: vec!["unknown".into()]
                            })
                            .is_err()
                    );
                }
                _ => {
                    let target = ["#global", "#room/review", "local/owner"][choices.below(3)];
                    let text = format!("seed {seed} message {index}");
                    let Reply::Messages(sent) = client
                        .call(C::Send {
                            session: None,
                            to: target.into(),
                            text: text.clone(),
                        })
                        .unwrap()
                    else {
                        panic!("missing receipt")
                    };
                    assert_eq!(sent[0].text, text);
                    assert_eq!(sent[0].sequence, expected.len() as u64 + 1);
                    expected.extend(sent);
                }
            }
            assert_eq!(inbox(&mut client, false), expected);
            assert_eq!(inbox(&mut client, true), Vec::new());
        }
    }
}

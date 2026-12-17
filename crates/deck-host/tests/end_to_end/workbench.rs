//! Host integration tests use separate keys, state, job logs and scratch repositories.
use super::{Host, Identity, TIMEOUT, secure, start_host};
use deck_protocol::control::{Command as C, Link, Message, Project, Reply};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn key(root: &Path) -> String {
    secure::key_to_hex(
        Identity::load_or_create_at(&root.join("identity.key"))
            .expect("workbench test fixture")
            .public_key(),
    )
}
fn local(host: &Host, root: &Path) -> Link {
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
    let (program, arguments) = if cfg!(windows) {
        ("cmd.exe", vec!["/d", "/k", "set DECK_PROJECT"])
    } else {
        ("sh", vec!["-c", "echo $DECK_PROJECT; exec sleep 10"])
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
        if screen.contains(&project.id) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "project missing from terminal: {screen}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    client.call(C::Close(id)).expect("close terminal");
}

#[test]
fn jobs_keep_output_bound_runtime_and_survive_a_client_disconnect() {
    let root = TempDir::new().expect("workbench test fixture");
    fs::create_dir(root.path().join("example")).expect("workbench test fixture");
    let host = start_host(root.path());
    let project = project();
    let mut client = local(&host, root.path());
    register(&mut client, root.path(), &project);
    let run = |client: &mut Link, seconds, arguments: &[&str]| {
        let Reply::Job(job) = client
            .call(C::Run {
                project: project.id.clone(),
                arguments: arguments.iter().map(|s| (*s).into()).collect(),
                seconds,
            })
            .expect("workbench test fixture")
        else {
            panic!("expected job")
        };
        job.id
    };
    let ok = run(&mut client, 10, &["git", "--version"]);
    drop(client);
    let mut client = local(&host, root.path());
    let sleep = if cfg!(windows) {
        vec!["ping", "-n", "12", "127.0.0.1"]
    } else {
        vec!["sleep", "12"]
    };
    let timeout = run(&mut client, 1, &sleep);
    let cancel = run(&mut client, 10, &sleep);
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

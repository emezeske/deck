//! Model-based tests against real hosts, clients and embedded editors.
//! The editor in the first tab always survives. Every other tab can go.

use std::collections::BTreeMap;

use deck_protocol::test_support::{Choices, seeds};
use deck_protocol::{Rgb, SurfaceInfo, frames};

use super::*;

#[test]
fn fuzz_frames() {
    for seed in seeds() {
        eprintln!("frames: cargo xtask fuzz {seed} 1");
        let mut choices = Choices::new(seed);
        for _ in 0..512 {
            let rows = 1 + choices.below(40);
            let columns = 1 + choices.below(96);
            let mut old = Grid::blank(
                u16::try_from(rows).unwrap(),
                u16::try_from(columns).unwrap(),
                Rgb::new(255, 255, 255),
                Rgb::new(0, 0, 0),
            );
            for cell in &mut old.cells {
                cell.text = [' ', ' ', 'a', 'x', '界'][choices.below(5)];
            }
            let mut new = old.clone();
            new.cells.rotate_left(choices.below(rows + 1) * columns);
            for _ in 0..choices.below(24) {
                new.cells[choices.below(rows * columns)].text = 'λ';
            }
            let delta = frames::diff(&old, &new).unwrap();
            frames::apply(&mut old, &delta).unwrap();
            assert_eq!(old, new);
            let mut frame = frames::Frame::of(&new);
            assert_eq!(frame.to_grid().as_ref(), Some(&new));
            let run = choices.below(frame.runs.len());
            frame.runs[run].count = 0;
            assert!(frame.to_grid().is_none());
        }
    }
}

type Tabs = BTreeMap<SurfaceId, Option<String>>;

fn check_tabs(expected: &Tabs, actual: &[SurfaceInfo]) {
    assert_eq!(expected.len(), actual.len());
    for ((id, title), tab) in expected.iter().zip(actual) {
        assert!(tab.running && tab.id == *id && tab.kind == SurfaceKind::Neovim);
        if let Some(title) = title {
            assert_eq!(&tab.title, title);
        } else {
            assert!(
                matches!(tab.title.as_str(), "" | "[No Name]" | "sample.txt"),
                "unexpected automatic title: {:?}",
                tab.title
            );
        }
    }
}

fn inspect(peer: &mut Peer, expected: &Tabs) {
    peer.send(&ClientMessage::ListSurfaces);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        assert!(Instant::now() < deadline);
        match peer.receive_tracking() {
            HostMessage::Surfaces { surfaces } => {
                check_tabs(expected, &surfaces);
                return;
            }
            HostMessage::Closed { surface } => {
                assert!(!expected.contains_key(&surface));
                peer.screens.remove(&surface);
            }
            HostMessage::Opened { surface } => assert!(expected.contains_key(&surface.id)),
            HostMessage::Grid { .. } | HostMessage::GridUpdate { .. } => {}
            other => panic!("unexpected event: {other:?}"),
        }
    }
}

fn wait_for_save(file: &Path, text: &str) {
    let deadline = Instant::now() + TIMEOUT;
    while !std::fs::read_to_string(file).is_ok_and(|disk| disk.trim() == text) {
        assert!(Instant::now() < deadline, "editor did not save {text}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// Inspect after the crash. Asking a new editor for its PID before the
// crash would give it time to finish starting, hiding startup races.
#[cfg(target_os = "linux")]
fn check_editors_gone(folder: &Path) {
    let deadline = Instant::now() + Duration::from_secs(3);
    for entry in std::fs::read_dir("/proc").expect("listing processes") {
        let entry = entry.expect("reading a process entry");
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let cwd = entry.path().join("cwd");
        while std::fs::read_link(&cwd).is_ok_and(|path| path == folder) {
            assert!(
                Instant::now() < deadline,
                "orphan {pid} in {}",
                folder.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn fuzz_tab_lifetimes_and_recovery() {
    for seed in seeds() {
        eprintln!("sessions: cargo xtask fuzz {seed} 1");
        let mut choices = Choices::new(seed);
        let state = temporary_folder();
        let folder = state.path();
        let host = start_host(folder);
        let mut tabs = Tabs::new();
        let mut peers = [connect(&host, folder), connect(&host, folder)];
        for peer in &mut peers {
            check_tabs(&tabs, &peer.hello());
        }
        let editor = open_neovim(&mut peers[0], folder);
        wait_for_title(&mut peers[0], editor, "[No Name]");
        let mut last = editor;
        tabs.insert(editor, None);
        inspect(&mut peers[1], &tabs);
        peers[1].send(&ClientMessage::Attach { surface: editor });
        let mut text = format!("saved{}", choices.below(10000));
        type_keys(
            &mut peers[0],
            editor,
            &format!("i{text}\x1b:write sample.txt\n"),
        );
        let file = folder.join("sample.txt");
        wait_for_save(&file, &text);
        let mut saved = text.clone();
        for _ in 0..24 {
            let actor = choices.below(2);
            let surface = *tabs.keys().nth(choices.below(tabs.len())).unwrap();
            let peer = &mut peers[actor];
            match choices.below(8) {
                0 | 1 if tabs.len() < 6 => {
                    let id = open_neovim(peer, folder);
                    assert!(id > last);
                    last = id;
                    tabs.insert(id, None);
                }
                2 | 3 if surface != editor => {
                    peer.send(&ClientMessage::Close { surface });
                    tabs.remove(&surface);
                }
                4 => {
                    *peer = connect(&host, folder);
                    check_tabs(&tabs, &peer.hello());
                    peer.send(&ClientMessage::Attach { surface: editor });
                }
                5 => {
                    peer.send(&ClientMessage::Attach { surface });
                    peer.send(&ClientMessage::Resize {
                        surface,
                        rows: u16::try_from(5 + choices.below(35)).unwrap(),
                        columns: u16::try_from(64 + choices.below(56)).unwrap(),
                    });
                }
                6 => {
                    let letter = ['a', 'b', 'c', 'z'][choices.below(4)];
                    type_keys(peer, editor, &format!("A{letter}\x1b"));
                    text.push(letter);
                    if choices.below(2) == 0 {
                        type_keys(peer, editor, ":write\n");
                        wait_for_save(&file, &text);
                        saved.clone_from(&text);
                    }
                }
                _ => {
                    let name = [" name ", "界", "", "💡", "shared"][choices.below(5)];
                    tabs.insert(surface, (!name.is_empty()).then(|| name.trim().to_owned()));
                    peer.send(&ClientMessage::Rename {
                        surface,
                        name: name.to_owned(),
                    });
                }
            }
            // Order the other client's inspection after this request.
            inspect(peer, &tabs);
            inspect(&mut peers[1 - actor], &tabs);
        }
        type_keys(&mut peers[0], editor, "A!\x1b");
        text.push('!');
        let output = folder.join(format!("host/output/{}.txt", editor.0));
        let deadline = Instant::now() + TIMEOUT;
        while !std::fs::read_to_string(&output).is_ok_and(|json| json.contains(&text)) {
            assert!(
                Instant::now() < deadline,
                "missing checkpoint for {text}, last checkpoint {:?}, host log {:?}",
                std::fs::read_to_string(&output),
                std::fs::read_to_string(folder.join("host/host.log")).map(|log| log
                    .lines()
                    .rev()
                    .take(10)
                    .collect::<Vec<_>>()
                    .join("\n")),
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(peers);
        drop(host);
        #[cfg(target_os = "linux")]
        check_editors_gone(folder);
        let restarted = start_host(folder);
        let mut peer = connect(&restarted, folder);
        check_tabs(&tabs, &peer.hello());
        peer.send(&ClientMessage::Attach { surface: editor });
        wait_for_text(&mut peer, editor, &text);
        assert_eq!(std::fs::read_to_string(file).unwrap().trim(), saved);
        for surface in tabs.keys() {
            peer.send(&ClientMessage::Close { surface: *surface });
        }
        inspect(&mut peer, &Tabs::new());
        assert_eq!(
            std::fs::read_dir(folder.join("host/output"))
                .unwrap()
                .count(),
            0
        );
    }
}

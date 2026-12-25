//! Pick the machine that has a linked file, and show a file an agent or document links to in its folder, either in a
//! Files tab or in the desktop's own file browser.
use crate::{
    links::{Owner, owner},
    surface_panel::Native,
    workspace::Target,
};
use anyhow::Context as _;
use deck_protocol::{
    SurfaceId,
    control::{Command, Reply},
    files::{FileCommand, Kind},
};
use gpui_kit::{App, component::menu::PopupMenuItem};

enum Shown {
    Tab(Target, SurfaceId),
    Desktop(Native),
}

/// Where to open a path linked from a session on `target`, or none while
/// that machine is offline or when neither it nor this one can have the path.
pub(crate) fn machine(target: Option<&Target>, directory: &str, path: &str) -> Option<Target> {
    match owner(path, directory, cfg!(windows)) {
        Owner::Session => target.cloned(),
        Owner::Viewer => Some(Target::Local),
        Owner::Elsewhere => None,
    }
}

/// `path` may be relative to `directory`, the folder of a session or document
/// on `target`. Without a target that machine is offline.
pub(crate) fn menu_items(
    target: Option<&Target>,
    directory: &str,
    path: &str,
) -> Vec<PopupMenuItem> {
    let target = machine(target, directory, path);
    let item = |label, native| {
        let target = target.clone();
        let directory = directory.to_owned();
        let path = path.to_owned();
        PopupMenuItem::new(label)
            .disabled(target.is_none())
            .on_click(move |_, _, cx| {
                if let Some(target) = target.clone() {
                    show(target, directory.clone(), path.clone(), native, cx);
                }
            })
    };
    let mut items = vec![item("Show in Files", false)];
    // A remote path has no meaning to the viewer's file browser.
    if matches!(target, Some(Target::Local)) {
        items.push(item(Native::SHOW, true));
    }
    items
}

fn show(target: Target, directory: String, path: String, native: bool, cx: &mut App) {
    cx.spawn(async move |cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                let mut link = target.connect()?;
                let Reply::Resolved { path, entry } =
                    link.call(Command::File(FileCommand::Resolve { directory, path }))?
                else {
                    anyhow::bail!("expected a file or folder")
                };
                if native {
                    let native =
                        Native::target(true, &path, entry.kind).context("Cannot show a link")?;
                    return Ok(Shown::Desktop(native));
                }
                let browse = FileCommand::Browse {
                    path: folder(&path, entry.kind).to_owned(),
                    terminal: false,
                };
                let Reply::Opened(id) = link.call(Command::File(browse))? else {
                    anyhow::bail!("no Files tab returned")
                };
                Ok::<_, anyhow::Error>(Shown::Tab(target, id))
            })
            .await;
        cx.update(|cx| match result {
            Ok(Shown::Tab(target, id)) => crate::open_at(target, Some(id), cx),
            Ok(Shown::Desktop(Native::Open(path))) => cx.open_with_system(&path),
            Ok(Shown::Desktop(Native::Show(path))) => cx.reveal_path(&path),
            Err(error) => crate::show_error("Cannot show file", &error, cx),
        });
    })
    .detach();
}

/// The folder to browse for an absolute path from a host of either platform,
/// so `std::path` cannot split it. A folder shows its own contents.
fn folder(path: &str, kind: Kind) -> &str {
    if kind == Kind::Folder {
        return path;
    }
    let separators: &[char] = if path.starts_with('/') {
        &['/']
    } else {
        &['/', '\\']
    };
    match path.rfind(separators) {
        // A root keeps its separator: "C:" alone is not an absolute path.
        Some(end) if end == 0 || path[..end].ends_with(':') => &path[..=end],
        Some(end) => &path[..end],
        None => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_open_their_parent_on_either_platform_and_folders_open_themselves() {
        for (path, kind, expected) in [
            ("/work/src/a.rs", Kind::Text, "/work/src"),
            (r"/work/odd\name.rs", Kind::Text, "/work"),
            ("/a.rs", Kind::Text, "/"),
            (r"C:\work\a.rs", Kind::Text, r"C:\work"),
            (r"C:\a.rs", Kind::Text, r"C:\"),
            (r"C:\work", Kind::Folder, r"C:\work"),
        ] {
            assert_eq!(folder(path, kind), expected);
        }
    }

    #[test]
    fn a_file_an_agent_put_on_the_viewing_machine_opens_there() {
        let remote = Target::Remote {
            machine: "studio".into(),
            addresses: vec![],
            key: None,
        };
        let (url, directory) = if cfg!(windows) {
            ("file:///C:/Users/me/Downloads/a%20b.html", "/Users/me/work")
        } else {
            ("file:///Users/me/Downloads/a%20b.html", r"C:\work")
        };
        let Some(crate::links::Target::Path { path, .. }) = crate::links::resolve(url, directory)
        else {
            panic!("expected a file link");
        };
        for target in [Some(&remote), None] {
            assert!(matches!(
                machine(target, directory, &path),
                Some(Target::Local)
            ));
        }
        assert!(matches!(
            machine(Some(&remote), directory, "notes.html"),
            Some(Target::Remote { .. })
        ));
    }

    #[test]
    fn only_local_files_offer_the_desktop_file_browser() {
        let remote = Target::Remote {
            machine: "studio".into(),
            addresses: vec![],
            key: None,
        };
        for (target, count) in [(Some(&Target::Local), 2), (Some(&remote), 1), (None, 1)] {
            assert_eq!(menu_items(target, "/work", "a.rs").len(), count);
        }
    }
}

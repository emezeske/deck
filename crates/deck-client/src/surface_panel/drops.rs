//! Dropping on a session always addresses the specific panel under the
//! pointer. Never use the clipboard or synthesize an Enter keystroke.
use super::{SurfacePanel, browser, preview};
use crate::{
    file_ops::{self, Input, Peer},
    style,
};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    ClientMessage, SurfaceIcon, SurfaceKind,
    control::{Command, Reply},
    files::FileCommand,
};
use gpui_kit::{
    Context, Div, ExternalPaths, InteractiveElement as _, ParentElement as _, Stateful,
    Styled as _, Window, div,
};

fn valid(paths: &[String], markdown: bool) -> bool {
    !paths.is_empty()
        && paths.iter().all(|path| {
            !path.is_empty()
                && !path.chars().any(char::is_control)
                && (!markdown || preview::supported(path))
        })
}

pub(super) fn target(
    panel: &SurfacePanel,
    view: Div,
    cx: &mut Context<'_, SurfacePanel>,
) -> Stateful<Div> {
    let view = view.id(("file-drop", panel.surface.0));
    let markdown = panel.icon(cx) == Some(SurfaceIcon::Markdown);
    if !markdown
        && (panel.ended
            || !matches!(
                panel.icon(cx),
                Some(
                    SurfaceIcon::Terminal
                        | SurfaceIcon::Neovim
                        | SurfaceIcon::ClaudeCode
                        | SurfaceIcon::Codex
                )
            ))
    {
        return view;
    }
    let overlay = div()
        .absolute()
        .inset_0()
        .size_full()
        .id("drop-overlay")
        .drag_over::<browser::Drag>(move |style, drag, _, _| {
            if !markdown
                || drag
                    .0
                    .entries
                    .iter()
                    .all(|entry| preview::supported(&entry.name))
            {
                style.border_2().border_color(style::accent())
            } else {
                style
            }
        })
        .drag_over::<ExternalPaths>(move |style, paths, _, cx| {
            if !markdown || browser::markdown_drop(paths, cx) {
                style.border_2().border_color(style::accent())
            } else {
                style
            }
        })
        .on_drop(cx.listener(|panel, drag: &browser::Drag, window, cx| {
            panel.dropped(Input::Files((*drag.0).clone()), window, cx);
        }))
        .on_drop(cx.listener(|panel, paths: &ExternalPaths, window, cx| {
            match browser::external_input(paths, cx) {
                Ok(input) => panel.dropped(input, window, cx),
                Err(error) => panel.drop_error(&error, cx),
            }
        }));
    view.child(overlay)
}

#[derive(Clone, Copy)]
enum Format {
    Plain,
    Agent,
    Posix,
    PowerShell,
    Cmd,
}

impl Format {
    fn for_session(icon: SurfaceIcon, kind: &SurfaceKind, directory: &str) -> Self {
        if icon == SurfaceIcon::Neovim {
            return Self::Plain;
        }
        if icon != SurfaceIcon::Terminal {
            return Self::Agent;
        }
        if let SurfaceKind::Terminal {
            program: Some(program),
            ..
        } = kind
        {
            let name = program
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            match name.trim_end_matches(".exe") {
                "cmd" => return Self::Cmd,
                "powershell" | "pwsh" => return Self::PowerShell,
                "bash" | "zsh" | "sh" => return Self::Posix,
                _ => {}
            }
        }
        if directory.starts_with('/') {
            Self::Posix
        } else {
            Self::PowerShell
        }
    }

    fn text(self, paths: &[String]) -> anyhow::Result<String> {
        ensure!(valid(paths, false), "A path contains control characters");
        let mut parts = Vec::new();
        for path in paths {
            let text = match self {
                Self::Plain => path.clone(),
                Self::Agent if !path.contains(char::is_whitespace) => path.clone(),
                Self::Agent => format!("\"{}\"", path.replace('"', "\\\"")),
                Self::Posix => format!("'{}'", path.replace('\'', "'\\''")),
                Self::PowerShell => format!(
                    "'{}'",
                    path.replace('‘', "‘‘")
                        .replace('’', "’’")
                        .replace('‚', "‚‚")
                        .replace('‛', "‛‛")
                        .replace('\'', "''")
                ),
                Self::Cmd => {
                    ensure!(
                        !path.contains(['"', '%', '!']),
                        "This path cannot be safely quoted for cmd.exe"
                    );
                    format!("\"{path}\"")
                }
            };
            parts.push(text);
        }
        let text = parts.join(" ");
        ensure!(text.len() <= 128 * 1024, "Too many paths to paste");
        Ok(text)
    }
}

enum Choice {
    Paste(Vec<String>),
    Copy,
    Original(Vec<String>),
    Project(Vec<String>),
    Open,
}

#[derive(Default, PartialEq, Eq)]
struct DropTarget {
    generation: u64,
    draft: Option<super::conversation::DraftTarget>,
}

impl Choice {
    fn allowed(&self, original: &DropTarget, current: &DropTarget) -> bool {
        // Opening the original file on its machine sends no session input.
        matches!(self, Self::Open) || original == current
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Paste(_) => "Paste path",
            Self::Copy => "Copy to temp and paste path",
            Self::Original(_) => "Paste original path with machine name",
            Self::Project(_) => "Paste path from this checkout",
            Self::Open => "Open in Neovim on source",
        }
    }
}

// Match project and worktree identities, never just a checkout basename.
// A match is offered as an alternative, never assumed to have equal bytes.
fn counterparts(input: &Input, destination: &Peer) -> anyhow::Result<Vec<String>> {
    let Reply::Machine(source) = input.target().connect()?.call(Command::Machine)? else {
        bail!("Expected source projects");
    };
    let files = input.paths();
    let candidate = source
        .projects
        .iter()
        .filter_map(|checkout| {
            let paths = files
                .iter()
                .map(|file| {
                    let (_, relative) = file_ops::tab_paths(file, &checkout.path);
                    relative.filter(|p| p != ".").map(|path| {
                        if checkout.path.starts_with('/') {
                            path
                        } else {
                            path.replace('\\', "/")
                        }
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some((checkout, paths))
        })
        .max_by_key(|(checkout, _)| checkout.path.len());
    let Some((checkout, paths)) = candidate else {
        return Ok(Vec::new());
    };
    let Reply::Counterparts(matches) = destination.call(FileCommand::Counterparts {
        project: checkout.project.id.clone(),
        worktree: checkout.project.worktree.clone(),
        paths,
    })?
    else {
        bail!("Expected matching paths")
    };
    ensure!(
        matches.is_empty() || matches.len() == files.len(),
        "Partial match"
    );
    Ok(matches)
}

fn summary(paths: &[String]) -> String {
    if paths.len() <= 5 {
        return paths.join("\n");
    }
    format!("{}\nand {} more", paths[..5].join("\n"), paths.len() - 5)
}

impl SurfacePanel {
    fn drop_target(&self, cx: &gpui_kit::App) -> DropTarget {
        let draft = self
            .conversation
            .as_ref()
            .map(|chat| chat.read(cx).target(cx));
        DropTarget {
            generation: self.input_generation,
            draft,
        }
    }

    fn drop_error(&mut self, error: &anyhow::Error, cx: &mut Context<'_, Self>) {
        self.browser.message = Some(format!("{error:#}"));
        cx.notify();
    }

    pub(super) fn dropped(
        &mut self,
        input: Input,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        cx.stop_propagation();
        let markdown = self.icon(cx) == Some(SurfaceIcon::Markdown);
        if !valid(&input.paths(), markdown) {
            self.drop_error(
                &anyhow::anyhow!(if markdown {
                    "Drop Markdown files here"
                } else {
                    "Cannot paste a control character"
                }),
                cx,
            );
            return;
        }
        self.browser.message = None;
        if markdown {
            Self::open_dropped(&input, true, cx);
            return;
        }
        if let Some(chat) = &self.conversation
            && input
                .paths()
                .iter()
                .all(|p| deck_protocol::files::Kind::of(p) == deck_protocol::files::Kind::Image)
        {
            chat.update(cx, |chat, cx| chat.attach_images(input, window, cx));
            return;
        }
        let Some(peer) = self.peer(cx) else {
            self.drop_error(&anyhow::anyhow!("Session disconnected"), cx);
            return;
        };
        self.invalidate_drop();
        window.focus(&self.focus_handle, cx);
        if input.same_host(&peer) {
            self.offer(input, peer, Vec::new(), window, cx);
            return;
        }
        let before = self.drop_target(cx);
        cx.spawn_in(window, async move |panel, cx| {
            let (input, peer, result) = cx
                .background_executor()
                .spawn(async move {
                    let result = counterparts(&input, &peer);
                    (input, peer, result)
                })
                .await;
            let _closed = panel.update_in(cx, |panel, window, cx| {
                if before != panel.drop_target(cx) || !panel.focus_handle.is_focused(window) {
                    panel.drop_error(&anyhow::anyhow!("Input changed during drop"), cx);
                    return;
                }
                let paths = result.unwrap_or_else(|error| {
                    tracing::warn!(%error, "checking for matching project paths");
                    Vec::new()
                });
                panel.offer(input, peer, paths, window, cx);
            });
        })
        .detach();
    }

    fn offer(
        &self,
        input: Input,
        peer: Peer,
        mapped: Vec<String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let paths = input.paths();
        let mut options = Vec::new();
        let source = input.target().name();
        if input.same_host(&peer) {
            options.push(Choice::Paste(paths.clone()));
        } else {
            if !mapped.is_empty() {
                options.push(Choice::Project(mapped.clone()));
            }
            options.push(Choice::Copy);
            options.push(Choice::Original(
                paths
                    .iter()
                    .map(|path| format!("{source}:{path}"))
                    .collect(),
            ));
        }
        if self.icon(cx) == Some(SurfaceIcon::Neovim) {
            options.insert(0, Choice::Open);
        }
        let title = if self.icon(cx) != Some(SurfaceIcon::Neovim) {
            if paths.len() == 1 {
                "Paste file path?"
            } else {
                "Paste file paths?"
            }
        } else if paths.len() == 1 {
            "Use dropped file?"
        } else {
            "Use dropped files?"
        };
        // A session can restart under an open dialog. Keep the original
        // destination through both confirmation and any subsequent copy.
        let before = self.drop_target(cx);
        let owner = cx.weak_entity();
        let destination = peer.machine.clone();
        style::choices(
            title,
            options.iter().map(Choice::label).collect(),
            move || {
                let mut list = gpui_kit::component::v_flex().gap_1();
                if source != destination {
                    list = list.child(
                        div()
                            .text_color(style::muted())
                            .child(format!("{source} → {destination}")),
                    );
                }
                list = list.child(summary(&paths));
                if !mapped.is_empty() {
                    list = list
                        .child(div().text_color(style::muted()).child("In this checkout"))
                        .child(summary(&mapped));
                }
                list
            },
            window,
            cx,
            move |index, window, cx| {
                let _closed = owner.update(cx, |panel, cx| match options.swap_remove(index) {
                    choice if !choice.allowed(&before, &panel.drop_target(cx)) => {
                        panel.drop_error(&anyhow::anyhow!("Input changed during drop"), cx);
                    }
                    Choice::Open => Self::open_dropped(&input, false, cx),
                    Choice::Paste(paths) | Choice::Original(paths) | Choice::Project(paths) => {
                        if let Err(error) = panel.paste_paths(&peer, &paths, window, cx) {
                            panel.drop_error(&error, cx);
                        }
                    }
                    Choice::Copy => {
                        let handle = window.window_handle();
                        let target = cx.weak_entity();
                        window.focus(&panel.focus_handle, cx);
                        crate::transfers::copy(
                            input,
                            peer.clone(),
                            None,
                            window,
                            cx,
                            move |paths, cx| {
                                handle.update(cx, |_, window, cx| {
                                    target.update(cx, |panel, cx| {
                                        ensure!(
                                            panel.drop_target(cx) == before
                                                && window.is_window_active()
                                                && panel.focus_handle.is_focused(window),
                                            "Input changed during copy. Copied to {}",
                                            paths.join(", ")
                                        );
                                        panel.paste_paths(&peer, &paths, window, cx)
                                    })?
                                })?
                            },
                        );
                    }
                });
            },
        );
    }

    fn paste_paths(
        &mut self,
        peer: &Peer,
        paths: &[String],
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> anyhow::Result<()> {
        ensure!(
            !self.ended && self.peer(cx).is_some_and(|current| current.key == peer.key),
            "Session disconnected"
        );
        let info = self
            .connection
            .read(cx)
            .surfaces
            .get(&self.surface)
            .context("Session closed")?;
        ensure!(info.running, "Session ended");
        let text = Format::for_session(info.icon, &info.kind, &info.directory).text(paths)?;
        if let Some(chat) = &self.conversation {
            chat.update(cx, |chat, cx| chat.insert_paths(text, window, cx))?;
            self.invalidate_drop();
            return Ok(());
        }
        self.request(
            ClientMessage::Paste {
                surface: self.surface,
                text,
            },
            cx,
        );
        self.selection = None;
        self.invalidate_drop();
        window.focus(&self.focus_handle, cx);
        cx.notify();
        Ok(())
    }

    fn open_dropped(input: &Input, markdown: bool, cx: &mut Context<'_, Self>) {
        let origin = input.target();
        let paths = input.paths();
        cx.spawn(async move |panel, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    ensure!(paths.len() <= 32, "Open up to 32 files at once");
                    let mut link = origin.connect()?;
                    let mut opened = Vec::new();
                    for path in paths {
                        let action = if markdown {
                            FileCommand::Preview {
                                directory: String::new(),
                                path,
                            }
                        } else {
                            FileCommand::Edit {
                                path,
                                line: 1,
                                column: 1,
                            }
                        };
                        let Reply::Opened(id) = link.call(Command::File(action))? else {
                            bail!("Expected a file tab");
                        };
                        opened.push(id);
                    }
                    Ok((origin, opened))
                })
                .await;
            let _closed = panel.update(cx, |panel, cx| match result {
                Ok((origin, opened)) => {
                    for id in opened {
                        crate::open_at(origin.clone(), Some(id), cx);
                    }
                }
                Err(error) => panel.drop_error(&error, cx),
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::Format;

    #[test]
    fn a_session_restart_during_confirmation_invalidates_a_terminal_drop() {
        let target = super::DropTarget::default();
        let mut current = super::DropTarget::default();
        let paste = super::Choice::Paste(vec!["/tmp/file.txt".into()]);
        assert!(paste.allowed(&target, &current));
        current.generation += 1;
        assert!(!paste.allowed(&target, &current));
        assert!(!super::Choice::Copy.allowed(&target, &current));
        assert!(super::Choice::Open.allowed(&target, &current));
    }

    #[test]
    fn drop_quotes_each_argument_for_its_destination() {
        let files = ["/tmp/it's $(echo bad)".into(), "/a b".into()];
        assert_eq!(
            Format::Posix.text(&files).unwrap(),
            r"'/tmp/it'\''s $(echo bad)' '/a b'"
        );
        assert_eq!(
            Format::PowerShell
                .text(&[r"C:\one's $two’s.txt".into()])
                .unwrap(),
            r"'C:\one''s $two’’s.txt'"
        );
        assert_eq!(
            Format::Cmd.text(&[r"C:\x & y".into()]).unwrap(),
            r#""C:\x & y""#
        );
        for path in ["%PATH%", "!PATH!", "a\"b"] {
            assert!(Format::Cmd.text(&[path.into()]).is_err());
        }
        assert_eq!(
            Format::Plain.text(&files).unwrap(),
            "/tmp/it's $(echo bad) /a b"
        );
        assert_eq!(
            Format::Agent.text(&["a".into(), "b c".into()]).unwrap(),
            "a \"b c\""
        );
    }

    #[test]
    fn no_terminal_controls_or_newlines_in_a_drop() {
        for format in [
            Format::Plain,
            Format::Agent,
            Format::Posix,
            Format::PowerShell,
            Format::Cmd,
        ] {
            for path in ["", "a\nb", "a\rb", "a\tb", "\x1b[201~", "a\u{9b}"] {
                assert!(format.text(&["good".into(), path.into()]).is_err());
            }
        }
    }
}

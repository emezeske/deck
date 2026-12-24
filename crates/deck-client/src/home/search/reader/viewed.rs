//! A Codex image view refers to a file on the session machine. The
//! transcript provides a path, not a snapshot of the file.
use super::{Reader, Target, invocation};
use crate::style;
use anyhow::{Context as _, ensure};
use deck_protocol::{
    control::{Command, Reply},
    files::{FileCommand, INLINE_IMAGE_EDGE, Kind},
    live::THUMBNAIL_EDGE,
};
use gpui_kit::{
    ClipboardItem, Context, Div, Image, ImageFormat, InteractiveElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window,
    assets::IconName,
    canvas,
    component::{
        Icon, h_flex,
        menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
        v_flex,
    },
    div, img, px,
};
use std::sync::Arc;

struct Preview {
    image: Arc<Image>,
    width: u16,
    height: u16,
}

pub(super) struct Viewed {
    pub(super) path: String,
    pub(super) expanded: bool,
    small: Option<Result<Preview, String>>,
    large: Option<Result<Preview, String>>,
}

impl Viewed {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let ("view_image" | "functions.view_image", input) = invocation(text)? else {
            return None;
        };
        let data: serde_json::Value = serde_json::from_str(input).ok()?;
        let path = data["path"].as_str()?;
        if path.chars().any(char::is_control)
            || Kind::of(path) != Kind::Image
            || path.starts_with("//")
            || path.starts_with(r"\\")
            || (path.contains(':')
                && !matches!(path.as_bytes(),[drive,b':',b'/'|b'\\',..] if drive.is_ascii_alphabetic()))
        {
            return None;
        }
        Some(Self {
            path: path.into(),
            expanded: false,
            small: None,
            large: None,
        })
    }

    pub(super) fn collapse(&mut self) {
        self.expanded = false;
        self.large = None;
    }

    pub(super) fn reconnect(&mut self) {
        if matches!(self.small, Some(Err(_))) {
            self.small = None;
        }
        self.large = None;
    }

    pub(super) fn thumbnail(&self, index: usize, reader: &Reader, cx: &Context<'_, Reader>) -> Div {
        let mut frame = h_flex()
            .flex_none()
            .size(px(26.))
            .justify_center()
            .rounded_sm()
            .overflow_hidden();
        let loaded = if self.expanded {
            self.large.as_ref()
        } else {
            self.small.as_ref()
        };
        let picture = loaded
            .and_then(|v| v.as_ref().ok())
            .or_else(|| self.small.as_ref()?.as_ref().ok());
        frame = if let Some(preview) = picture {
            frame.child(img(preview.image.clone()).size_full())
        } else {
            frame.child(Icon::new(IconName::Image).size_4())
        };
        if loaded.is_none() && reader.loading_view.is_none() && reader.target.is_some() {
            let weak = cx.weak_entity();
            // Offscreen tool runs can contain hundreds of paths. Ask for a
            // preview only as its row enters the clipped scroll viewport.
            frame = frame.relative().child(
                canvas(
                    move |bounds, window, cx| {
                        if bounds.intersects(&window.content_mask().bounds) {
                            cx.defer(move |cx| {
                                let _closed =
                                    weak.update(cx, |reader, cx| reader.load_view(index, cx));
                            });
                        }
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0(),
            );
        }
        frame
    }

    pub(super) fn body(&self, index: usize, reader: &Reader, cx: &Context<'_, Reader>) -> Div {
        let path = self.path.clone();
        let copy = path.clone();
        let target = reader.target.clone();
        let directory = reader.page.summary.directory.clone();
        let mut body = v_flex()
            .ml_2()
            .pl_3()
            .min_w_0()
            .gap_2()
            .border_l_1()
            .border_color(style::border())
            .child(
                div()
                    .id(("image-path", index))
                    .min_w_0()
                    .text_color(style::accent())
                    .cursor_pointer()
                    .hover(gpui_kit::Styled::underline)
                    .child(path.clone())
                    .on_click(cx.listener(move |reader, _, window, cx| {
                        reader.open_view(path.clone(), window, cx);
                    }))
                    .context_menu(move |menu, _, _| {
                        let path = copy.clone();
                        let menu =
                            menu.item(PopupMenuItem::new("Copy path").on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                            }));
                        crate::folders::menu_items(target.as_ref(), &directory, &copy)
                            .into_iter()
                            .fold(menu, PopupMenu::item)
                    }),
            );
        match &self.large {
            Some(Ok(preview)) => {
                let ratio = f32::from(preview.width) / f32::from(preview.height);
                let width = f32::from(preview.width).min(520. * ratio);
                body = body.child(
                    div()
                        .flex_none()
                        .w_full()
                        .max_w(px(width))
                        .aspect_ratio(ratio)
                        .rounded_md()
                        .overflow_hidden()
                        .child(img(preview.image.clone()).size_full()),
                );
            }
            Some(Err(error)) => {
                body = body.child(div().text_color(style::muted()).child(error.clone()));
            }
            None => {
                body = body.child(div().text_color(style::muted()).child(
                    if reader.target.is_some() {
                        "Loading image…"
                    } else {
                        "Machine is offline"
                    },
                ));
            }
        }
        body
    }
}

fn fetch(
    target: &Target,
    directory: String,
    path: String,
    expanded: bool,
) -> anyhow::Result<Preview> {
    let Reply::Chunk(bytes) = target
        .connect()?
        .call(Command::File(FileCommand::ImagePreview {
            directory,
            path,
            expanded,
        }))?
    else {
        anyhow::bail!("Missing image preview")
    };
    let edge = if expanded {
        INLINE_IMAGE_EDGE
    } else {
        THUMBNAIL_EDGE
    };
    ensure!(
        bytes.len() <= (edge as usize).pow(2) * 5 + 1024,
        "Oversize image preview"
    );
    let (width, height) = crate::pictures::png_size(&bytes, edge)?;
    Ok(Preview {
        image: Arc::new(Image::from_bytes(ImageFormat::Png, bytes)),
        width: u16::try_from(width)?,
        height: u16::try_from(height)?,
    })
}

impl Reader {
    // Each reader decodes one file at a time. A journal update may move or
    // remove the row while the host is reading the file.
    fn load_view(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let Some(view) = self.blocks.get(index).and_then(|b| b.view.as_ref()) else {
            return;
        };
        if self.loading_view.is_some()
            || (if view.expanded {
                view.large.is_some()
            } else {
                view.small.is_some()
            })
        {
            return;
        }
        let path = view.path.clone();
        let expanded = view.expanded;
        let started = std::time::Instant::now();
        let directory = self.page.summary.directory.clone();
        self.loading_view = Some(cx.spawn(async move |this, cx| {
            let request = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { fetch(&target, directory, request, expanded) })
                .await;
            if deck_protocol::profiling() {
                tracing::info!(?expanded, elapsed=?started.elapsed(),ok=result.is_ok(),"received viewed image");
            }
            let _closed = this.update(cx, |reader, cx| {
                reader.loading_view = None;
                if let Some(view) = reader.blocks.get_mut(index).and_then(|b| b.view.as_mut())
                    && view.path == path
                    && (!expanded || view.expanded)
                {
                    let slot = if expanded {
                        &mut view.large
                    } else {
                        &mut view.small
                    };
                    *slot = Some(result.map_err(|error| {
                        tracing::warn!(%error,"loading viewed image");
                        error.to_string()
                    }));
                }
                cx.notify();
            });
        }));
    }

    pub(super) fn open_view(&self, path: String, window: &Window, cx: &mut Context<'_, Self>) {
        let target = self.target.clone();
        let directory = self.page.summary.directory.clone();
        let handle = window.window_handle();
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let target = target.context("Machine is offline")?;
                    let html = Kind::is_html(&path);
                    let Reply::Resolved { path, entry } = target
                        .connect()?
                        .call(Command::File(FileCommand::Resolve { directory, path }))?
                    else {
                        anyhow::bail!("Expected a file")
                    };
                    // Check the canonical destination as well as the displayed
                    // link before handing anything to the local system.
                    if html {
                        ensure!(
                            entry.kind == Kind::Text && Kind::is_html(&path),
                            "Expected an HTML file"
                        );
                    } else {
                        ensure!(
                            entry.kind.preview() && Kind::of(&path) == entry.kind,
                            "Expected a picture, sound, video or PDF"
                        );
                    }
                    Ok::<_, anyhow::Error>((target, path, entry))
                })
                .await;
            let _closed = handle.update(cx, |_, window, cx| match result {
                Ok((target, path, entry)) => {
                    crate::transfers::open_media(target, path, entry.name, entry.size, window, cx);
                }
                // Another window may be active by the time a remote host answers.
                Err(error) => {
                    tracing::error!(%error, "Cannot open file");
                    style::alert("Cannot open file", format!("{error:#}"), window, cx);
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_requests_are_for_image_files_only() {
        for path in [r"C:\work\screen shot.png", "/tmp/view.png", "tmp/local.jpg"] {
            let mut view =
                Viewed::parse(&format!("view_image {}", serde_json::json!({"path":path}))).unwrap();
            assert_eq!(view.path, path);
            view.expanded = true;
            view.large = Some(Err("missing".into()));
            view.collapse();
            assert!(!view.expanded && view.large.is_none());
        }
        for path in [
            "https://example.com/photo.jpg",
            "file:///tmp/invalid.png",
            r"\\server\share\a.png",
            "test.txt",
            "x\n.png",
        ] {
            assert!(
                Viewed::parse(&format!("view_image {}", serde_json::json!({"path":path})))
                    .is_none()
            );
        }
        assert!(Viewed::parse(r#"other {"path":"file.png"}"#).is_none());
    }
}

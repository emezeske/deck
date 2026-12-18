//! Shared document identity, independent reading position on every client.
use crate::{file_ops::Peer, home::style};
use anyhow::bail;
use deck_protocol::{
    SurfaceInfo, SurfaceKind,
    control::{Command, Reply},
    files::FileCommand as Action,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{Sizable as _, button::Button, h_flex, text::TextView, v_flex};
use gpui_kit::{
    ClipboardItem, Context, Image, ImageFormat, ImageSource, IntoElement, ParentElement as _,
    Render, ScrollHandle, SharedString, Styled as _, Window, div, px,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(super) fn supported(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| matches!(ext.to_ascii_lowercase().as_str(), "md" | "markdown"))
}

fn format(path: &str) -> Option<ImageFormat> {
    Some(
        match path
            .split(['#', '?'])
            .next()?
            .rsplit_once('.')?
            .1
            .to_ascii_lowercase()
            .as_str()
        {
            "png" => ImageFormat::Png,
            "jpg" | "jpeg" => ImageFormat::Jpeg,
            "webp" => ImageFormat::Webp,
            "gif" => ImageFormat::Gif,
            "bmp" => ImageFormat::Bmp,
            "tiff" => ImageFormat::Tiff,
            _ => return None,
        },
    )
}

#[derive(Default)]
struct Images {
    loaded: BTreeMap<String, Option<Arc<Image>>>,
    queue: Vec<String>,
    bytes: usize,
}

#[derive(Default)]
struct Page {
    text: SharedString,
    revision: Option<String>,
    modified: bool,
    images: Arc<Mutex<Images>>,
}

pub(super) struct Preview {
    peer: Peer,
    info: SurfaceInfo,
    page: Page,
    scroll: ScrollHandle,
    error: String,
    polling: bool,
    link: Option<deck_protocol::control::Link>,
}

impl Preview {
    pub(super) fn reconnect(&mut self, peer: Peer) {
        self.peer = peer;
        self.link = None;
    }

    pub(super) fn new(peer: Peer, info: SurfaceInfo, _: &mut Context<'_, Self>) -> Self {
        Self {
            peer,
            info,
            page: Page::default(),
            scroll: ScrollHandle::new(),
            error: String::new(),
            polling: false,
            link: None,
        }
    }

    fn poll(&mut self, cx: &mut Context<'_, Self>) {
        if self.polling {
            return;
        }
        self.polling = true;
        let peer = self.peer.clone();
        let surface = self.info.id;
        let known = self.page.revision.clone();
        let images = self.page.images.clone();
        let connection = self.link.take();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut link = match connection {
                        Some(link) => link,
                        None => peer.connect()?,
                    };
                    let page = match link
                        .call(Command::File(Action::Document { surface, known }))?
                    {
                        Reply::Document {
                            revision,
                            text,
                            modified,
                        } => Some(Page {
                            text: text.into(),
                            modified,
                            revision: Some(revision),
                            ..Page::default()
                        }),
                        Reply::Done => {
                            for _ in 0..4 {
                                let Some(name) = images
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .queue
                                    .pop()
                                else {
                                    break;
                                };
                                let Some(format) = format(&name) else {
                                    continue;
                                };
                                let Reply::Chunk(bytes) =
                                    link.call(Command::File(Action::Asset {
                                        surface,
                                        path: name.clone(),
                                    }))?
                                else {
                                    bail!("expected preview image")
                                };
                                let mut cache = images
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                cache.bytes += bytes.len();
                                anyhow::ensure!(cache.bytes <= 32 << 20, "image limit reached");
                                cache
                                    .loaded
                                    .insert(name, Some(Arc::new(Image::from_bytes(format, bytes))));
                            }
                            None
                        }
                        _ => bail!("expected Markdown"),
                    };
                    Ok((link, page))
                })
                .await;
            let delay = if result.is_ok() { 650 } else { 3000 };
            if this
                .update(cx, |this, cx| {
                    match result {
                        Ok((link, page)) => {
                            this.link = Some(link);
                            if let Some(page) = page {
                                this.page = page;
                                this.error.clear();
                            }
                        }
                        Err(error) => this.error = format!("{error:#}"),
                    }
                    cx.notify();
                })
                .is_err()
            {
                return;
            }
            cx.background_executor()
                .timer(Duration::from_millis(delay))
                .await;
            let _closed = this.update(cx, |this, cx| {
                this.polling = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn follow(&self, path: String, cx: &mut Context<'_, Self>) {
        let peer = self.peer.clone();
        let surface = self.info.id;
        cx.spawn(async move |this, cx| {
            let target = peer.target();
            let result = cx
                .background_executor()
                .spawn(async move { peer.call(Action::Follow { surface, path }) })
                .await;
            let _closed = this.update(cx, |this, cx| {
                match result {
                    Ok(Reply::Opened(id)) => crate::open_at(target, Some(id), cx),
                    Ok(_) => this.error = "Expected a file tab".into(),
                    Err(error) => this.error = format!("{error:#}"),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for Preview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let SurfaceKind::Markdown { path } = &self.info.kind else {
            return div().child("Expected Markdown").into_any_element();
        };
        let path = path.clone();
        self.poll(cx);
        let weak = cx.weak_entity();
        let images = self.page.images.clone();
        let document = TextView::markdown("markdown", self.page.text.clone())
            .style(gpui_kit::component::text::TextViewStyle {
                heading_font_size: Some(Arc::new(|level, _| {
                    px(match level {
                        1 => 24.,
                        2 => 20.,
                        3 => 17.,
                        _ => 14.,
                    })
                })),
                ..Default::default()
            })
            .text_size(px(14.))
            .line_height(px(22.))
            .inline_code_style(
                gpui_kit::StyleRefinement::default()
                    .text_color(gpui_kit::rgb(0x00ff_cb70))
                    .bg(gpui_kit::rgb(0x0040_4040))
                    .font_family(crate::grid_view::font_family())
                    .rounded_sm()
                    .px(px(3.)),
            )
            .selectable(true)
            .image_source(move |uri| {
                let name = uri.to_string();
                if format(&name).is_some() && !name.contains(':') && !name.starts_with('/') {
                    let mut cache = images
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(Some(image)) = cache.loaded.get(&name) {
                        return ImageSource::Image(image.clone());
                    }
                    if cache.loaded.len() < 64
                        && cache.bytes < 32 << 20
                        && !cache.loaded.contains_key(&name)
                    {
                        cache.queue.push(name.clone());
                        cache.loaded.insert(name, None);
                    }
                }
                ImageSource::Custom(Arc::new(|_, _| None))
            })
            .on_link_click(move |url, _, _, cx| {
                if url.starts_with("https://") || url.starts_with("http://") {
                    cx.open_url(url);
                } else {
                    let _closed = weak.update(cx, |this, cx| this.follow(url.to_string(), cx));
                }
            })
            .code_block_actions(|block, _, cx| {
                let code = block.code();
                style::icon_button(cx, "copy", IconName::Copy, "Copy code").on_click(
                    move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
                    },
                )
            });
        v_flex()
            .size_full()
            .bg(style::background())
            .text_color(style::foreground())
            .child(
                h_flex()
                    .px_3()
                    .h(px(36.))
                    .gap_2()
                    .border_b_1()
                    .border_color(style::border())
                    .child(div().flex_1().truncate().child(path))
                    .child(if self.page.modified { "Unsaved" } else { "" })
                    .child(
                        Button::new("edit")
                            .small()
                            .outline()
                            .label("Edit")
                            .icon(IconName::Pencil)
                            .tooltip("Edit in Neovim")
                            .on_click(cx.listener(|this, _, _, cx| this.follow(String::new(), cx))),
                    )
                    .child(
                        style::icon_button(cx, "reload", IconName::RefreshCw, "Reload preview")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page.revision = None;
                                cx.notify();
                            })),
                    ),
            )
            .children((!self.error.is_empty()).then(|| div().px_3().child(self.error.clone())))
            .child(style::scrollable(
                "document",
                &self.scroll,
                div().w_full().flex().justify_center().child(
                    div()
                        .w_full()
                        .max_w(px(1150.))
                        .px_5()
                        .py_3()
                        .child(document),
                ),
            ))
            .into_any_element()
    }
}

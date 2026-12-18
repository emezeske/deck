//! Shared document identity, independent reading position on every client.
use crate::{file_ops::Peer, style};
use anyhow::bail;
use deck_protocol::{
    SurfaceInfo,
    control::{Command, Reply},
    files::FileCommand as Action,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::text::TextView;
use gpui_kit::{
    ClipboardItem, Context, Image, ImageFormat, ImageSource, IntoElement, ParentElement as _,
    Render, ScrollHandle, SharedString, StyleRefinement, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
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
    dirty: bool,
    wake: Option<gpui_kit::Task<()>>,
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
            dirty: true,
            wake: None,
            link: None,
        }
    }

    pub(super) fn changed(&mut self, cx: &mut Context<'_, Self>) {
        self.dirty = true;
        self.wake = None;
        cx.notify();
    }

    fn poll(&mut self, cx: &mut Context<'_, Self>) {
        if self.polling || !self.dirty {
            return;
        }
        self.polling = true;
        self.dirty = false;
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
            let _closed = this.update(cx, |this, cx| {
                this.polling = false;
                let delay = match result {
                    Ok((link, page)) => {
                        this.link = Some(link);
                        this.error.clear();
                        if let Some(page) = page {
                            this.page = page;
                            // The next render discovers inline images.
                            100
                        } else if this
                            .page
                            .images
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .queue
                            .is_empty()
                        {
                            // Catch dropped notifications and unsupported filesystems.
                            15000
                        } else {
                            100
                        }
                    }
                    Err(error) => {
                        this.error = format!("{error:#}");
                        3000
                    }
                };
                if !this.dirty {
                    this.wake = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(delay))
                            .await;
                        let _closed = this.update(cx, Self::changed);
                    }));
                }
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
        self.poll(cx);
        let weak = cx.weak_entity();
        let images = self.page.images.clone();
        let body_size = px(14.);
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
                table: StyleRefinement::default()
                    .bg(style::background())
                    .text_size(body_size),
                table_head: StyleRefinement::default().font_weight(gpui_kit::FontWeight::SEMIBOLD),
                table_cell: StyleRefinement::default().px_2().py_1(),
                ..Default::default()
            })
            .text_color(style::foreground())
            .text_size(body_size)
            .line_height(px(22.))
            .inline_code_style(
                StyleRefinement::default()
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
        style::page()
            .when(self.page.modified, |p| {
                p.child(
                    div()
                        .px_3()
                        .text_color(style::muted())
                        .child("Unsaved changes"),
                )
            })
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

//! Shared document identity, independent reading position on every client.
use crate::{file_ops::Peer, reading, style};
use anyhow::bail;
use deck_protocol::{
    SurfaceInfo,
    control::{Command, Reply},
    files::FileCommand as Action,
};
use gpui_kit::{
    Context, Image, ImageFormat, ImageSource, IntoElement, ParentElement as _, Render, Styled as _,
    Window, component::menu::PopupMenuItem, div, prelude::FluentBuilder as _,
};
use reading::Reading;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(super) use crate::links::is_markdown as supported;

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
    revision: Option<String>,
    modified: bool,
    images: Arc<Mutex<Images>>,
}

pub(super) struct Preview {
    peer: Peer,
    info: SurfaceInfo,
    page: Page,
    reading: Reading,
    link_menu: Option<reading::LinkMenu>,
    error: String,
    polling: bool,
    dirty: bool,
    wake: Option<gpui_kit::Task<()>>,
    link: Option<deck_protocol::control::Link>,
}

impl Preview {
    #[cfg(windows)]
    pub(super) fn visible_text(&self, cx: &gpui_kit::App) -> Option<String> {
        let deck_protocol::SurfaceKind::Markdown { path } = &self.info.kind else {
            return None;
        };
        let name = super::dictation::pane_filename(path)?;
        let content = self.reading.visible_text(cx).unwrap_or_default();
        Some(format!("{name}\n{content}"))
    }

    pub(super) fn reconnect(&mut self, peer: Peer) {
        self.peer = peer;
        self.link = None;
    }

    pub(super) fn new(peer: Peer, info: SurfaceInfo, cx: &mut Context<'_, Self>) -> Self {
        Self {
            peer,
            info,
            page: Page::default(),
            reading: Reading::new(cx),
            link_menu: None,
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
                        } => Some((
                            text,
                            Page {
                                modified,
                                revision: Some(revision),
                                ..Page::default()
                            },
                        )),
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
                        if let Some((text, page)) = page {
                            this.reading.replace(&text, cx);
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

    fn link_items(&self, url: &str) -> Vec<PopupMenuItem> {
        let deck_protocol::SurfaceKind::Markdown { path } = &self.info.kind else {
            return Vec::new();
        };
        // Links are relative to the document, not the tab's directory.
        let root = deck_protocol::paths::display_path(&self.info.directory);
        let document = crate::file_ops::join(&root, path);
        let Some((directory, _)) = document.rsplit_once(['/', '\\']) else {
            return Vec::new();
        };
        match crate::links::resolve(url, directory) {
            Some(crate::links::Target::Path { path, .. }) => {
                crate::folders::menu_items(Some(&self.peer.target()), directory, &path)
            }
            _ => Vec::new(),
        }
    }

    fn follow(&mut self, url: &str, _: &mut Window, cx: &mut Context<'_, Self>) {
        if url.starts_with("https://") || url.starts_with("http://") {
            cx.open_url(url);
            return;
        }
        let path = url.to_owned();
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
        let images = self.page.images.clone();
        let document = reading::markdown(&self.reading.text, cx).image_source(move |uri| {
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
        });
        let document = reading::LinkMenu::bind(
            document,
            cx,
            |this| &mut this.link_menu,
            Self::follow,
            Self::link_items,
        );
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
            .child(self.reading.view(document))
            .children(self.link_menu.as_ref().map(reading::LinkMenu::view))
            .into_any_element()
    }
}

//! Attachment cards in the composer and both conversation readers.
use crate::{style, workspace::Target};
use anyhow::{Context as _, ensure};
use deck_protocol::{
    control::{Command, Reply},
    live::{MAX_IMAGES, Picture, THUMBNAIL_EDGE, Thumbnail},
};
use gpui_kit::{
    Context, Div, Image, ImageFormat, ParentElement as _, Styled as _, Task,
    assets::IconName,
    component::{Icon, h_flex},
    div, img, px,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

type Hash = [u8; 32];

#[derive(Default)]
pub(crate) struct Pictures {
    key: Option<String>,
    loaded: BTreeMap<Hash, Option<(String, Arc<Image>)>>,
    loading: Option<Task<()>>,
}

pub(crate) fn png_size(bytes: &[u8], edge: u32) -> anyhow::Result<(u32, u32)> {
    let (width, height) =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png)
            .into_dimensions()
            .context("Invalid preview header")?;
    ensure!(
        width.min(height) > 0 && width.max(height) <= edge,
        "Invalid preview dimensions"
    );
    Ok((width, height))
}

fn fetch(target: &Target, key: String, hashes: &[Hash]) -> anyhow::Result<Vec<Thumbnail>> {
    let Reply::Thumbnails(items) = target.connect()?.call(Command::Thumbnails {
        key,
        hashes: hashes.to_owned(),
    })?
    else {
        anyhow::bail!("Unexpected thumbnail reply");
    };
    ensure!(items.len() <= hashes.len(), "Too many thumbnails");
    for item in &items {
        ensure!(
            hashes.contains(&item.picture.hash)
                && item.picture.name.len() <= 256
                && item.png.len() <= 64 * 1024,
            "Invalid thumbnail"
        );
        png_size(&item.png, THUMBNAIL_EDGE)?;
    }
    Ok(items)
}

impl Pictures {
    pub(crate) fn reconnect(&mut self) {
        self.loading = None;
        self.loaded.retain(|_, item| item.is_some());
    }

    pub(crate) fn insert(&mut self, picture: &Picture, png: Vec<u8>) {
        self.loaded.insert(
            picture.hash,
            Some((
                picture.name.clone(),
                Arc::new(Image::from_bytes(ImageFormat::Png, png)),
            )),
        );
    }

    /// Limit work to one batch in flight. A new journal page can arrive
    /// before it finishes. The next render reconciles the visible set.
    pub(crate) fn sync<T: 'static>(
        &mut self,
        key: &str,
        target: &Target,
        visible: impl Iterator<Item = Hash>,
        access: fn(&mut T) -> &mut Self,
        cx: &mut Context<'_, T>,
    ) {
        if self.key.as_deref() != Some(key) {
            self.loading = None;
            self.loaded.clear();
            self.key = Some(key.to_owned());
        }
        let hashes: BTreeSet<_> = visible.collect();
        self.loaded.retain(|hash, _| hashes.contains(hash));
        if self.loading.is_some() {
            return;
        }
        let missing: Vec<_> = hashes
            .into_iter()
            .filter(|h| !self.loaded.contains_key(h))
            .take(MAX_IMAGES)
            .collect();
        if missing.is_empty() {
            return;
        }
        let target = target.clone();
        let key = key.to_owned();
        self.loading = Some(cx.spawn(async move |this, cx| {
            let requested = missing.clone();
            let result = cx
                .background_executor()
                .spawn(async move { fetch(&target, key, &requested) })
                .await;
            let _closed = this.update(cx, |this, cx| {
                let cache = access(this);
                cache.loading = None;
                for hash in missing {
                    cache.loaded.entry(hash).or_insert(None);
                }
                match result {
                    Ok(items) => {
                        for item in items {
                            cache.insert(&item.picture, item.png);
                        }
                    }
                    Err(error) => tracing::warn!(%error,"loading attachment thumbnails"),
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn card(&self, hash: Option<&Hash>, name: Option<&str>) -> Div {
        let thumbnail = hash.and_then(|hash| self.loaded.get(hash)?.as_ref());
        let label = name
            .or_else(|| thumbnail.map(|(name, _)| name.as_str()))
            .unwrap_or("Image");
        let mut card = h_flex()
            .max_w_full()
            .min_w_0()
            .gap_2()
            .p_1()
            .pr_2()
            .rounded_md()
            .border_1()
            .border_color(style::border());
        let frame = h_flex()
            .flex_none()
            .size(px(34.))
            .justify_center()
            .rounded_sm()
            .overflow_hidden()
            .bg(style::hover());
        card = if let Some((_, image)) = thumbnail {
            card.child(frame.child(img(image.clone()).size_full()))
        } else {
            card.child(
                frame.child(
                    Icon::new(IconName::Image)
                        .size_4()
                        .text_color(style::muted()),
                ),
            )
        };
        card.child(div().min_w_0().truncate().child(label.to_owned()))
    }
}

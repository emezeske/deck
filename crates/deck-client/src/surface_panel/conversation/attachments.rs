use super::{Conversation, drafts::Choice};
use crate::{file_ops::Input, style};
use anyhow::{Context as _, ensure};
use deck_protocol::live::{MAX_DRAFT, MAX_IMAGE_BYTES, MAX_IMAGES, Picture};
use gpui_kit::{
    ClipboardEntry, Context, Div, ParentElement as _, PathPromptOptions, Styled as _, Window,
    assets::IconName,
    component::{Disableable as _, h_flex, input::Paste, v_flex},
    div, px,
};
use std::io::Cursor;

fn encode(data: &[u8]) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    ensure!(data.len() <= 20 * 1024 * 1024, "Image exceeds 20 MiB");
    let reader = || image::ImageReader::new(Cursor::new(data)).with_guessed_format();
    let (w, h) = reader()?.into_dimensions()?;
    ensure!(
        (1..=32_000_000).contains(&(u64::from(w) * u64::from(h))),
        "Image exceeds 32 megapixels"
    );
    let mut reader = reader()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(192 * 1024 * 1024);
    reader.limits(limits);
    let picture = reader.decode()?;
    let mut output = Cursor::new(Vec::new());
    picture.write_to(&mut output, image::ImageFormat::Png)?;
    ensure!(
        output.get_ref().len() <= MAX_IMAGE_BYTES,
        "PNG exceeds 5 MiB"
    );
    let edge = deck_protocol::live::THUMBNAIL_EDGE;
    let mut thumbnail = Cursor::new(Vec::new());
    // The thumbnail filter sums 16-bit samples in u32. A block from a
    // panoramic image can exceed that range. Keep the upload lossless.
    let picture = if picture.color().bytes_per_pixel() > picture.color().channel_count() {
        image::DynamicImage::ImageRgba8(picture.into_rgba8())
    } else {
        picture
    };
    picture
        .thumbnail(edge, edge)
        .write_to(&mut thumbnail, image::ImageFormat::Png)?;
    Ok((output.into_inner(), thumbnail.into_inner()))
}

impl Conversation {
    pub(in crate::surface_panel) fn insert_paths(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> anyhow::Result<()> {
        ensure!(
            !self.sending && self.answering.is_none(),
            "Wait for the prompt to be available"
        );
        ensure!(self.fits(text.len(), cx), "Draft exceeds 128 KiB");
        self.input.update(cx, |input, cx| {
            input.replace(text, window, cx);
            input.focus(window, cx);
        });
        self.edited(window, cx);
        Ok(())
    }

    pub(super) fn pick(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        let panel = self.panel.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let Some(paths) = picker.await?? else {
                    return Ok::<_, anyhow::Error>(());
                };
                let paths = paths
                    .into_iter()
                    .map(|p| {
                        p.into_os_string()
                            .into_string()
                            .map_err(|_| anyhow::anyhow!("File name is not UTF-8"))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
                panel.update_in(cx, |panel, window, cx| {
                    panel.dropped(Input::Desktop(paths), window, cx);
                })?;
                Ok(())
            }
            .await;
            if let Err(error) = result {
                let _closed = this.update(cx, |this, cx| {
                    this.error = format!("{error:#}");
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn fits(&self, length: usize, cx: &gpui_kit::App) -> bool {
        let input = self.input.read(cx);
        input
            .value()
            .len()
            .saturating_sub(input.selected_range().len())
            .saturating_add(length)
            <= MAX_DRAFT
    }

    pub(super) fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        for entry in item.into_entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    cx.stop_propagation();
                    let bytes = image.bytes;
                    self.decode(
                        move || Ok(vec![("Screenshot.png".into(), bytes)]),
                        window,
                        cx,
                    );
                    return;
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    cx.stop_propagation();
                    let result = super::super::browser::external_input(&paths, cx);
                    match result {
                        Ok(input) => {
                            let panel = self.panel.clone();
                            window.defer(cx, move |window, cx| {
                                let _closed =
                                    panel.update(cx, |panel, cx| panel.dropped(input, window, cx));
                            });
                        }
                        Err(error) => {
                            self.error = format!("{error:#}");
                            cx.notify();
                        }
                    }
                    return;
                }
                ClipboardEntry::String(value) => {
                    if !self.fits(value.text.len(), cx) {
                        cx.stop_propagation();
                        self.error = "Paste exceeds the 128 KiB draft limit".into();
                        cx.notify();
                        return;
                    }
                }
            }
        }
    }

    pub(in crate::surface_panel) fn attach_images(
        &mut self,
        input: Input,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.decode(
            move || {
                ensure!(
                    input.paths().len() <= MAX_IMAGES,
                    "Attach up to four images"
                );
                input.pictures()
            },
            window,
            cx,
        );
    }

    fn decode(
        &mut self,
        read: impl FnOnce() -> anyhow::Result<Vec<(String, Vec<u8>)>> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.sync.decoding || self.sending || self.answering.is_some() {
            self.error = "Wait for the composer to be ready".into();
            cx.notify();
            return;
        }
        self.sync.decoding = true;
        self.error.clear();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut pictures = vec![];
                    let mut size = 0;
                    for (name, bytes) in read()? {
                        let (png, preview) =
                            encode(&bytes).with_context(|| format!("Attaching {name}"))?;
                        size += png.len();
                        ensure!(size <= MAX_IMAGE_BYTES, "Screenshots exceed 5 MiB");
                        let picture = Picture {
                            name,
                            hash: *blake3::hash(&png).as_bytes(),
                        };
                        pictures.push((picture, png, preview));
                    }
                    Ok::<_, anyhow::Error>(pictures)
                })
                .await;
            let _closed = this.update_in(cx, |this, window, cx| {
                this.sync.decoding = false;
                let buffer = &mut this.sync.buffer;
                match result {
                    Ok(items)
                        if items.iter().map(|(_, bytes, _)| bytes.len()).sum::<usize>()
                            + buffer.uploads.values().map(Vec::len).sum::<usize>()
                            > MAX_IMAGE_BYTES =>
                    {
                        this.error = "Screenshots exceed 5 MiB".into();
                    }
                    Ok(items) if items.len() + buffer.local.images.len() <= MAX_IMAGES => {
                        for (picture, data, preview) in items {
                            if !buffer.local.images.iter().any(|i| i.hash == picture.hash) {
                                #[cfg(windows)]
                                this.voice.invalidate();
                                this.pictures.insert(&picture, preview);
                                buffer.uploads.insert(picture.hash, data);
                                buffer.local.images.push(picture);
                            }
                        }
                        this.schedule_save(window, cx);
                    }
                    Ok(_) => this.error = "Attach up to four images".into(),
                    Err(error) => this.error = format!("{error:#}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn attachments(&self, window: &mut Window, cx: &mut Context<'_, Self>) -> Div {
        let mut controls = v_flex().gap_1();
        let buffer = &self.sync.buffer;
        if let Some(remote) = &buffer.conflict {
            let expected = Some(remote.revision);
            let mut preview = remote.text.clone();
            for image in &remote.images {
                preview.push_str("\n[");
                preview.push_str(&image.name);
                preview.push(']');
            }
            controls = controls
                .child(
                    h_flex()
                        .gap_1()
                        .flex_wrap()
                        .child("Draft changed elsewhere")
                        .child(div().flex_1())
                        .child(style::outlined(cx, "combine").label("Keep both").on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.resolve(expected, Choice::Both, window, cx);
                            }),
                        ))
                        .child(
                            style::outlined(cx, "use-shared")
                                .label("Use shared")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.resolve(expected, Choice::Shared, window, cx);
                                })),
                        )
                        .child(
                            style::outlined(cx, "keep-local")
                                .label("Keep mine")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.resolve(expected, Choice::Local, window, cx);
                                })),
                        ),
                )
                .child(style::capped(
                    "shared-draft",
                    px(100.),
                    div().child(if preview.is_empty() {
                        "Shared draft is empty".to_owned()
                    } else {
                        preview
                    }),
                    window,
                    cx,
                ));
        } else if let Some(error) = &self.sync.problem {
            controls = controls.child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_color(style::error())
                            .child(error.clone()),
                    )
                    .child(
                        style::outlined(cx, "retry-save")
                            .label("Save draft")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.resolve(None, Choice::Local, window, cx);
                            })),
                    ),
            );
        }
        let mut row = h_flex().flex_wrap().gap_1();
        if self.sync.decoding {
            row = row.child("Attaching…");
        }
        for (index, picture) in buffer.local.images.iter().enumerate() {
            let hash = picture.hash;
            row = row.child(
                self.pictures
                    .card(Some(&hash), Some(&picture.name))
                    .pr_1()
                    .child(
                        style::icon_button(
                            cx,
                            ("remove-image", index),
                            IconName::X,
                            "Remove image",
                        )
                        .disabled(self.sending)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                #[cfg(windows)]
                                this.voice.invalidate();
                                let buffer = &mut this.sync.buffer;
                                buffer.local.images.retain(|i| i.hash != hash);
                                buffer.trim_uploads();
                                this.schedule_save(window, cx);
                            },
                        )),
                    ),
            );
        }
        controls.child(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_thumbnail_uses_eight_bit_samples() {
        let image = image::ImageBuffer::from_pixel(8, 8, image::Luma([60001u16]));
        let mut source = Cursor::new(Vec::new());
        image
            .write_to(&mut source, image::ImageFormat::Png)
            .unwrap();
        let (encoded, thumbnail) = encode(source.get_ref()).unwrap();
        assert_eq!(
            image::load_from_memory(&encoded).unwrap().to_luma16(),
            image
        );
        assert_eq!(
            image::load_from_memory(&thumbnail).unwrap().color(),
            image::ColorType::Rgba8
        );
    }

    #[test]
    fn pasted_pixels_round_trip_and_invalid_images_are_refused() {
        let image = image::RgbaImage::from_pixel(3, 7, image::Rgba([50, 90, 120, 200]));
        let mut source = Cursor::new(Vec::new());
        image
            .write_to(&mut source, image::ImageFormat::Png)
            .unwrap();
        let (encoded, thumbnail) = encode(source.get_ref()).unwrap();
        let preview = image::load_from_memory(&thumbnail).unwrap();
        assert_eq!(preview.height(), deck_protocol::live::THUMBNAIL_EDGE);
        assert!(preview.width() < preview.height());
        assert_eq!(image::load_from_memory(&encoded).unwrap().to_rgba8(), image);
        assert!(encode(&encoded[..20]).is_err());
        assert!(encode(b"not an image").is_err());
    }
}

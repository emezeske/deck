//! Only the detached owner writes attachments. A viewer can upload bytes
//! or refer to a picture by hash, never ask the host to open a path.
use super::{Owner, runtime::lock};
use anyhow::{Context as _, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use deck_protocol::{
    live::{
        Draft, DraftWrite, Edit, MAX_IMAGE_BYTES, MAX_IMAGES, Page, Picture, THUMBNAIL_EDGE,
        Thumbnail,
    },
    paths,
};
use image::DynamicImage;
use std::{
    fs,
    io::Read as _,
    path::{Path, PathBuf},
};

#[derive(Default, serde::Deserialize, serde::Serialize)]
pub(super) struct SavedDraft<T = Draft> {
    #[serde(flatten)]
    draft: T,
    #[serde(default)]
    unconfirmed: bool,
}

impl SavedDraft {
    pub(super) fn into_driver(
        self,
        launch: &super::Launch,
        interactive: bool,
    ) -> anyhow::Result<super::Driver> {
        let mut driver = super::Driver::new(launch.clone(), self.draft, interactive);
        driver.verify_edit(launch, driver.draft())?;
        if self.unconfirmed {
            super::runtime::notice(
                &mut driver,
                "Draft restored. Check whether the agent received it before resending.",
            )?;
        }
        Ok(driver)
    }
}

fn save(path: &Path, draft: &Draft, unconfirmed: bool) -> anyhow::Result<()> {
    paths::write_atomically(
        path,
        &serde_json::to_vec(&SavedDraft { draft, unconfirmed })?,
    )
}

fn file(folder: &Path, picture: &Picture) -> PathBuf {
    folder.join(format!("{}.png", blake3::Hash::from_bytes(picture.hash)))
}

pub(super) fn folder(host: &Path, provider: &str, conversation: &str) -> PathBuf {
    let key = blake3::hash(conversation.as_bytes()).to_hex();
    host.join("drafts").join(provider).join(key.as_str())
}

fn sent(folder: &Path, hash: [u8; 32]) -> PathBuf {
    folder
        .join("thumbnails")
        .join(blake3::Hash::from_bytes(hash).to_hex().as_str())
}

fn preview(path: &Path, hash: [u8; 32]) -> anyhow::Result<Option<Thumbnail>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 64 * 1024, "Oversize thumbnail");
    let item: Thumbnail = postcard::from_bytes(&bytes).context("Invalid thumbnail")?;
    ensure!(item.picture.hash == hash, "Damaged thumbnail");
    Ok(Some(item))
}

/// Only serve sent thumbnails or current draft images for this conversation.
/// Neither a provider path nor a filename from the viewer is a file to open.
pub(crate) fn thumbnails(
    host: &Path,
    key: &str,
    hashes: &[[u8; 32]],
) -> anyhow::Result<Vec<Thumbnail>> {
    ensure!(hashes.len() <= MAX_IMAGES, "Too many thumbnails");
    let (provider, conversation) = key.split_once(':').context("Invalid conversation key")?;
    ensure!(
        matches!(provider, "claude" | "codex")
            && !conversation.is_empty()
            && conversation.len() <= 256,
        "Invalid conversation key"
    );
    let folder = folder(host, provider, conversation);
    let mut result = Vec::new();
    let mut draft = None;
    for &hash in hashes {
        let target = sent(&folder, hash);
        if let Some(item) = preview(&target, hash)? {
            result.push(item);
            continue;
        }
        let saved: &Draft = match &draft {
            Some(saved) => saved,
            None => draft.insert(Owner::saved(&folder.join("draft.json"))?.draft),
        };
        let picture = saved.images.iter().find(|p| p.hash == hash);
        if let Some(picture) = picture
            && let Some(mut item) = preview(&file(&folder, picture).with_extension("thumb"), hash)?
        {
            item.picture.clone_from(picture);
            result.push(item);
        } else if let Some(item) = preview(&target, hash)? {
            // The owner can publish the thumbnail and clear the draft
            // between our first lookup and opening the draft files.
            result.push(item);
        } else if let Some(picture) = picture {
            // Older owners saved only the full PNG.
            result.push(thumbnail(picture, &read(&folder, picture)?)?);
        }
    }
    Ok(result)
}

/// Only inline PNG bytes identify a Deck upload. Never fetch URLs or paths
/// supplied by a transcript.
pub(crate) fn image_hash(data: &str) -> Option<String> {
    if data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let bytes = STANDARD.decode(data).ok()?;
    bytes
        .starts_with(b"\x89PNG\r\n\x1a\n")
        .then(|| blake3::hash(&bytes).to_hex().to_string())
}

fn read(folder: &Path, picture: &Picture) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    fs::File::open(file(folder, picture))
        .context("Draft image missing, attach it again")?
        .take(u64::try_from(MAX_IMAGE_BYTES)? + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_IMAGE_BYTES && blake3::hash(&bytes).as_bytes() == &picture.hash,
        "Draft image damaged"
    );
    Ok(bytes)
}

fn thumbnail(picture: &Picture, bytes: &[u8]) -> anyhow::Result<Thumbnail> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let info = decoder
        .read_header_info()
        .context("Expected a PNG screenshot")?;
    ensure!(
        (1..=32_000_000).contains(&(u64::from(info.width) * u64::from(info.height))),
        "Image exceeds 32 megapixels"
    );
    let mut reader = decoder.read_info()?;
    ensure!(
        reader.info().animation_control.is_none(),
        "Expected a static screenshot"
    );
    // Decode once during validation. Eight-bit samples bound the frame
    // to four bytes per pixel even for 16-bit uploads.
    let mut pixels = vec![0; reader.output_buffer_size().context("Invalid PNG size")?];
    let frame = reader.next_frame(&mut pixels)?;
    reader.finish()?;
    let (width, height) = (frame.width, frame.height);
    let image = match frame.color_type {
        png::ColorType::Grayscale => {
            image::GrayImage::from_raw(width, height, pixels).map(DynamicImage::ImageLuma8)
        }
        png::ColorType::GrayscaleAlpha => {
            image::GrayAlphaImage::from_raw(width, height, pixels).map(DynamicImage::ImageLumaA8)
        }
        png::ColorType::Rgb => {
            image::RgbImage::from_raw(width, height, pixels).map(DynamicImage::ImageRgb8)
        }
        png::ColorType::Rgba => {
            image::RgbaImage::from_raw(width, height, pixels).map(DynamicImage::ImageRgba8)
        }
        png::ColorType::Indexed => None,
    }
    .context("Invalid PNG pixels")?;
    let mut png = std::io::Cursor::new(Vec::new());
    image
        .thumbnail(THUMBNAIL_EDGE, THUMBNAIL_EDGE)
        .write_to(&mut png, image::ImageFormat::Png)?;
    Ok(Thumbnail {
        picture: picture.clone(),
        png: png.into_inner(),
    })
}

fn discard(folder: &Path, old: &[Picture], current: &Draft) {
    for image in old {
        if current.images.iter().any(|m| m.hash == image.hash) {
            continue;
        }
        let path = file(folder, image);
        for path in [path.with_extension("thumb"), path] {
            if let Err(error) = fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error,"removing unused draft image");
            }
        }
    }
}

impl Owner {
    pub(super) fn compose(&self, mut edit: Edit) -> anyhow::Result<Box<Page>> {
        let folder = self.path.parent().context("missing draft folder")?;
        let old = {
            let driver = lock(&self.driver)?;
            driver.verify_edit(&edit.launch, &edit.draft)?;
            driver.draft().clone()
        };
        let mut uploads = std::mem::take(&mut edit.uploads);
        ensure!(uploads.len() <= MAX_IMAGES, "Too many uploads");
        let text_only =
            edit.submit.is_none() && uploads.is_empty() && edit.draft.images == old.images;
        let mut total = 0;
        let mut encoded = Vec::new();
        let mut pending = Vec::new();
        let mut previews = Vec::new();
        for (index, picture) in edit.draft.images.iter().enumerate() {
            // Text autosaves do not need to read or decode the same screenshots.
            if text_only {
                break;
            }
            ensure!(
                !edit.draft.images[..index]
                    .iter()
                    .any(|p| p.hash == picture.hash),
                "Duplicate image"
            );
            let uploaded = uploads
                .iter()
                .position(|bytes| blake3::hash(bytes).as_bytes() == &picture.hash);
            let bytes = if let Some(i) = uploaded {
                uploads.swap_remove(i)
            } else {
                ensure!(
                    old.images.contains(picture),
                    "Image no longer attached, add it again"
                );
                read(folder, picture)?
            };
            total += bytes.len();
            ensure!(total <= MAX_IMAGE_BYTES, "Screenshots exceed 5 MiB");
            let path = file(folder, picture);
            let cache = path.with_extension("thumb");
            let target = sent(folder, picture.hash);
            // Native transcripts identify images only by content. Sending
            // identical pixels under a new name must not rename old posts.
            let publish = edit.submit.is_some() && !target.try_exists()?;
            if uploaded.is_some() || publish {
                let item = if uploaded.is_none()
                    && let Some(mut item) = preview(&cache, picture.hash)?
                {
                    item.picture.clone_from(picture);
                    item
                } else {
                    thumbnail(picture, &bytes)?
                };
                let data = postcard::to_stdvec(&item)?;
                if uploaded.is_some() {
                    pending.push((cache, data.clone()));
                }
                if publish {
                    previews.push((target, data));
                }
            }
            if edit.submit.is_some() {
                encoded.push(STANDARD.encode(&bytes));
            }
            if uploaded.is_some() {
                pending.push((path, bytes));
            }
        }
        ensure!(uploads.is_empty(), "Unreferenced image upload");
        let candidate = edit.draft.clone();
        let result = (|| {
            for (path, bytes) in pending {
                paths::write_atomically(&path, &bytes)?;
            }
            let path = self.path.clone();
            let submitted = candidate.images.clone();
            lock(&self.driver)?.compose(
                edit,
                move |draft, write| {
                    if write == DraftWrite::Accepted {
                        for (target, bytes) in &previews {
                            paths::write_atomically(target, bytes)?;
                        }
                    }
                    save(&path, draft, write == DraftWrite::Unconfirmed)?;
                    // Until acknowledgement the recovery draft references
                    // these images, even though viewers see an empty editor.
                    if write == DraftWrite::Accepted {
                        discard(
                            path.parent().context("missing draft folder")?,
                            &submitted,
                            draft,
                        );
                    }
                    Ok(())
                },
                |command, turn| {
                    self.adapter
                        .as_ref()
                        .context("no native conversation")?
                        .command(command, turn, encoded)
                },
            )
        })();
        match &result {
            Ok(_) => discard(folder, &old.images, &candidate),
            Err(_) => discard(folder, &candidate.images, lock(&self.driver)?.draft()),
        }
        result.map(Box::new)
    }

    /// Codex assigns a new thread on restart until the first turn. Carry
    /// the draft forward before replacing the tab's pristine marker.
    pub(super) fn inherit(&mut self, previous: &Self) -> anyhow::Result<()> {
        let saved = Self::saved(&previous.path)?;
        if saved.draft == Draft::default() {
            return Ok(());
        }
        ensure!(
            lock(&self.driver)?.draft() == &Draft::default(),
            "new thread already has a draft"
        );
        let old = previous.path.parent().context("missing draft folder")?;
        let new = self.path.parent().context("missing draft folder")?;
        for picture in &saved.draft.images {
            let bytes = read(old, picture)?;
            let target = file(new, picture);
            let source = file(old, picture);
            if let Some(item) = preview(&source.with_extension("thumb"), picture.hash)? {
                paths::write_atomically(
                    &target.with_extension("thumb"),
                    &postcard::to_stdvec(&item)?,
                )?;
            }
            paths::write_atomically(&target, &bytes)?;
        }
        save(&self.path, &saved.draft, saved.unconfirmed)?;
        *lock(&self.driver)? = saved.into_driver(&self.launch, true)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::live::{Adapter, Arc, Decision, Driver, Launch, Mutex, Provider};
    use deck_protocol::live::{Action, AgentAction, Request, Submission, VERSION};

    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    struct Recorder;

    impl Adapter for Recorder {
        fn start(&mut self, _: Arc<Mutex<Driver>>) -> anyhow::Result<()> {
            Ok(())
        }
        fn command(
            &self,
            command: AgentAction,
            turn: Option<String>,
            images: Vec<String>,
        ) -> anyhow::Result<()> {
            assert_eq!(
                command,
                AgentAction::Send {
                    text: "new".into(),
                    selection: None
                }
            );
            assert_eq!(turn, None);
            assert_eq!(images, [PIXEL]);
            Ok(())
        }
        fn answer(&mut self, _: u64, _: Decision) -> anyhow::Result<()> {
            panic!()
        }
    }

    #[test]
    fn recovery_keeps_the_latest_edit_and_image_until_provider_acceptance() {
        let root = tempfile::tempdir().unwrap();
        let launch = Launch {
            provider: Provider::Codex,
            conversation: "one".into(),
            generation: "a".into(),
        };
        let open = || Owner::open(root.path(), launch.clone(), Some(Box::new(Recorder))).unwrap();
        let bytes = STANDARD.decode(PIXEL).unwrap();
        let picture = Picture {
            name: "shot.png".into(),
            hash: *blake3::hash(&bytes).as_bytes(),
        };
        for truncated in [&bytes[..24], &bytes[..bytes.len() - 8]] {
            assert!(thumbnail(&picture, truncated).is_err());
        }
        let mut edit = Edit {
            launch: launch.clone(),
            draft: Draft {
                revision: 0,
                text: "new".into(),
                images: vec![picture.clone()],
            },
            submit: Some(Submission {
                revision: 0,
                selection: None,
            }),
            uploads: vec![bytes.clone()],
        };
        let mut owner = open();
        let path = file(owner.path.parent().unwrap(), &picture);
        let published = sent(owner.path.parent().unwrap(), picture.hash);
        let cache = path.with_extension("thumb");
        let mut invalid = edit.clone();
        invalid.uploads.push(bytes.clone());
        assert!(owner.compose(invalid).is_err());
        assert!(!published.exists() && !cache.exists());
        let receipt = owner.compose(edit.clone()).unwrap();
        assert!(!published.exists() && cache.exists());
        let previews = thumbnails(root.path(), "codex:one", &[picture.hash]).unwrap();
        assert_eq!(previews[0].picture, picture);
        assert!(previews[0].png.len() < 64 * 1024);
        assert_eq!(
            thumbnails(root.path(), "codex:another", &[picture.hash]).unwrap(),
            vec![]
        );
        assert!(thumbnails(root.path(), "../:one", &[picture.hash]).is_err());
        assert!(thumbnails(root.path(), "codex:one", &[picture.hash; MAX_IMAGES + 1]).is_err());
        assert_eq!(
            receipt.state.unwrap().draft,
            Draft {
                revision: 1,
                ..Draft::default()
            }
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let mut racing = edit.clone();
        racing.draft.revision = 1;
        racing.submit = None;
        racing.draft.images.clear();
        racing.uploads.clear();
        assert!(owner.compose(racing).is_err());
        drop(owner);
        owner = open();
        let mut next = Owner::reserve(
            root.path(),
            Launch {
                conversation: "next".into(),
                ..launch.clone()
            },
            true,
        )
        .unwrap();
        next.inherit(&owner).unwrap();
        assert!(Owner::saved(&next.path).unwrap().unconfirmed);
        assert_eq!(read(next.path.parent().unwrap(), &picture).unwrap(), bytes);
        assert_eq!(
            thumbnails(root.path(), "codex:next", &[picture.hash]).unwrap(),
            previews
        );
        drop(next);
        let page = owner
            .handle(Request {
                version: VERSION,
                action: Action::Read { after: None },
            })
            .unwrap();
        assert!(
            deck_protocol::live::messages(&page.entries)
                .iter()
                .any(|m| m.text.contains("before resending"))
        );
        edit.draft.revision = 2;
        assert_eq!(page.state.unwrap().draft, edit.draft);
        edit.uploads.clear();
        owner.compose(edit.clone()).unwrap();
        lock(&owner.driver)
            .unwrap()
            .finish_submission(false)
            .unwrap();
        edit.draft.revision = 4;
        assert_eq!(lock(&owner.driver).unwrap().draft(), &edit.draft);
        assert!(!published.exists());
        drop(owner);
        // A draft saved by an older owner still has its original PNG.
        fs::remove_file(&cache).unwrap();
        assert_eq!(
            thumbnails(root.path(), "codex:one", &[picture.hash]).unwrap(),
            previews
        );
        owner = open();
        owner.compose(edit).unwrap();
        lock(&owner.driver)
            .unwrap()
            .finish_submission(true)
            .unwrap();
        assert!(!path.exists());
        assert!(published.exists() && !cache.exists());
        assert_eq!(
            thumbnails(root.path(), "codex:one", &[picture.hash]).unwrap(),
            previews
        );
        drop(owner);
        assert_eq!(
            lock(&open().driver).unwrap().draft(),
            &Draft {
                revision: 5,
                ..Draft::default()
            }
        );
    }
}

//! Only the detached owner resolves attachments. A viewer can upload bytes
//! or refer to a picture in this draft, never ask the owner to open a path.
use super::{Owner, runtime::lock};
use anyhow::{Context as _, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use deck_protocol::{
    live::{Draft, Edit, MAX_IMAGE_BYTES, MAX_IMAGES, Page, Picture},
    paths,
};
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

fn validate(bytes: &[u8]) -> anyhow::Result<()> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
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
    // Validate the compressed data and end marker without allocating a full frame.
    while reader.next_row()?.is_some() {}
    reader.finish()?;
    Ok(())
}

fn discard(folder: &Path, old: &[Picture], current: &Draft) {
    for image in old {
        if !current.images.iter().any(|m| m.hash == image.hash)
            && let Err(error) = fs::remove_file(file(folder, image))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error,"removing unused draft image");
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
            if uploaded.is_some() {
                validate(&bytes)?;
            }
            if edit.submit.is_some() {
                encoded.push(STANDARD.encode(&bytes));
            }
            if uploaded.is_some() {
                pending.push((file(folder, picture), bytes));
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
                move |draft, unconfirmed| {
                    save(&path, draft, unconfirmed)?;
                    // Until acknowledgement the recovery draft references
                    // these images, even though viewers see an empty editor.
                    if !unconfirmed && draft.images.is_empty() {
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
        for picture in &saved.draft.images {
            let bytes = read(
                previous.path.parent().context("missing draft folder")?,
                picture,
            )?;
            paths::write_atomically(
                &file(self.path.parent().context("missing draft folder")?, picture),
                &bytes,
            )?;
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
        for truncated in [&bytes[..24], &bytes[..bytes.len() - 8]] {
            assert!(validate(truncated).is_err());
        }
        let picture = Picture {
            name: "shot.png".into(),
            hash: *blake3::hash(&bytes).as_bytes(),
        };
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
        let receipt = owner.compose(edit.clone()).unwrap();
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
        drop(owner);
        owner = open();
        owner.compose(edit).unwrap();
        lock(&owner.driver)
            .unwrap()
            .finish_submission(true)
            .unwrap();
        assert!(!path.exists());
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

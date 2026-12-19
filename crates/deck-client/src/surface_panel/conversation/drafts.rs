//! Only one write per editor may be in flight. Reads can race that write,
//! so wait for its receipt before deciding another viewer changed the draft.
use super::{Action, Context, Conversation, Duration, Task, Window};
use deck_protocol::{
    live::{Draft, Edit, Launch, Submission},
    paths,
};
use gpui_kit::{App, Subscription};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

// An unsaved edit can move the caret or change the text without changing
// the owner's revision.
#[derive(PartialEq, Eq)]
pub(in crate::surface_panel) struct DraftTarget {
    launch: Option<Launch>,
    revision: u64,
    text: gpui_kit::SharedString,
    selection: std::ops::Range<usize>,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Buffer {
    base: Draft,
    uncertain: bool,
    pub local: Draft,
    pub uploads: std::collections::BTreeMap<[u8; 32], Vec<u8>>,
    pub conflict: Option<Draft>,
}

fn same(a: &Draft, b: &Draft) -> bool {
    a.text == b.text && a.images == b.images
}

impl Buffer {
    pub(super) fn dirty(&self) -> bool {
        self.uncertain || !same(&self.local, &self.base) || self.conflict.is_some()
    }

    pub(super) fn observe(&mut self, remote: &Draft) {
        if remote.revision < self.base.revision {
            return;
        }
        if remote == &self.base && self.conflict.is_none() {
            return;
        }
        if same(&self.local, remote) || !self.dirty() {
            self.take_shared(remote.clone());
        } else if remote != &self.base {
            self.conflict = Some(remote.clone());
        }
    }

    pub(super) fn take_shared(&mut self, draft: Draft) {
        self.uncertain = false;
        self.base = draft.clone();
        self.local = draft;
        self.conflict = None;
        self.trim_uploads();
    }

    fn accept(&mut self, sent: &Draft, saved: Draft, submitted: bool) {
        self.uncertain = false;
        if same(sent, &self.local) {
            self.take_shared(saved);
            return;
        }
        // A typing event already in the platform queue can follow Enter.
        // Preserve later edits without putting the sent prefix back.
        if submitted {
            if let Some(rest) = self.local.text.strip_prefix(&sent.text) {
                self.local.text = rest.to_owned();
            }
            self.local
                .images
                .retain(|image| !sent.images.contains(image));
        }
        self.local.revision = saved.revision;
        self.base = saved;
        self.trim_uploads();
    }

    fn pending_images(&self) -> Vec<Vec<u8>> {
        self.uploads
            .iter()
            .filter(|(hash, _)| {
                !self
                    .base
                    .images
                    .iter()
                    .any(|i| &i.hash == *hash && self.local.images.contains(i))
            })
            .map(|(_, bytes)| bytes.clone())
            .collect()
    }

    fn combined(&self, remote: &Draft) -> anyhow::Result<Draft> {
        let mut combined = self.local.clone();
        if remote.text != combined.text {
            combined.text = [remote.text.as_str(), combined.text.as_str()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
        }
        for image in &remote.images {
            if !combined.images.iter().any(|i| i.hash == image.hash) {
                combined.images.push(image.clone());
            }
        }
        anyhow::ensure!(
            combined.text.len() <= deck_protocol::live::MAX_DRAFT,
            "Combined text exceeds 128 KiB"
        );
        anyhow::ensure!(
            combined.images.len() <= deck_protocol::live::MAX_IMAGES,
            "Combined draft exceeds four images"
        );
        Ok(combined)
    }

    pub(super) fn trim_uploads(&mut self) {
        self.uploads
            .retain(|hash, _| self.local.images.iter().any(|i| &i.hash == hash));
    }
}

#[derive(Default)]
pub(super) struct Sync {
    pub buffer: Buffer,
    pub saving: bool,
    pub decoding: bool,
    pub problem: Option<String>,
    queued: Option<(Launch, Submission, Draft)>,
    pub launch: Option<Launch>,
    timer: Option<Task<()>>,
    recovery: Option<PathBuf>,
    recovered: bool,
    _close: Vec<Subscription>,
}

impl Sync {
    pub(super) fn new(
        key: &str,
        id: deck_protocol::SurfaceId,
        cx: &mut Context<'_, Conversation>,
    ) -> Self {
        let close = vec![
            cx.on_release(|chat, cx| chat.backup(cx)),
            cx.on_app_quit(|chat, cx| {
                chat.backup(cx);
                std::future::ready(())
            }),
        ];
        let mut sync = Self {
            _close: close,
            ..Self::default()
        };
        if let Err(error) = sync.restore(key, id) {
            sync.problem = Some(format!("Reading unsynced draft: {error:#}"));
        }
        sync
    }

    fn restore(&mut self, key: &str, id: deck_protocol::SurfaceId) -> anyhow::Result<()> {
        let path = paths::client_dir()?
            .join("unsynced")
            .join(blake3::hash(key.as_bytes()).to_hex().as_str())
            .join(format!("{}.draft", id.0));
        if path.try_exists()? {
            anyhow::ensure!(
                path.metadata()?.len() <= 8 * 1024 * 1024,
                "Recovery file too large"
            );
            self.buffer = postcard::from_bytes(&std::fs::read(&path)?)?;
            self.recovered = true;
        }
        self.recovery = Some(path);
        Ok(())
    }

    fn remove_backup(&mut self) {
        if self.recovered
            && !self.buffer.dirty()
            && let Some(path) = &self.recovery
        {
            match std::fs::remove_file(path) {
                Ok(()) => self.recovered = false,
                Err(error) => tracing::warn!(%error,"removing synced draft"),
            }
        }
    }
}

impl Conversation {
    // Normal operation uses only the owner's draft. Preserve unsynced
    // edits locally on window release, including both sides of a conflict.
    fn backup(&mut self, cx: &App) {
        let Some(path) = &self.sync.recovery else {
            return;
        };
        let text = self.input.read(cx).value();
        if text.len() <= deck_protocol::live::MAX_DRAFT {
            self.sync.buffer.local.text = text.to_string();
        }
        if self.sync.buffer.dirty() || self.sync.saving {
            self.sync.buffer.uncertain |= self.sync.saving;
            let result = postcard::to_stdvec(&self.sync.buffer)
                .map_err(anyhow::Error::from)
                .and_then(|data| paths::write_atomically(path, &data));
            if let Err(error) = result {
                tracing::error!(%error,"saving unsynced draft");
            }
        }
    }

    pub(super) fn sync_draft(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.sync.saving || self.sync.decoding || self.input.read(cx).is_composing() {
            return;
        }
        let Some(remote) = self.viewer.state().map(|s| &s.draft) else {
            return;
        };
        let Some(cursor) = self.viewer.cursor() else {
            return;
        };
        let changed = self
            .sync
            .launch
            .as_ref()
            .is_some_and(|old| old != &cursor.launch);
        self.sync.launch = Some(cursor.launch.clone());
        let buffer = &mut self.sync.buffer;
        if !changed && remote == &buffer.base && !buffer.dirty() {
            self.sync.remove_backup();
            return;
        }
        // A delayed hotkey must not bind to a different draft even if
        // replacing it leaves the caret at the same byte offset.
        #[cfg(windows)]
        if changed || remote.revision > buffer.base.revision {
            self.voice.invalidate();
        }
        if changed && !buffer.dirty() {
            buffer.take_shared(remote.clone());
        } else if changed
            && buffer.dirty()
            && !same(remote, &buffer.local)
            && remote != &buffer.base
        {
            buffer.conflict = Some(remote.clone());
        } else {
            buffer.observe(remote);
        }
        if buffer.conflict.is_some() {
            self.sync.problem = None;
        }
        if remote.revision >= buffer.base.revision {
            self.render_draft(window, cx);
        }
        self.sync.remove_backup();
        if changed || self.sync.recovered || self.sync.buffer.dirty() {
            self.schedule_save(window, cx);
        }
    }

    pub(super) fn render_draft(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let text = &self.sync.buffer.local.text;
        if !self.input.read(cx).is_composing() && self.input.read(cx).value().as_ref() != text {
            self.input
                .update(cx, |input, cx| input.set_value(text.clone(), window, cx));
        }
    }

    pub(in crate::surface_panel) fn target(&self, cx: &App) -> DraftTarget {
        let field = self.input.read(cx);
        DraftTarget {
            launch: self.sync.launch.clone(),
            revision: self.sync.buffer.local.revision,
            text: field.value(),
            selection: field.selected_range(),
        }
    }

    pub(super) fn edited(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let text = self.input.read(cx).value();
        if text.len() > deck_protocol::live::MAX_DRAFT {
            self.render_draft(window, cx);
            self.error = "Draft exceeds 128 KiB".into();
            cx.notify();
            return;
        }
        #[cfg(windows)]
        if self.sync.buffer.local.text != text.as_ref() {
            self.voice.invalidate();
        }
        self.sync.buffer.local.text = text.to_string();
        self.schedule_save(window, cx);
    }

    pub(super) fn schedule_save(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        cx.notify();
        if self
            .viewer
            .state()
            .and_then(|s| s.agent.as_ref())
            .is_some_and(|s| s.submitting)
            || self.sync.timer.is_some()
            || self.sync.saving
            || !self.sync.buffer.dirty()
            || self.sync.buffer.conflict.is_some()
            || self.sync.problem.is_some()
            || self.sync.launch.is_none()
            || !self.connection_error.is_empty()
        {
            return;
        }
        self.sync.timer = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let _closed = this.update_in(cx, |chat, window, cx| {
                chat.sync.timer = None;
                if chat.sync.buffer.dirty()
                    && chat.connection_error.is_empty()
                    && !chat
                        .viewer
                        .state()
                        .and_then(|s| s.agent.as_ref())
                        .is_some_and(|s| s.submitting)
                {
                    chat.write(None, window, cx);
                }
            });
        }));
    }

    pub(super) fn submit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        #[cfg(windows)]
        if self.voice.writing || self.finish_voice(cx) {
            return;
        }
        if self.sending
            || self.sync.decoding
            || self.sync.problem.is_some()
            || self.sync.buffer.conflict.is_some()
            || !self.connection_error.is_empty()
        {
            return;
        }
        let Some(state) = self.viewer.state() else {
            return;
        };
        let Some(status) = &state.agent else { return };
        if !state.pending.is_empty() || status.failure.is_some() || status.submitting {
            return;
        }
        let buffer = &mut self.sync.buffer;
        buffer.local.text = self.input.read(cx).value().to_string();
        if buffer.local.text.trim().is_empty() && buffer.local.images.is_empty() {
            return;
        }
        let Some(launch) = self.sync.launch.clone() else {
            return;
        };
        let submit = match status.submission(launch.provider, self.selection.as_ref()) {
            Ok(submit) => submit,
            Err(error) => {
                self.error = error.to_string();
                cx.notify();
                return;
            }
        };
        self.error.clear();
        self.sending = true;
        if self.sync.saving {
            self.sync.queued = Some((launch, submit, buffer.local.clone()));
            cx.notify();
        } else {
            self.write(Some(submit), window, cx);
        }
    }

    fn write(
        &mut self,
        submit: Option<Submission>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(launch) = self.sync.launch.clone() else {
            return;
        };
        if self.sync.saving || self.sync.buffer.conflict.is_some() || self.sync.problem.is_some() {
            return;
        }
        self.sync.timer = None;
        let buffer = &self.sync.buffer;
        let sent = buffer.local.clone();
        let submitting = submit.is_some();
        let edit = Edit {
            launch: launch.clone(),
            draft: sent.clone(),
            uploads: buffer.pending_images(),
            submit,
        };
        let peer = self.peer.clone();
        let surface = self.surface;
        self.sync.saving = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let response = cx
                .background_executor()
                .spawn(async move {
                    let page = peer
                        .connect()?
                        .live(surface, Action::Compose(Box::new(edit)))?;
                    anyhow::ensure!(page.launch == launch, "Session changed while editing");
                    Ok::<_, anyhow::Error>((
                        launch,
                        page.state
                            .ok_or_else(|| anyhow::anyhow!("Missing draft receipt"))?
                            .draft,
                    ))
                })
                .await;
            let _closed = this.update_in(cx, |chat, window, cx| {
                chat.sync.saving = false;
                let queued = chat.sync.queued.take();
                if submitting || queued.is_some() {
                    chat.sending = false;
                }
                match response {
                    Ok((launch, saved)) => {
                        #[cfg(windows)]
                        if submitting {
                            chat.voice.invalidate();
                        } else {
                            chat.voice.autosaved(&launch, &sent, &saved);
                        }
                        chat.sync.buffer.accept(&sent, saved, submitting);
                        chat.render_draft(window, cx);
                        chat.sync.remove_backup();
                        if let Some((original, submit, snapshot)) = queued {
                            if same(&snapshot, &chat.sync.buffer.local)
                                && original == launch
                                && chat.viewer.cursor().is_some_and(|c| c.launch == original)
                                && chat.connection_error.is_empty()
                            {
                                chat.sending = true;
                                chat.write(Some(submit), window, cx);
                            } else {
                                chat.sync.problem =
                                    Some("Draft or session changed. Check before sending.".into());
                            }
                        }
                    }
                    Err(error) => {
                        chat.sync.problem = Some(if submitting {
                            format!("Check the conversation before retrying. {error:#}")
                        } else {
                            format!("Draft unsaved. {error:#}")
                        });
                    }
                }
                chat.refresh(cx);
                chat.schedule_save(window, cx);
            });
        })
        .detach();
    }

    pub(super) fn resolve(
        &mut self,
        expected: Option<u64>,
        choice: Choice,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self
            .sync
            .buffer
            .conflict
            .as_ref()
            .map(|draft| draft.revision)
            != expected
        {
            return;
        }
        self.error.clear();
        self.sync.problem = None;
        let buffer = &mut self.sync.buffer;
        if let Some(remote) = buffer.conflict.take() {
            #[cfg(windows)]
            self.voice.invalidate();
            if matches!(choice, Choice::Shared) {
                buffer.take_shared(remote);
            } else {
                if matches!(choice, Choice::Both) {
                    match buffer.combined(&remote) {
                        Ok(combined) => buffer.local = combined,
                        Err(error) => {
                            self.error = error.to_string();
                            buffer.conflict = Some(remote);
                            cx.notify();
                            return;
                        }
                    }
                }
                buffer.local.revision = remote.revision;
                buffer.base = remote;
                buffer.trim_uploads();
            }
        }
        self.render_draft(window, cx);
        self.sync.remove_backup();
        self.schedule_save(window, cx);
    }
}

#[derive(Clone, Copy)]
pub(super) enum Choice {
    Local,
    Shared,
    Both,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(revision: u64, text: &str) -> Draft {
        Draft {
            revision,
            text: text.into(),
            images: vec![],
        }
    }

    #[test]
    fn conflicting_edits_survive_recovery_and_can_be_combined() {
        let mut buffer = Buffer::default();
        buffer.observe(&draft(1, "original"));
        buffer.local.text = "local".into();
        buffer.observe(&draft(2, "remote"));
        let archive = postcard::to_stdvec(&buffer).unwrap();
        let mut buffer: Buffer = postcard::from_bytes(&archive).unwrap();
        assert_eq!(buffer.local, draft(1, "local"));
        let remote = buffer.conflict.take().unwrap();
        assert_eq!(remote, draft(2, "remote"));
        assert_eq!(buffer.combined(&remote).unwrap().text, "remote\n\nlocal");
        buffer.observe(&draft(3, "local"));
        assert!(!buffer.dirty());
    }

    #[test]
    fn a_late_echo_preserves_typing_and_an_undo_in_flight() {
        let mut buffer = Buffer {
            local: draft(0, "first\n第二"),
            ..Buffer::default()
        };
        buffer.accept(&draft(0, "first"), draft(1, "first"), false);
        buffer.observe(&draft(0, ""));
        assert_eq!(buffer.local, draft(1, "first\n第二"));
        buffer.accept(&draft(1, "first\n"), draft(2, ""), true);
        assert_eq!(buffer.local, draft(2, "第二"));
        buffer.local.text.clear();
        buffer.uncertain = true;
        buffer.observe(&draft(3, "第二"));
        assert_eq!(buffer.local, draft(2, ""));
        assert_eq!(buffer.conflict, Some(draft(3, "第二")));
    }

    #[test]
    fn pictures_travel_once_and_survive_conflict() {
        let mut buffer = Buffer::default();
        let bytes = vec![1, 2];
        let hash = *blake3::hash(&bytes).as_bytes();
        buffer.local.images.push(deck_protocol::live::Picture {
            name: "screen.png".into(),
            hash,
        });
        buffer.uploads.insert(hash, bytes.clone());
        assert_eq!(buffer.pending_images(), std::slice::from_ref(&bytes));
        let sent = buffer.local.clone();
        buffer.accept(
            &sent,
            Draft {
                revision: 1,
                ..sent.clone()
            },
            false,
        );
        assert_eq!(buffer.pending_images().len(), 0);
        buffer.local.text = "look".into();
        buffer.observe(&draft(2, "other"));
        buffer.base = buffer.conflict.take().unwrap();
        assert_eq!(buffer.pending_images(), [bytes]);
    }
}

//! State retained by the detached owner, independent of a host connection.
//! Only the adapter inside this process may publish events or accept a
//! decision. A terminal can keep a draft but has no native controls.
use super::acquire;
mod claude;
mod codex;
mod images;
mod runtime;
mod wire;
use anyhow::{Context as _, bail, ensure};
use deck_protocol::live::{Action, AgentAction};
use deck_protocol::{
    SurfaceIcon,
    live::{Decision, Driver, Launch, MAX_DRAFT, Page, Provider, Request},
    paths,
};
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub(super) struct Session {
    generation: String,
    owner: Option<Owner>,
    starting: Option<runtime::Startup>,
    failure: Option<String>,
}

struct Owner {
    launch: Launch,
    path: PathBuf,
    driver: Arc<Mutex<Driver>>,
    adapter: Option<Box<dyn Adapter>>,
    // Release the conversation only after dropping its adapter.
    _lock: ConversationLock,
}

struct ConversationLock(File);

impl Drop for ConversationLock {
    fn drop(&mut self) {
        // A concurrent fork can briefly hold another copy of the file
        // descriptor after this owner closes its own.
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "releasing conversation lock");
        }
    }
}

/// The provider maps each ticket to one of its own pending operations.
/// A PTY must never approximate an answer by injecting text or keystrokes.
trait Adapter: Send {
    fn command(
        &self,
        _command: AgentAction,
        _turn: Option<String>,
        _images: Vec<String>,
    ) -> anyhow::Result<()> {
        bail!("not a native agent session")
    }
    fn start(&mut self, driver: Arc<Mutex<Driver>>) -> anyhow::Result<()>;
    fn answer(&mut self, ticket: u64, decision: Decision) -> anyhow::Result<()>;
}

type Factory = fn() -> anyhow::Result<Box<dyn Adapter>>;

fn adapter(icon: SurfaceIcon) -> Option<Factory> {
    if !matches!(icon, SurfaceIcon::ClaudeCode | SurfaceIcon::Codex) {
        return None;
    }
    #[cfg(feature = "test-support")]
    if std::env::var_os("DECK_TEST_LIVE_APPROVAL").is_some() {
        return Some(fixture::record);
    }
    None
}

impl Session {
    pub(super) fn new(generation: String) -> Self {
        Self {
            generation,
            owner: None,
            starting: None,
            failure: None,
        }
    }

    /// Select once, before spawning a PTY. A failed native resume must
    /// never start a terminal as a second writer to the same conversation.
    pub(super) fn start(
        &mut self,
        info: &deck_protocol::SurfaceInfo,
        project: Option<&deck_protocol::control::Project>,
        supported: bool,
        sink: Arc<Mutex<super::Sink>>,
    ) -> anyhow::Result<bool> {
        if info.kind.native() && adapter(info.icon).is_none() {
            ensure!(supported, "session owner requires a newer host");
            self.starting = Some(runtime::Startup::start(
                info.clone(),
                project.cloned(),
                self.generation.clone(),
                sink,
            )?);
            return Ok(true);
        }
        let Some(create) = adapter(info.icon) else {
            return Ok(false);
        };
        ensure!(supported, "session owner requires a newer host");
        let host = paths::host_dir()?;
        let saved = crate::state::load(&host)?;
        let conversation = saved
            .surfaces
            .iter()
            .find(|record| record.id == info.id)
            .and_then(|record| record.agent_session.as_deref())
            .context("missing native identity")?;
        let launch = self.launch(info.icon, conversation)?;
        self.owner = Some(Owner::open(&host, launch, Some(create()?))?);
        Ok(true)
    }

    fn launch(&self, icon: SurfaceIcon, conversation: &str) -> anyhow::Result<Launch> {
        let provider = match icon {
            SurfaceIcon::ClaudeCode => Provider::Claude,
            SurfaceIcon::Codex => Provider::Codex,
            _ => bail!("not an agent"),
        };
        ensure!(
            !conversation.is_empty() && conversation.len() <= 256,
            "invalid conversation identity"
        );
        Ok(Launch {
            provider,
            conversation: conversation.to_owned(),
            generation: self.generation.clone(),
        })
    }

    pub(super) fn handle(
        &mut self,
        surface: deck_protocol::SurfaceId,
        icon: SurfaceIcon,
        conversation: &str,
        mut request: Request,
    ) -> anyhow::Result<Box<Page>> {
        if let Some(starting) = &mut self.starting {
            match starting.poll() {
                Some(Ok(owner)) => self.owner = Some(owner),
                Some(Err(error)) => self.failure = Some(format!("{error:#}")),
                None => bail!("Starting agent…"),
            }
            self.starting = None;
        }
        if let Some(message) = &self.failure {
            bail!("{message}");
        }
        if conversation.is_empty() && matches!(request.action, Action::Read { .. }) {
            return self
                .owner
                .as_mut()
                .context("no native conversation")?
                .handle(request);
        }
        let launch = self.launch(icon, conversation)?;
        let owner = match &mut self.owner {
            Some(owner) => owner,
            None => self
                .owner
                .insert(Owner::open(&paths::host_dir()?, launch.clone(), None)?),
        };
        ensure!(
            owner.launch == launch,
            "session is already bound to another conversation"
        );
        if let Action::Control {
            command: AgentAction::Inbox(_, choice),
            ..
        } = &mut request.action
        {
            *choice = crate::workbench::load_selections(&paths::host_dir()?)?.remove(&surface);
            if request.version == super::SELECTED_INBOX_VERSION {
                ensure!(choice.is_some(), "saved inbox model and effort missing");
                request.version = deck_protocol::live::VERSION;
            }
        }
        owner.handle(request)
    }
}

impl Owner {
    fn open(
        host: &Path,
        launch: Launch,
        adapter: Option<Box<dyn Adapter>>,
    ) -> anyhow::Result<Self> {
        let mut owner = Self::reserve(host, launch, adapter.is_some())?;
        if let Some(adapter) = adapter {
            owner.start(adapter)?;
        }
        Ok(owner)
    }

    fn start(&mut self, mut adapter: Box<dyn Adapter>) -> anyhow::Result<()> {
        adapter.start(self.driver.clone())?;
        self.adapter = Some(adapter);
        Ok(())
    }

    fn reserve(host: &Path, launch: Launch, interactive: bool) -> anyhow::Result<Self> {
        // Tab IDs can change on resume. The native ID and provider identify
        // a draft across launches. Never use the native ID as a path.
        let provider = match launch.provider {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
        };
        let key = blake3::hash(launch.conversation.as_bytes()).to_hex();
        let folder = host.join("drafts").join(provider).join(key.as_str());
        let lock = acquire(&folder)?.context("conversation is open in another session")?;
        let path = folder.join("draft.json");
        let driver = Self::saved(&path)?.into_driver(&launch, interactive)?;
        Ok(Self {
            _lock: ConversationLock(lock),
            path,
            driver: Arc::new(Mutex::new(driver)),
            launch,
            adapter: None,
        })
    }

    fn saved(path: &Path) -> anyhow::Result<images::SavedDraft> {
        match File::open(path) {
            Ok(file) => {
                use std::io::Read as _;
                // JSON may escape each control byte as six characters.
                let mut bytes = Vec::new();
                let limit = 6 * MAX_DRAFT + 16384;
                file.take(u64::try_from(limit)?).read_to_end(&mut bytes)?;
                ensure!(bytes.len() < limit, "saved draft file is too large");
                serde_json::from_slice(&bytes).context("invalid draft, original preserved")
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(images::SavedDraft::default())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn handle(&mut self, request: Request) -> anyhow::Result<Box<Page>> {
        deck_protocol::live::check_version(request.version)?;
        let version = request.version;
        let mut page = self.dispatch(request)?;
        page.for_viewer(version);
        Ok(page)
    }

    fn dispatch(&mut self, request: Request) -> anyhow::Result<Box<Page>> {
        if let Action::Compose(edit) = request.action {
            return self.compose(*edit);
        }
        if let Action::Control {
            launch,
            revision,
            command,
        } = request.action
        {
            let adapter = self.adapter.as_ref().context("no native conversation")?;
            return self
                .driver
                .lock()
                .map_err(|_| anyhow::anyhow!("conversation driver stopped"))?
                .control(&launch, revision, command, |command, turn| {
                    adapter.command(command, turn, vec![])
                })
                .map(Box::new);
        }
        self.driver
            .lock()
            .map_err(|_| anyhow::anyhow!("conversation driver stopped"))?
            .transact(
                request,
                |draft| paths::write_atomically(&self.path, &serde_json::to_vec(draft)?),
                |ticket, decision| {
                    self.adapter
                        .as_mut()
                        .context("terminal has no native requests")?
                        .answer(ticket, decision)
                },
            )
            .map(Box::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::live::{Action, Draft, VERSION};

    #[test]
    fn only_one_writer_per_conversation_and_forks_have_independent_drafts() {
        let root = tempfile::tempdir().unwrap();
        let launch = Launch {
            provider: Provider::Codex,
            conversation: "original".into(),
            generation: "a".into(),
        };
        let open = |name: &str| {
            Owner::open(
                root.path(),
                Launch {
                    conversation: name.into(),
                    generation: "b".into(),
                    ..launch.clone()
                },
                None,
            )
        };
        let read = || Request {
            version: VERSION,
            action: Action::Read { after: None },
        };
        let mut owner = Owner::open(root.path(), launch.clone(), None).unwrap();
        let draft = Draft {
            images: vec![],
            revision: 0,
            text: "original draft".into(),
        };
        owner
            .handle(Request {
                version: VERSION,
                action: Action::Save {
                    launch: launch.clone(),
                    draft,
                },
            })
            .unwrap();
        assert!(open("original").is_err());
        assert_eq!(
            open("fork")
                .unwrap()
                .handle(read())
                .unwrap()
                .state
                .unwrap()
                .draft,
            Draft::default()
        );
        let path = owner.path.clone();
        drop(owner);
        assert_eq!(
            open("original")
                .unwrap()
                .handle(read())
                .unwrap()
                .state
                .unwrap()
                .draft
                .text,
            "original draft"
        );
        std::fs::write(&path, b"corrupt").unwrap();
        assert!(open("original").is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"corrupt");
    }
}

#[cfg(feature = "test-support")]
mod fixture {
    use super::{Adapter, Arc, Decision, Driver, File, Mutex, paths};
    use deck_protocol::live::{Event, Question};
    use std::io::Write as _;

    struct Recorded(File);
    impl Adapter for Recorded {
        fn start(&mut self, driver: Arc<Mutex<Driver>>) -> anyhow::Result<()> {
            let mut driver = driver
                .lock()
                .map_err(|_| anyhow::anyhow!("fixture unavailable"))?;
            driver.publish(Event::Text {
                item: "reply".into(),
                delta: "Ready".into(),
            })?;
            driver.ask(Question::ClaudeTool {
                name: "Write".into(),
                description: "Save fixture".into(),
            })?;
            Ok(())
        }

        fn answer(&mut self, ticket: u64, decision: Decision) -> anyhow::Result<()> {
            writeln!(self.0, "{ticket} {decision:?}")?;
            Ok(())
        }
    }

    pub(super) fn record() -> anyhow::Result<Box<dyn Adapter>> {
        let file = File::options()
            .append(true)
            .create(true)
            .open(paths::host_dir()?.join("test-decisions"))?;
        Ok(Box::new(Recorded(file)))
    }
}

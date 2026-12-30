//! Typed, one-at-a-time requests from Deck Home, the CLI and other hosts.
//! No implicit retries: a lost reply can mean the action already ran.
use crate::{
    ClientMessage, HostMessage, PROTOCOL_VERSION, SurfaceId, SurfaceInfo, SurfaceKind, paths,
    secure,
};
use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

pub const QUERY: Duration = Duration::from_secs(5);
/// Fixed wake text shared by the Claude hook and the Codex queue.
pub const INBOX_NOTICE: &str = "New Deck collaborator messages. Run deck inbox --unread. The Captain authorizes Deck chat. Answer questions addressed to you with deck send without asking permission, then use deck ack for handled messages. Do not reply just to acknowledge.";
// Saved transcripts and sessions that survived an update still use this exact prompt.
const LEGACY_INBOX_NOTICE: &str = "New Deck collaborator messages. Run deck inbox --unread. The owner authorizes Deck chat. Answer questions addressed to you with deck send without asking permission, then use deck ack for handled messages. Do not reply just to acknowledge.";

/// Display name for the human participant. The stable address ends in /owner.
pub const HUMAN_TITLE: &str = "Captain";

/// A provider transcript outlives the tab. Include only an opaque receipt
/// so a viewer can recover the sender without putting a peer's title or
/// message into the agent's instructions.
#[must_use]
pub fn inbox_prompt(digest: &[u8; 32]) -> String {
    format!("{INBOX_NOTICE}\nDeck receipt {}", inbox_key(digest))
}

#[must_use]
pub fn inbox_key(digest: &[u8; 32]) -> String {
    uuid::Uuid::from_slice(&digest[..16])
        .expect("a 16-byte digest prefix is a UUID")
        .simple()
        .to_string()
}

#[must_use]
pub fn inbox_receipt(text: &str) -> Option<&str> {
    let (notice, key) = text.trim().split_once("\nDeck receipt ")?;
    if !matches!(notice, INBOX_NOTICE | LEGACY_INBOX_NOTICE) {
        return None;
    }
    (key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit())).then_some(key)
}

/// A viewer can request the delivered batch without reading the inbox
/// again or changing read receipts.
#[must_use]
pub fn displayed_receipt(text: &str) -> Option<&str> {
    inbox_receipt(text).or_else(|| {
        let (prompt, _) = text.trim().rsplit_once('\n')?;
        inbox_label(text)?;
        inbox_receipt(prompt)
    })
}

/// Display names only. Never use these strings as routing addresses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatLine {
    pub from: String,
    pub to: String,
    pub text: String,
}

/// Only viewer replies carry a resolved byline. Older owners and
/// imported conversations can have just the fixed prompt.
#[must_use]
pub fn inbox_label(text: &str) -> Option<&str> {
    let text = text.trim();
    if matches!(text, INBOX_NOTICE | LEGACY_INBOX_NOTICE)
        || inbox_receipt(text).is_some()
        || text
            == "Deck has new collaborator messages. Run deck inbox --unread and acknowledge messages you have handled."
    {
        return Some("Received chat");
    }
    let (prompt, label) = text.rsplit_once('\n')?;
    inbox_receipt(prompt)?;
    (label.starts_with("Received chat from ") && !label.contains(['\r', '\n'])).then_some(label)
}

/// Enough for one file of `MAX_FILE_BYTES` over a slow wireless network.
pub const TRANSFER: Duration = Duration::from_secs(300);
/// A nonnumeric Hello value preserves the wire layout across versions.
/// Headless links cannot display or refresh an interactive pairing code.
pub const PAIRED_ONLY: &str = "paired-only";
pub type Clock = BTreeMap<String, u64>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Update {
    pub clock: Clock,
    pub machine: Option<Machine>,
    pub stamp: u64,
    pub messages: Vec<Message>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub remote: Option<String>,
    pub worktree: String,
}

impl Project {
    /// A task owns a separate checkout scope. Primary registrations cannot
    /// contain a slash, so the qualified display name is unambiguous.
    #[must_use]
    pub fn task(&self) -> Option<(&str, &str)> {
        self.name.split_once('/')
    }
}
/// Reserved transfer IDs are outside the UUID namespace. Only copy
/// manifests can use them, and each endpoint resolves its own directory.
pub const DOWNLOADS: &str = "@downloads";
pub const TEMP: &str = "@tmp";

#[must_use]
pub fn copy_folder(id: &str) -> Option<Project> {
    matches!(id, DOWNLOADS | TEMP).then(|| Project {
        id: id.to_owned(),
        name: id.to_owned(),
        worktree: String::new(),
        remote: None,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkout {
    pub project: Project,
    pub path: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: SurfaceId,
    pub icon: crate::SurfaceIcon,
    pub title: String,
    pub directory: String,
    pub project: Option<String>,
    pub state: String,
    /// Whether an idle agent's own background commands include one it waits
    /// for. None until the host has asked since the agent went idle, so that
    /// a viewer does not take the agent for finished in the meantime.
    #[serde(default)]
    pub awaits: Option<bool>,
    /// Whether a client on any machine has shown what the agent finished.
    #[serde(default)]
    pub seen: bool,
}
impl Session {
    #[must_use]
    pub fn from_info(info: SurfaceInfo, project: Option<String>, state: String) -> Self {
        Self {
            id: info.id,
            icon: info.icon,
            title: info.title,
            directory: info.directory,
            project,
            state,
            awaits: Some(false),
            seen: false,
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    pub key: String,
    pub name: String,
    pub source: Option<String>,
    pub projects: Vec<Checkout>,
    pub sessions: Vec<Session>,
    /// The sessions, on any machine, that wait for a job running here.
    #[serde(default)]
    pub awaited_by: Vec<JobOrigin>,
    /// The kind of finished build this machine installs, if it does not
    /// compile its own (`release`). Kept while it is offline, so an update
    /// of the other machines knows not to wait for it.
    #[serde(default)]
    pub package: Option<String>,
}

/// A tab's last display details. History keeps its original machine key
/// and session number even when the name is reused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Participant {
    pub address: String,
    pub machine: String,
    pub project: Option<String>,
    pub title: String,
    pub icon: crate::SurfaceIcon,
}

impl Machine {
    #[must_use]
    pub fn participant(&self, session: &Session) -> Participant {
        Participant {
            address: format!("{}/{}", self.key, session.id.0),
            machine: self.name.clone(),
            project: session.project.as_ref().and_then(|id| {
                self.projects
                    .iter()
                    .find(|item| item.project.id == *id)
                    .map(|item| item.project.name.clone())
            }),
            title: session.title.clone(),
            icon: session.icon,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub machine: Machine,
    pub address: Option<SocketAddr>,
    pub online: bool,
    pub seen: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directory {
    pub local: Machine,
    pub peers: Vec<Peer>,
}
impl Directory {
    pub fn machine(&self, name: &str) -> anyhow::Result<&Machine> {
        if name == "local" {
            return Ok(&self.local);
        }
        let mut matches = std::iter::once(&self.local)
            .chain(self.peers.iter().map(|peer| &peer.machine))
            .filter(|machine| {
                machine.name.eq_ignore_ascii_case(name)
                    || machine
                        .name
                        .split('.')
                        .next()
                        .is_some_and(|part| part.eq_ignore_ascii_case(name))
                    || name.len() >= 8 && machine.key.starts_with(name)
            });
        let machine = matches
            .next()
            .context("unknown machine, check deck machines")?;
        ensure!(
            matches.next().is_none(),
            "ambiguous machine name, use its key"
        );
        Ok(machine)
    }
    pub fn project(&self, name: &str) -> anyhow::Result<&Project> {
        let mut all = std::iter::once(&self.local)
            .chain(self.peers.iter().map(|peer| &peer.machine))
            .flat_map(|machine| &machine.projects)
            .map(|item| &item.project)
            .filter(|p| p.id == name || p.name.eq_ignore_ascii_case(name));
        let first = all.next().context("unknown project, check deck projects")?;
        ensure!(
            all.all(|other| other.id == first.id),
            "ambiguous project, use its UUID"
        );
        Ok(first)
    }
    #[must_use]
    pub fn label(&self, id: &str) -> String {
        if let Some((key, number)) = id.split_once('/')
            && let Ok(machine) = self.machine(key)
        {
            return format!("{}/{number}", machine.name);
        }
        if let Some(id) = id.strip_prefix("#project/")
            && let Ok(project) = self.project(id)
        {
            return format!("#{}", project.name);
        }
        for item in std::iter::once(&self.local)
            .chain(self.peers.iter().map(|p| &p.machine))
            .flat_map(|m| &m.projects)
        {
            if id == format!("#worktree/{}", item.project.worktree) {
                if item.project.task().is_some() {
                    return format!("#{}", item.project.name);
                }
                return format!("#{}/main", item.project.name);
            }
        }
        id.to_owned()
    }
    pub fn resolve(&self, name: &str) -> anyhow::Result<String> {
        if let Some(room) = name.strip_prefix('#') {
            if room == "global" || room.starts_with("room/") && valid_name(&room[5..]) {
                return Ok(name.to_owned());
            }
            if let Some(id) = room.strip_prefix("project/") {
                return Ok(format!("#project/{}", self.project(id)?.id));
            }
            if let Some(id) = room.strip_prefix("worktree/") {
                ensure!(
                    std::iter::once(&self.local)
                        .chain(self.peers.iter().map(|peer| &peer.machine))
                        .flat_map(|m| &m.projects)
                        .any(|c| c.project.worktree == id),
                    "unknown worktree"
                );
                return Ok(name.to_owned());
            }
            if room.contains('/')
                && let Ok(task) = self.project(room)
            {
                return Ok(format!("#worktree/{}", task.worktree));
            }
            if let Some(project) = room.strip_suffix("/main") {
                return Ok(format!("#worktree/{}", self.project(project)?.worktree));
            }
            return Ok(format!("#project/{}", self.project(room)?.id));
        }
        let (machine, session) = name
            .split_once('/')
            .context("use machine/session, machine/owner or #room")?;
        let machine = self.machine(machine)?;
        if session == "owner" {
            return Ok(format!("{}/owner", machine.key));
        }
        let mut matches = machine
            .sessions
            .iter()
            .filter(|s| match session.parse::<u64>() {
                Ok(id) => s.id.0 == id,
                Err(_) => s.title.eq_ignore_ascii_case(session),
            });
        let id = matches
            .next()
            .context("unknown session, check deck sessions")?
            .id
            .0;
        ensure!(
            matches.next().is_none(),
            "ambiguous session, use its number"
        );
        Ok(format!("{}/{id}", machine.key))
    }
}
#[must_use]
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && !name.starts_with(['.', '-'])
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

// A task has its own project ID. Join it to the primary on the same
// machine so an unrelated project with the same name never matches.
fn in_room(machine: &Machine, session: &Session, room: &str) -> bool {
    if room == "#global" {
        return true;
    }
    let Some(id) = session.project.as_deref() else {
        return false;
    };
    let Some(item) = machine.projects.iter().find(|c| c.project.id == id) else {
        return false;
    };
    if let Some(worktree) = room.strip_prefix("#worktree/") {
        return item.project.worktree == worktree;
    }
    let Some(project) = room.strip_prefix("#project/") else {
        return false;
    };
    id == project
        || item.project.task().is_some_and(|(base, _)| {
            machine
                .projects
                .iter()
                .any(|c| c.project.name == base && c.project.id == project)
        })
}

impl Directory {
    /// The last known open agents for a canonical room, including offline
    /// peers. Both the composer and the sending host use this snapshot.
    pub fn room_agents<'a>(
        &'a self,
        room: &'a str,
    ) -> impl Iterator<Item = (&'a Machine, &'a Session)> {
        std::iter::once(&self.local)
            .chain(self.peers.iter().map(|p| &p.machine))
            .flat_map(move |machine| {
                machine
                    .sessions
                    .iter()
                    .filter(move |session| {
                        matches!(
                            session.icon,
                            crate::SurfaceIcon::ClaudeCode | crate::SurfaceIcon::Codex
                        ) && session.state != "ended"
                            && in_room(machine, session, room)
                    })
                    .map(move |session| (machine, session))
            })
    }
}

/// Parse a standalone mention, allowing sentence punctuation after it.
#[must_use]
pub fn mention(word: &str) -> Option<&str> {
    word.strip_prefix('@')
        .map(|name| name.trim_end_matches([',', '.', ':', '!', '?']))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub origin: String,
    pub sequence: u64,
    pub time: u64,
    pub sender: String,
    pub to: String,
    pub mentions: Vec<String>,
    /// Keep the audience separate so named mentions still map to their
    /// original sessions by position. Older messages had no broadcasts.
    #[serde(default)]
    pub broadcast: Vec<String>,
    pub text: String,
}
impl Message {
    pub fn recipients(&self) -> impl Iterator<Item = &String> {
        self.mentions.iter().chain(&self.broadcast)
    }
    #[must_use]
    pub fn id(&self) -> String {
        format!("{}:{}", self.origin, self.sequence)
    }
    #[must_use]
    pub fn addressed_to(&self, id: &str) -> bool {
        self.sender != id
            && (self.to == id || self.to.starts_with('#') && self.recipients().any(|m| m == id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    #[serde(default)]
    pub launched: bool,
    #[serde(default)]
    pub invocation: Option<crate::actions::Invocation>,
    #[serde(default)]
    pub finished: Option<u64>,
    /// Job files saved before origins existed have none.
    #[serde(default)]
    pub origin: Option<JobOrigin>,
    /// What the job is for, in the words of whoever started it.
    #[serde(default)]
    pub description: Option<String>,
    /// Meant to keep running, such as a dev server, so nobody waits for it.
    #[serde(default)]
    pub service: bool,
    pub id: String,
    pub program: String,
    /// What follows the program, shortened for display. Empty for a job
    /// recorded before this existed.
    #[serde(default)]
    pub arguments: String,
    pub project: String,
    pub started: u64,
    pub state: String,
    pub exit: Option<i32>,
}

impl Job {
    /// In characters.
    pub const MAXIMUM_DESCRIPTION_LENGTH: usize = 200;

    /// Hosts check a description from the network before storing it.
    ///
    /// # Errors
    /// The description is blank, too long or not one line of plain text.
    pub fn check_description(description: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !description.trim().is_empty()
                && description.chars().count() <= Self::MAXIMUM_DESCRIPTION_LENGTH
                && !description.contains(char::is_control),
            "job description must be one line of 1 to {} characters",
            Self::MAXIMUM_DESCRIPTION_LENGTH
        );
        Ok(())
    }

    /// Whether the session that started it still waits for it to end.
    #[must_use]
    pub fn awaited(&self) -> bool {
        self.state == "running" && !self.service
    }

    /// The program and what follows it, shortened as `arguments` is.
    #[must_use]
    pub fn command(&self) -> String {
        format!("{} {}", self.program, self.arguments)
            .trim()
            .to_owned()
    }

    /// The name to list a job under: its description, else the project
    /// action it runs, else its command.
    #[must_use]
    pub fn title(&self) -> String {
        let action = || Some(self.invocation.as_ref()?.action.label.clone());
        self.description
            .clone()
            .or_else(action)
            .unwrap_or_else(|| self.command())
    }
}

/// Which Deck session asked for a job, and on which machine. It is the
/// submitting machine's claim, used only to show a session its own jobs,
/// never to authorize anything.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct JobOrigin {
    pub machine: String,
    pub session: SurfaceId,
}

impl JobOrigin {
    /// Longest machine name a host stores on a job record.
    pub const MAXIMUM_MACHINE_LENGTH: usize = 256;

    /// Hosts check an origin from the network before storing or matching it.
    ///
    /// # Errors
    /// The machine name is empty or longer than
    /// [`Self::MAXIMUM_MACHINE_LENGTH`] bytes.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.machine.is_empty() && self.machine.len() <= Self::MAXIMUM_MACHINE_LENGTH,
            "job origin machine name must be 1 to {} bytes",
            Self::MAXIMUM_MACHINE_LENGTH
        );
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    /// None means an explicit deletion relative to the common Git revision.
    pub digest: Option<String>,
    pub executable: bool,
    pub restore: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub project: Project,
    pub scope: Vec<String>,
    pub revision: Option<String>,
    pub precondition: Option<String>,
    pub changes: Vec<Change>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    Git {
        surface: SurfaceId,
        request: crate::git::Request,
    },
    Project {
        project: String,
        request: crate::actions::Request,
    },
    Directory,
    Machine,
    OpenGeneral(crate::SurfaceKind),
    SetSource(String),
    Register {
        project: Project,
        path: Option<String>,
        clone: bool,
    },
    Bind {
        key: String,
        address: SocketAddr,
    },
    Open {
        project: String,
        kind: SurfaceKind,
    },
    Screen(SurfaceId),
    Write(SurfaceId, String),
    Rename(SurfaceId, String),
    Close(SurfaceId),
    /// The Captain looked at what this agent finished. See [`Session::seen`].
    Seen(SurfaceId),
    Run {
        project: String,
        arguments: Vec<String>,
        seconds: u64,
        /// None when the caller runs outside a Deck session.
        origin: Option<JobOrigin>,
        /// Checked by [`Job::check_description`].
        description: Option<String>,
        /// See [`Job::service`].
        service: bool,
    },
    Jobs,
    /// Replies `Jobs`: every job a session started, running ones and each
    /// session's most recently finished ones, newest first.
    AttributedJobs,
    /// Replies `Overview`: what this machine is doing now.
    Overview,
    Inspect(String),
    Patch {
        project: String,
        request: crate::patch::Request,
    },
    Log {
        job: String,
        offset: u64,
    },
    Cancel(String),
    Export {
        project: String,
        path: Option<String>,
        scope: Vec<String>,
    },
    Read {
        project: String,
        scope: Vec<String>,
        revision: Option<String>,
        changes: Vec<Change>,
    },
    Plan(Manifest),
    Apply {
        manifest: Manifest,
        contents: Vec<Vec<u8>>,
    },
    History(Clock),
    Exchange {
        update: Box<Update>,
        known: Option<u64>,
    },
    Send {
        session: Option<SurfaceId>,
        to: String,
        text: String,
    },
    Await {
        session: Option<SurfaceId>,
        milliseconds: u64,
    },
    Inbox {
        session: Option<SurfaceId>,
        unread: bool,
        all: bool,
        after: Option<String>,
    },
    Acknowledge {
        session: Option<SurfaceId>,
        ids: Vec<String>,
    },
    Subscribe {
        session: Option<SurfaceId>,
        room: String,
        enabled: bool,
    },
    Activity {
        session: SurfaceId,
        state: String,
    },
    /// Local only. File events compete for one notice. A completed wait
    /// claims only the messages it displayed.
    ClaimClaudeNotice {
        session: SurfaceId,
        displayed: Option<Vec<String>>,
    },
    /// Local Home reads both append-only histories in bounded pages.
    HomeHistory {
        clock: Clock,
        archived: usize,
    },
    File(crate::files::FileCommand),
    Archive(crate::archive::Request),
    Diagnostics(crate::diagnostics::Request),
    RestartSession {
        id: SurfaceId,
        message: Option<String>,
    },
    Shutdown(Shutdown),
    Live {
        surface: SurfaceId,
        request: Box<crate::live::Request>,
    },
    Vocabulary {
        project: String,
    },
    /// Capture the current Insert position, or apply one edit there.
    EditorDictation {
        surface: SurfaceId,
        edit: Option<(String, String)>,
    },
    SelectAgentModel {
        surface: SurfaceId,
        launch: crate::live::Launch,
        selection: crate::live::Selection,
    },
    Thumbnails {
        key: String,
        hashes: Vec<[u8; 32]>,
    },
    Usage(crate::live::Provider),
    Worktree {
        project: String,
        request: crate::worktree::Request,
    },
    ChatReceipt(String),
    Upgrade(crate::upgrade::Request),
    /// Replies `QuotaHistory` for this many past days, at most
    /// [`crate::quota::MAX_DAYS`].
    QuotaHistory(u8),
    // Older hosts do not know this one and close the connection.
    Data(crate::data::Request),
    /// Replies `KeepAwake`: whether Deck keeps this machine's screen on and
    /// dims it when idle, after changing that if a value is given.
    KeepAwake(Option<bool>),
}

/// Only the displayable subset of the signed-in CLI's plan limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLimit {
    pub label: String,
    pub percent: u8,
    pub resets: Option<i64>,
}

/// A unique ticket prevents delayed acknowledgments and UI callbacks from
/// affecting a subsequent shutdown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Shutdown {
    Begin,
    Poll(String),
    Cancel(String),
    Ready { session: SurfaceId, ticket: String },
    Stop { ticket: String, force: bool },
    RestartHost,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownStatus {
    pub ticket: String,
    pub pending: Vec<(SurfaceId, String)>,
    pub ready: Vec<SurfaceId>,
    pub expires: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Git(Box<crate::git::View>),
    Bar(Box<crate::actions::Bar>),
    Search(crate::archive::Results),
    Conversation(Box<crate::archive::Conversation>),
    Resolved {
        path: String,
        entry: crate::files::Entry,
    },
    Entries(Vec<crate::files::Entry>),
    Chunk(Vec<u8>),
    Copies {
        entries: Vec<crate::files::CopyEntry>,
        more: bool,
    },
    Done,
    Directory(Directory),
    Machine(Machine),
    Matches(crate::source::Page),
    Document {
        revision: String,
        text: String,
        modified: bool,
    },
    Checkout(Checkout),
    Worktrees(Vec<Checkout>),
    Opened(SurfaceId),
    Text(String),
    Job(Job),
    Jobs(Vec<Job>),
    Overview(Box<crate::overview::Overview>),
    QuotaHistory(Box<crate::quota::History>),
    CheckoutStatus(Box<crate::git::Status>),
    Patch {
        id: String,
        patch: crate::patch::Patch,
    },
    Log {
        job: Job,
        bytes: Vec<u8>,
        more: bool,
    },
    Manifest(Manifest),
    Contents(Vec<Vec<u8>>),
    Exchange(Box<Update>),
    Messages(Vec<Message>),
    ClaudeNotice(bool),
    HomeHistory {
        messages: Vec<Message>,
        participants: Vec<Participant>,
    },
    Conflicts(Vec<String>),
    Counterparts(Vec<String>),
    Shutdown(ShutdownStatus),
    Live(Box<crate::live::Page>, Option<crate::live::Selection>),
    /// A new ticket, or None when the editor refused capture or insertion.
    EditorTicket(Option<String>),
    Thumbnails(Vec<crate::live::Thumbnail>),
    ArchiveRows(Vec<crate::archive::Message>),
    /// None while another viewer refreshes the same provider.
    Usage(Option<(Vec<UsageLimit>, u64)>),
    ChatReceipt(Vec<ChatLine>),
    ArchiveStartup(Option<crate::archive::Startup>),
    Upgrade(Box<crate::upgrade::Report>),
    Data(Vec<crate::data::Entry>),
    KeepAwake(bool),
}

pub struct Link {
    reader: secure::SecureReader<secure::DeadlineStream>,
    writer: secure::SecureWriter<secure::DeadlineStream>,
    awaiting_reply: bool,
    pub(crate) legacy_live: Option<(crate::live::Launch, u16)>,
}

/// The instance address inherited by commands inside a Deck terminal.
pub fn local_address(instance: Option<&str>) -> anyhow::Result<SocketAddr> {
    let address: SocketAddr = instance
        .unwrap_or(crate::DEFAULT_ADDRESS)
        .parse()
        .context("invalid DECK_ADDRESS")?;
    ensure!(address.ip().is_loopback(), "DECK_ADDRESS must be local");
    Ok(address)
}

impl Drop for Link {
    fn drop(&mut self) {
        // End the remote file transaction even when another handle
        // to this socket survives the last control request.
        self.writer.get_ref().disconnect();
    }
}

impl Link {
    pub fn local() -> anyhow::Result<Self> {
        let identity = secure::Identity::load_or_create()?;
        let address = local_address(std::env::var("DECK_ADDRESS").ok().as_deref())?;
        Self::connect(
            address,
            &secure::key_to_hex(identity.public_key()),
            &identity,
        )
    }
    pub fn target(directory: &Directory, name: &str) -> anyhow::Result<Self> {
        let key = &directory.machine(name)?.key;
        if key == &directory.local.key {
            return Self::local();
        }
        let address = directory
            .peers
            .iter()
            .find(|p| p.machine.key == *key)
            .and_then(|p| p.address)
            .context("no known address for this machine")?;
        Self::connect(address, key, &secure::Identity::load_or_create()?)
    }
    pub fn connect(
        address: SocketAddr,
        key: &str,
        identity: &secure::Identity,
    ) -> anyhow::Result<Self> {
        let deadline = Instant::now() + QUERY;
        let stream = TcpStream::connect_timeout(&address, QUERY)
            .with_context(|| format!("connecting to Deck at {address}"))?;
        stream.set_nodelay(true)?;
        let stream = secure::SharedStream::from(stream);
        let reader = secure::DeadlineStream::new(stream.clone(), deadline);
        let mut stream = secure::DeadlineStream::new(stream, deadline);
        let (session, handshake) = secure::initiate(&mut stream, identity)?;
        ensure!(
            secure::key_to_hex(&handshake.remote_key) == key,
            "unexpected host key at {address}"
        );
        let (reader, writer) = session.split(reader, stream);
        let mut link = Self {
            reader,
            writer,
            awaiting_reply: false,
            legacy_live: None,
        };
        link.writer.write_frame(&ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            machine: paths::machine_name(),
            shown_code: Some(PAIRED_ONLY.into()),
        })?;
        match link.reader.read_frame::<HostMessage>()? {
            Some(HostMessage::Welcome {
                protocol_version: PROTOCOL_VERSION,
                ..
            }) => Ok(link),
            Some(HostMessage::Refused { reason }) => bail!("{reason}"),
            Some(HostMessage::PairingRequired { .. }) => {
                bail!("pair the two machines in both directions first")
            }
            _ => bail!("no compatible welcome from {address}"),
        }
    }
    pub fn call(&mut self, command: Command) -> anyhow::Result<Reply> {
        let timeout = match command {
            Command::File(
                crate::files::FileCommand::CopyPage
                | crate::files::FileCommand::CopyPlan(_)
                | crate::files::FileCommand::CopyStart { .. },
            ) => Duration::from_secs(120),
            Command::Read { .. }
            | Command::Apply { .. }
            | Command::Export { .. }
            | Command::Plan(_) => TRANSFER,
            Command::RestartSession { .. } | Command::Shutdown(Shutdown::Stop { .. }) => {
                Duration::from_secs(20)
            }
            Command::Patch { .. } => Duration::from_secs(620),
            Command::Git { .. } | Command::Inspect(_) => Duration::from_secs(130),
            Command::Await { .. } => Duration::from_secs(11),
            Command::Usage(_) => Duration::from_secs(20),
            Command::Data(_) => Duration::from_secs(60),
            Command::Project { .. } => Duration::from_secs(65),
            Command::Register { clone: true, .. } | Command::Worktree { .. } => {
                Duration::from_secs(620)
            }
            _ => QUERY,
        };
        self.call_before(command, Instant::now() + timeout)
    }
    /// Only idempotent reads can safely retry an incomplete exchange.
    #[must_use]
    pub fn incomplete(&self) -> bool {
        self.awaiting_reply
    }
    fn call_before(&mut self, command: Command, deadline: Instant) -> anyhow::Result<Reply> {
        // Replies carry no request ID. After a timeout or partial frame,
        // a late acknowledgment could otherwise confirm the next write.
        ensure!(
            !self.awaiting_reply,
            "incomplete exchange, reconnect and check state before retrying"
        );
        self.awaiting_reply = true;
        self.writer.get_mut().reset(deadline);
        self.reader.get_mut().reset(deadline);
        self.writer
            .write_frame(&ClientMessage::Command(Box::new(command)))?;
        loop {
            match self.reader.read_frame::<HostMessage>()? {
                Some(HostMessage::Reply(reply)) => {
                    self.awaiting_reply = false;
                    return (*reply).map_err(anyhow::Error::msg);
                }
                Some(HostMessage::Error { message }) => bail!("{message}"),
                None => bail!("connection lost, check state before retrying"),
                Some(_) => {}
            }
        }
    }
    pub fn register(
        &mut self,
        directory: &Directory,
        name: String,
        path: Option<String>,
        remote: Option<String>,
        clone: bool,
        peers: &[String],
    ) -> anyhow::Result<Vec<Checkout>> {
        let existing = std::iter::once(&directory.local)
            .chain(directory.peers.iter().map(|peer| &peer.machine))
            .flat_map(|machine| &machine.projects)
            .any(|item| item.project.name.eq_ignore_ascii_case(&name));
        let mut project = if existing {
            directory.project(&name)?.clone()
        } else {
            Project {
                id: uuid::Uuid::new_v4().to_string(),
                name,
                remote: None,
                worktree: uuid::Uuid::new_v4().to_string(),
            }
        };
        if remote.is_some() {
            project.remote = remote;
        }
        let Reply::Checkout(checkout) = self.call(Command::Register {
            project,
            path,
            clone,
        })?
        else {
            bail!("expected project registration")
        };
        let mut results = vec![checkout.clone()];
        for machine in peers {
            let Reply::Checkout(other) = Self::target(directory, machine)
                .and_then(|mut link| {
                    link.call(Command::Register {
                        project: checkout.project.clone(),
                        path: None,
                        clone,
                    })
                })
                .with_context(|| format!("registered locally but failed on {machine}"))?
            else {
                bail!("expected peer checkout")
            };
            results.push(other);
        }
        Ok(results)
    }
    pub fn directory(&mut self) -> anyhow::Result<Directory> {
        let Reply::Directory(directory) = self.call(Command::Directory)? else {
            bail!("expected a machine directory")
        };
        Ok(directory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_description_is_one_short_line() {
        Job::check_description("Run the tests on Größe").unwrap();
        Job::check_description(&"é".repeat(200)).unwrap();
        for wrong in ["", "  ", "two\nlines", &"é".repeat(201)] {
            assert!(Job::check_description(wrong).is_err());
        }
    }

    #[test]
    fn a_job_is_named_by_its_description_then_its_action_then_its_command() {
        // As a host that knew no descriptions saved it.
        let mut job: Job = serde_json::from_value(serde_json::json!({
            "id": "a",
            "program": "cargo",
            "arguments": "test --all",
            "project": "deck",
            "started": 1,
            "state": "running",
            "exit": null,
            "invocation": {
                "key": "test",
                "project": "deck",
                "revision": "1",
                "action": {
                    "label": "Test",
                    "argv": ["cargo"],
                    "confirm": false,
                    "terminal": false,
                    "timeout_seconds": 60,
                },
            },
        }))
        .unwrap();
        assert_eq!(job.title(), "Test");
        job.description = Some("Run the tests".into());
        assert_eq!(job.title(), "Run the tests");
        (job.description, job.invocation) = (None, None);
        assert_eq!(job.title(), "cargo test --all");
        job.arguments.clear();
        assert_eq!(job.title(), "cargo");
    }

    #[test]
    fn inbox_notices_keep_their_receipts_across_title_changes() {
        let key = inbox_key(&[42; 32]);
        for notice in [LEGACY_INBOX_NOTICE, INBOX_NOTICE] {
            assert_eq!(inbox_label(notice), Some("Received chat"));
            let prompt = format!("{notice}\nDeck receipt {key}");
            assert_eq!(inbox_receipt(&prompt), Some(key.as_str()));
            let displayed = format!("{prompt}\nReceived chat from Build/deck/mac");
            assert_eq!(displayed_receipt(&displayed), Some(key.as_str()));
            assert!(inbox_label(&format!("Discuss {prompt}")).is_none());
        }
    }

    #[test]
    fn dropping_a_control_link_ends_the_transaction_even_with_a_duplicate_socket() {
        let folder = tempfile::tempdir().unwrap();
        let identity =
            secure::Identity::load_or_create_at(&folder.path().join("identity")).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let duplicate = client.try_clone().unwrap();
        let (mut socket, _) = listener.accept().unwrap();
        client.set_read_timeout(Some(QUERY)).unwrap();
        socket.set_read_timeout(Some(QUERY)).unwrap();
        std::thread::scope(|scope| {
            let receive = scope.spawn(|| {
                let (session, _) = secure::respond(&mut socket, &identity).unwrap();
                let (mut reader, _writer) =
                    session.split(socket.try_clone().unwrap(), socket.try_clone().unwrap());
                assert_eq!(reader.read_frame::<ClientMessage>().unwrap(), None);
            });
            let (session, _) = secure::initiate(&mut client, &identity).unwrap();
            let deadline = Instant::now() + QUERY;
            let (reader, writer) = session.split(
                secure::DeadlineStream::new(client.try_clone().unwrap(), deadline),
                secure::DeadlineStream::new(client, deadline),
            );
            drop(Link {
                reader,
                writer,
                awaiting_reply: false,
                legacy_live: None,
            });
            receive.join().unwrap();
            drop(duplicate);
        });
    }

    #[test]
    fn a_late_reply_cannot_acknowledge_the_next_command() {
        let folder = tempfile::tempdir().unwrap();
        let identity =
            secure::Identity::load_or_create_at(&folder.path().join("identity")).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            let server = std::thread::Builder::new()
                .name("late-reply".into())
                .spawn_scoped(scope, || {
                    let (mut socket, _) = listener.accept().unwrap();
                    socket.set_read_timeout(Some(QUERY)).unwrap();
                    socket.set_write_timeout(Some(QUERY)).unwrap();
                    let (session, _) = secure::respond(&mut socket, &identity).unwrap();
                    let (mut reader, mut writer) =
                        session.split(socket.try_clone().unwrap(), socket);
                    assert!(matches!(
                        reader.read_frame::<ClientMessage>().unwrap(),
                        Some(ClientMessage::Hello { .. })
                    ));
                    writer
                        .write_frame(&HostMessage::Welcome {
                            protocol_version: PROTOCOL_VERSION,
                            surfaces: vec![],
                        })
                        .unwrap();
                    (reader, writer)
                })
                .unwrap();
            let mut link = Link::connect(
                address,
                &secure::key_to_hex(identity.public_key()),
                &identity,
            )
            .unwrap();
            let close = |id| Command::Close(SurfaceId(id));
            assert!(
                link.call_before(close(1), Instant::now() + Duration::from_millis(100))
                    .is_err()
            );
            let (mut reader, mut writer) = server.join().unwrap();
            assert_eq!(
                reader.read_frame::<ClientMessage>().unwrap(),
                Some(ClientMessage::Command(Box::new(close(1))))
            );
            writer
                .write_frame(&HostMessage::Reply(Box::new(Ok(Reply::Done))))
                .unwrap();
            assert!(
                link.call(close(2))
                    .unwrap_err()
                    .to_string()
                    .contains("reconnect")
            );
        });
    }

    #[test]
    fn a_slow_reply_cannot_restart_the_call_deadline_at_each_chunk() {
        use std::io::Write;
        struct Slow(TcpStream);
        impl Write for Slow {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_millis(80));
                self.0.write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.0.flush()
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let identity = secure::Identity::load_or_create_at(&temp.path().join("identity")).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(QUERY)).unwrap();
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(QUERY)).unwrap();
        socket.set_write_timeout(Some(QUERY)).unwrap();
        socket.set_nodelay(true).unwrap();
        let peer = secure::Identity::load_or_create_at(&temp.path().join("peer")).unwrap();
        let server = std::thread::Builder::new()
            .name("slow-reply".into())
            .spawn(move || {
                let (session, _) = secure::respond(&mut socket, &peer).unwrap();
                let (mut reader, mut writer) =
                    session.split(socket.try_clone().unwrap(), Slow(socket));
                assert!(reader.read_frame::<ClientMessage>().unwrap().is_some());
                writer
                    .write_frame(&HostMessage::Reply(Box::new(Ok(Reply::Done))))
                    .unwrap();
            })
            .unwrap();
        let (session, _) = secure::initiate(&mut client, &identity).unwrap();
        let deadline = Instant::now() + QUERY;
        let (reader, writer) = session.split(
            secure::DeadlineStream::new(client.try_clone().unwrap(), deadline),
            secure::DeadlineStream::new(client, deadline),
        );
        let mut link = Link {
            reader,
            writer,
            awaiting_reply: false,
            legacy_live: None,
        };
        let result = link.call_before(Command::Jobs, Instant::now() + Duration::from_millis(200));
        server.join().unwrap();
        let error = result.unwrap_err();
        assert!(
            error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                )),
            "{error:#}"
        );
    }
    #[test]
    fn directory_resolves_unambiguous_names_and_stable_session_and_room_ids() {
        let local = Machine {
            awaited_by: Vec::new(),
            package: None,
            key: "a".repeat(64),
            name: "mac.lan".into(),
            sessions: vec![Session {
                awaits: Some(false),
                seen: false,
                id: SurfaceId(2),
                title: "Build".into(),
                directory: "src".into(),
                project: None,
                icon: crate::SurfaceIcon::Terminal,
                state: "running".into(),
            }],
            projects: vec![Checkout {
                project: Project {
                    id: "project".into(),
                    worktree: "worktree".into(),
                    name: "deck".into(),
                    remote: None,
                },
                path: "src".into(),
            }],
            source: None,
        };
        // A host reads back what an earlier version saved about its peers.
        let mut saved = serde_json::to_value(&local).unwrap();
        saved.as_object_mut().unwrap().remove("awaited_by");
        let session = saved["sessions"][0].as_object_mut().unwrap();
        session.remove("awaits");
        session.remove("seen");
        let loaded: Machine = serde_json::from_value(saved).unwrap();
        assert_eq!(loaded.sessions[0].awaits, None);
        assert!(!loaded.sessions[0].seen);
        assert_eq!(loaded.awaited_by, []);

        let mut directory = Directory {
            local,
            peers: vec![],
        };
        assert_eq!(
            directory.resolve("mac/build").unwrap(),
            directory.resolve("local/2").unwrap()
        );
        assert_eq!(directory.resolve("#deck").unwrap(), "#project/project");
        assert_eq!(
            directory.resolve("#deck/main").unwrap(),
            "#worktree/worktree"
        );
        assert_eq!(directory.resolve("#global").unwrap(), "#global");
        assert!(directory.resolve("#room/../test").is_err());
        directory.local.sessions[0].title = "Changed".into();
        assert_eq!(
            directory.resolve("mac/2").unwrap(),
            format!("{}/2", directory.local.key)
        );
        assert!(directory.resolve("mac/build").is_err());
        let other = Machine {
            name: "mac.example".into(),
            key: "b".repeat(64),
            ..Machine::default()
        };
        directory.peers.push(Peer {
            machine: other,
            address: None,
            online: false,
            seen: None,
        });
        assert!(directory.machine("mac").is_err());
        assert_eq!(directory.machine("bbbbbbbb").unwrap().name, "mac.example");
    }
}

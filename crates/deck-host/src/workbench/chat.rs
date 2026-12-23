//! Immutable messages are indexed by (origin, sequence). Only contiguous
//! prefixes are advertised, so an interrupted exchange resumes at the gap.
use super::{read, save};
use anyhow::{Context as _, ensure};
use deck_protocol::control::{self, Clock, Directory, Message, Participant};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const INBOX_PAGE: usize = 200;
const MAX_MENTIONS: usize = 64;

/// Resolve once on the sender. Replicas, including offline peers, see
/// the same session IDs even if more agents open before delivery.
pub(super) fn mentions(
    directory: &Directory,
    sender: &str,
    to: &str,
    text: &str,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let mut addresses = Vec::new();
    let mut everyone = false;
    for name in text.split_whitespace().filter_map(control::mention) {
        if name == "everyone" {
            everyone = true;
        } else if let Ok(address) = directory.resolve(name) {
            addresses.push(address);
        }
    }
    let mut broadcast = Vec::new();
    // Custom rooms already notify all subscribers. A DM never broadcasts.
    if everyone && to.starts_with('#') && !to.starts_with("#room/") {
        let mut found = false;
        for (machine, session) in directory.room_agents(to) {
            let address = format!("{}/{}", machine.key, session.id.0);
            if address == sender {
                continue;
            }
            found = true;
            if !addresses.contains(&address) {
                ensure!(
                    addresses.len() + broadcast.len() < MAX_MENTIONS,
                    "@everyone exceeds the {MAX_MENTIONS} mention limit"
                );
                broadcast.push(address);
            }
        }
        ensure!(found, "no other open agents in this room for @everyone");
    }
    Ok((addresses, broadcast))
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Receipts {
    read: BTreeMap<String, BTreeSet<String>>,
    rooms: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    notified: BTreeSet<String>,
    // Preserve the display name at delivery, even after a rename or close.
    #[serde(default)]
    captions: BTreeMap<String, String>,
    // Message bodies already live in the immutable chat log.
    #[serde(default)]
    batches: BTreeMap<String, Vec<String>>,
}

#[derive(Default)]
struct ClaudeNotices {
    claimed: BTreeSet<String>,
    awaiting_receipt: Option<Instant>,
}

#[derive(Default, Serialize, Deserialize)]
struct Participants {
    archived: Vec<Participant>,
    // A directory update can arrive before the tab's first message, even
    // across a restart. Publish its name only once it appears in chat.
    pending: BTreeMap<String, Participant>,
}

pub(super) struct Chat {
    folder: PathBuf,
    messages: Vec<Message>,
    participants: Participants,
    receipts: Receipts,
    // A restored Claude needs another chance to handle unacknowledged
    // messages, so these claims last only as long as its process.
    claude_notices: BTreeMap<String, ClaudeNotices>,
    pub clock: Clock,
    // Control messages are local, expiring and never replicated to peers.
    pub(super) continuations: BTreeMap<deck_protocol::SurfaceId, (u64, Message)>,
    pub(super) shutdown: BTreeMap<deck_protocol::SurfaceId, (u64, Message)>,
}

fn validate(message: &Message) -> anyhow::Result<()> {
    ensure!(
        message.origin.len() == 64
            && message.origin.bytes().all(|c| c.is_ascii_hexdigit())
            && message
                .sender
                .split_once('/')
                .is_some_and(|(key, session)| key == message.origin
                    && (session == "owner" || session.parse::<u64>().is_ok())),
        "invalid message origin"
    );
    ensure!(
        !message.text.trim().is_empty()
            && message.text.len() <= 16384
            && message.mentions.len() + message.broadcast.len() <= MAX_MENTIONS
            && message.recipients().all(|m| m.len() <= 128)
            && message.to.len() <= 128,
        "invalid message or more than 16 KiB or 64 mentions"
    );
    Ok(())
}

impl Chat {
    pub(super) fn load(base: &Path) -> anyhow::Result<Self> {
        let folder = base.join("chat");
        fs::create_dir_all(&folder)?;
        let receipts = read(&folder.join("receipts.json"))?;
        let mut messages = Vec::new();
        for entry in fs::read_dir(&folder)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "message") {
                let message: Message = serde_json::from_slice(&fs::read(&path)?)?;
                validate(&message)?;
                let order = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.split_once('_'))
                    .and_then(|(number, _)| number.parse::<usize>().ok())
                    .unwrap_or_default();
                messages.push((order, message));
            }
        }
        messages.sort_by_key(|(order, m)| (*order, m.sequence));
        let mut chat = Self {
            participants: read(&folder.join("participants.json"))?,
            folder,
            messages: Vec::new(),
            receipts,
            claude_notices: BTreeMap::new(),
            clock: Clock::new(),
            continuations: BTreeMap::new(),
            shutdown: BTreeMap::new(),
        };
        let before = chat.participants.pending.len();
        for (_, message) in messages {
            chat.insert(message, false)?;
        }
        // Recover a crash between saving a message and publishing its labels.
        if chat.participants.pending.len() != before {
            chat.save_participants();
        }
        Ok(chat)
    }
    pub(super) fn insert(&mut self, message: Message, persist: bool) -> anyhow::Result<()> {
        validate(&message)?;
        let last = self.clock.get(&message.origin).copied().unwrap_or(0);
        if message.sequence <= last && message.sequence > 0 {
            return Ok(());
        }
        ensure!(
            last.checked_add(1) == Some(message.sequence),
            "missing earlier messages"
        );
        if persist {
            save(
                &self.folder.join(format!(
                    "{}_{}-{}.message",
                    self.messages.len() + 1,
                    message.origin,
                    message.sequence
                )),
                &message,
            )?;
        }
        self.clock.insert(message.origin.clone(), message.sequence);
        let before = self.participants.pending.len();
        for address in [&message.sender, &message.to]
            .into_iter()
            .chain(message.recipients())
        {
            if let Some(participant) = self.participants.pending.remove(address) {
                self.participants.archived.push(participant);
            }
        }
        if persist && self.participants.pending.len() != before {
            self.save_participants();
        }
        self.messages.push(message);
        Ok(())
    }
    pub(super) fn requested(&self, clock: &Clock) -> Vec<Message> {
        if clock
            .iter()
            .all(|(key, n)| self.clock.get(key).is_none_or(|last| last <= n))
        {
            return Vec::new();
        }
        self.messages
            .iter()
            .filter(|m| clock.get(&m.origin).is_some_and(|n| m.sequence > *n))
            .take(64)
            .cloned()
            .collect()
    }

    pub(super) fn archived(&self, offset: usize) -> Vec<Participant> {
        self.participants
            .archived
            .iter()
            .skip(offset)
            .take(64)
            .cloned()
            .collect()
    }

    /// These snapshots are local history, never destinations for new messages.
    pub(super) fn remember(&mut self, participants: impl IntoIterator<Item = Participant>) {
        let mut changed = false;
        for participant in participants {
            let address = &participant.address;
            if self
                .participants
                .archived
                .iter()
                .rev()
                .find(|p| p.address == *address)
                == Some(&participant)
            {
                continue;
            }
            if self.messages.iter().any(|message| {
                message.sender == *address
                    || message.to == *address
                    || message.recipients().any(|id| id == address)
            }) {
                self.participants.archived.push(participant);
            } else {
                self.participants
                    .pending
                    .insert(address.clone(), participant);
            }
            changed = true;
        }
        if changed {
            self.save_participants();
        }
    }
    fn save_participants(&self) {
        if let Err(error) = save(&self.folder.join("participants.json"), &self.participants) {
            tracing::warn!(%error, "could not save closed chat participants");
        }
    }
    pub(super) fn missing(&self, clock: &Clock) -> Vec<Message> {
        if self.clock.iter().all(|(key, n)| clock.get(key) >= Some(n)) {
            return Vec::new();
        }
        self.messages
            .iter()
            .filter(|m| m.sequence > clock.get(&m.origin).copied().unwrap_or(0))
            .take(64)
            .cloned()
            .collect()
    }
    fn addressed(&self, message: &Message, recipient: &str) -> bool {
        message.addressed_to(recipient)
            || message.sender != recipient
                && self
                    .receipts
                    .rooms
                    .get(recipient)
                    .is_some_and(|rooms| rooms.contains(&message.to))
    }
    fn seen(&self, recipient: &str, id: &str) -> bool {
        self.receipts
            .read
            .get(recipient)
            .is_some_and(|ids| ids.contains(id))
    }
    pub(super) fn clear_notice(&mut self, id: deck_protocol::SurfaceId) {
        self.continuations.remove(&id);
        self.shutdown.remove(&id);
    }
    fn active(&self) -> impl Iterator<Item = &Message> {
        let now = crate::agents::now();
        self.shutdown
            .values()
            .chain(self.continuations.values())
            .filter(move |(until, _)| *until > now)
            .map(|(_, message)| message)
    }
    pub(super) fn inbox(
        &self,
        recipient: &str,
        unread: bool,
        all: bool,
        after: Option<&str>,
    ) -> anyhow::Result<Vec<Message>> {
        let start = if let Some(id) = after {
            self.messages
                .iter()
                .position(|m| m.id() == id)
                .context("unknown message cursor")?
                + 1
        } else {
            0
        };
        let mut messages = self.messages[start..].iter().filter(|m| {
            if unread {
                self.addressed(m, recipient) && !self.seen(recipient, &m.id())
            } else {
                all || m.to.starts_with('#') || m.sender == recipient || m.to == recipient
            }
        });
        // Unread and cursor queries drain forwards. History opens at the end.
        if unread || after.is_some() {
            if unread && after.is_none() {
                return Ok(self
                    .active()
                    .filter(|m| m.to == recipient && !self.seen(recipient, &m.id()))
                    .chain(messages)
                    .take(INBOX_PAGE)
                    .cloned()
                    .collect());
            }
            return Ok(messages.take(INBOX_PAGE).cloned().collect());
        }
        let mut tail: Vec<_> = messages.by_ref().rev().take(INBOX_PAGE).cloned().collect();
        tail.reverse();
        Ok(tail)
    }
    pub(super) fn has_unread(&self, recipient: &str) -> bool {
        self.unread_page(recipient).next().is_some()
    }
    pub(super) fn notices(&self, recipient: &str) -> Vec<String> {
        if self.awaiting_receipt(recipient) {
            return Vec::new();
        }
        self.unread_page(recipient)
            .filter(|id| {
                !self
                    .receipts
                    .notified
                    .contains(&format!("{recipient}:{id}"))
            })
            .collect()
    }

    // Cover only the page the agent can read. Acknowledging it exposes
    // the next page, which needs a notice of its own.
    fn unread_page<'a>(&'a self, recipient: &'a str) -> impl Iterator<Item = String> + 'a {
        self.active()
            .chain(&self.messages)
            .filter(move |m| self.addressed(m, recipient))
            .map(Message::id)
            .filter(move |id| !self.seen(recipient, id))
            .take(INBOX_PAGE)
    }

    pub(super) fn claude_pending(&self, recipient: &str) -> bool {
        let Some(notices) = self.claude_notices.get(recipient) else {
            return self.has_unread(recipient);
        };
        if self.awaiting_receipt(recipient) {
            return false;
        }
        self.unread_page(recipient)
            .any(|id| !notices.claimed.contains(&id))
    }

    fn awaiting_receipt(&self, recipient: &str) -> bool {
        self.claude_notices
            .get(recipient)
            .and_then(|notices| notices.awaiting_receipt)
            .is_some_and(|sent| sent.elapsed() < Duration::from_secs(3))
    }

    pub(super) fn confirm_wait(
        &mut self,
        recipient: &str,
        displayed: &[String],
    ) -> anyhow::Result<()> {
        let confirmed = self
            .unread_page(recipient)
            .filter(|id| displayed.contains(id))
            .collect::<Vec<_>>();
        self.notified(recipient, &confirmed)?;
        self.forget_claude(recipient);
        Ok(())
    }

    // A canceled wait can leave the host sending to a closed socket.
    // Give the CLI one retry interval to confirm what it actually printed.
    pub(super) fn defer_claude(&mut self, recipient: &str) {
        self.claude_notices
            .entry(recipient.to_owned())
            .or_default()
            .awaiting_receipt = Some(Instant::now());
    }

    pub(super) fn claim_claude(&mut self, recipient: &str, displayed: Option<&[String]>) -> bool {
        if displayed.is_none() && !self.claude_pending(recipient) {
            return false;
        }
        let mut unread: BTreeSet<_> = self.unread_page(recipient).collect();
        let notices = self.claude_notices.entry(recipient.to_owned()).or_default();
        if let Some(ids) = displayed {
            // A message may have arrived since the wait returned.
            unread.retain(|id| notices.claimed.contains(id) || ids.contains(id));
        }
        notices.claimed = unread;
        notices.awaiting_receipt = None;
        true
    }

    pub(super) fn forget_claude(&mut self, recipient: &str) {
        self.claude_notices.remove(recipient);
    }

    fn update(&mut self, change: impl FnOnce(&mut Receipts)) -> anyhow::Result<()> {
        let mut updated = self.receipts.clone();
        change(&mut updated);
        save(&self.folder.join("receipts.json"), &updated)?;
        self.receipts = updated;
        Ok(())
    }
    fn sender_name(&self, sender: &str, directory: &Directory) -> Option<String> {
        let (key, id) = sender.split_once('/')?;
        let machine = directory.machine(key).ok();
        if id == "owner" {
            return Some(format!(
                "{}/{}",
                control::HUMAN_TITLE,
                display_part(&machine?.name)
            ));
        }
        let number = id.parse::<u64>().ok()?;
        let live = machine.and_then(|m| {
            m.sessions
                .iter()
                .find(|s| s.id.0 == number)
                .map(|s| m.participant(s))
        });
        if let Some(p) = live.as_ref().or_else(|| {
            self.participants
                .archived
                .iter()
                .rev()
                .find(|p| p.address == sender)
        }) {
            let title = display_part(&p.title);
            let title = if title.trim().is_empty() {
                format!("Session #{number}")
            } else {
                title
            };
            return Some(format!(
                "{}/{}/{}",
                title,
                display_part(p.project.as_deref().unwrap_or("general")),
                display_part(&p.machine)
            ));
        }
        Some(format!(
            "Session #{number}/{}",
            display_part(&machine?.name)
        ))
    }

    pub(super) fn remember_notice(
        &mut self,
        digest: &[u8; 32],
        ids: &[String],
        directory: &Directory,
    ) -> anyhow::Result<()> {
        let key = control::inbox_key(digest);
        if self.receipts.batches.contains_key(&key) {
            return Ok(());
        }
        let wanted: BTreeSet<_> = ids.iter().map(String::as_str).collect();
        let senders: BTreeSet<_> = self
            .active()
            .chain(self.messages.iter().rev())
            .filter(|m| wanted.contains(m.id().as_str()))
            .take(ids.len())
            .map(|m| m.sender.as_str())
            .collect();
        let name = if senders.len() > 1 {
            Some(format!("{} senders", senders.len()))
        } else {
            senders
                .first()
                .and_then(|sender| self.sender_name(sender, directory))
        };
        self.update(|r| {
            if let Some(name) = name {
                r.captions
                    .entry(key.clone())
                    .or_insert_with(|| format!("Received chat from {name}"));
            }
            r.batches.insert(key, ids.to_vec());
        })
    }

    pub(super) fn receipt(
        &self,
        key: &str,
        directory: &Directory,
    ) -> anyhow::Result<Vec<control::ChatLine>> {
        let ids = self
            .receipts
            .batches
            .get(key)
            .context("No saved chat messages for this notification")?;
        ensure!((1..=INBOX_PAGE).contains(&ids.len()), "invalid chat batch");
        let wanted: BTreeSet<_> = ids.iter().map(String::as_str).collect();
        let found: BTreeMap<_, _> = self
            .active()
            .chain(self.messages.iter().rev())
            .map(|message| (message.id(), message))
            .filter(|(id, _)| wanted.contains(id.as_str()))
            .take(ids.len())
            .collect();
        ids.iter()
            .map(|id| {
                let m = found
                    .get(id)
                    .context("This chat message is no longer available")?;
                Ok(control::ChatLine {
                    from: self
                        .sender_name(&m.sender, directory)
                        .unwrap_or_else(|| directory.label(&m.sender)),
                    to: directory.label(&m.to),
                    text: m.text.clone(),
                })
            })
            .collect()
    }

    pub(super) fn notified(&mut self, recipient: &str, ids: &[String]) -> anyhow::Result<()> {
        self.update(|r| {
            r.notified
                .extend(ids.iter().map(|id| format!("{recipient}:{id}")));
        })
    }
    pub(super) fn acknowledge(
        &mut self,
        recipient: String,
        ids: Vec<String>,
    ) -> anyhow::Result<()> {
        ensure!(
            ids.len() <= INBOX_PAGE
                && ids
                    .iter()
                    .all(|id| self.messages.iter().any(|m| m.id() == *id)
                        || self.active().any(|m| m.to == recipient && m.id() == *id)),
            "unknown message or too many ids"
        );
        self.update(|r| r.read.entry(recipient).or_default().extend(ids))
    }
    pub(super) fn subscribe(
        &mut self,
        recipient: String,
        room: String,
        enabled: bool,
    ) -> anyhow::Result<()> {
        ensure!(room.starts_with('#'), "subscribe to a room");
        self.update(|r| {
            let rooms = r.rooms.entry(recipient).or_default();
            if enabled {
                rooms.insert(room);
            } else {
                rooms.remove(&room);
            }
        })
    }
}

fn display_part(text: &str) -> String {
    let mut chars = text.trim().chars().filter(|c| !c.is_control());
    let mut part: String = chars.by_ref().take(80).collect();
    if chars.next().is_some() {
        part.push('…');
    }
    part
}

impl super::Host {
    // Only decorate viewer copies. The provider and the archive retain
    // the exact same fixed instructions and opaque receipt.
    pub(super) fn annotate_inbox(&self, text: &mut String) {
        if let Some(key) = control::inbox_receipt(text)
            && let Some(caption) = super::lock(&self.work.chat).receipts.captions.get(key)
        {
            // Two wakes from the same sender must remain distinct when
            // aligning live replay with a lagging archive.
            text.push('\n');
            text.push_str(caption);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::{
        SurfaceIcon, SurfaceId,
        control::{Checkout, Machine, Peer, Project, Session},
    };

    fn agent(id: u64, project: Option<&str>) -> Session {
        Session {
            awaits: Some(false),
            seen: false,
            id: SurfaceId(id),
            icon: SurfaceIcon::Codex,
            title: String::new(),
            directory: String::new(),
            project: project.map(str::to_owned),
            state: "idle".into(),
        }
    }

    #[test]
    fn everyone_uses_room_identity_across_primary_tasks_and_offline_peers() {
        let checkout = |id: &str, name: &str, tree: &str| Checkout {
            path: String::new(),
            project: Project {
                id: id.into(),
                name: name.into(),
                remote: None,
                worktree: tree.into(),
            },
        };
        let machine = |key: &str, primary: &str| Machine {
            key: key.into(),
            projects: vec![
                checkout(primary, "synth", primary),
                checkout("task", "synth/ewi", "tree"),
            ],
            sessions: vec![
                agent(1, Some(primary)),
                Session {
                    icon: SurfaceIcon::ClaudeCode,
                    state: "working".into(),
                    ..agent(2, Some("task"))
                },
                agent(3, None),
                Session {
                    icon: SurfaceIcon::Terminal,
                    ..agent(4, Some(primary))
                },
                Session {
                    state: "ended".into(),
                    ..agent(5, Some("task"))
                },
            ],
            ..Machine::default()
        };
        let mut directory = Directory {
            local: machine("one", "project"),
            peers: vec![Peer {
                machine: machine("two", "project"),
                address: None,
                online: false,
                seen: None,
            }],
        };
        let targets = |room: &str| {
            mentions(
                &directory,
                "one/1",
                &directory.resolve(room).unwrap(),
                "@everyone: update",
            )
            .unwrap()
            .1
        };
        assert_eq!(targets("#synth"), ["one/2", "two/1", "two/2"]);
        assert_eq!(targets("#synth/main"), ["two/1"]);
        assert_eq!(targets("#synth/ewi"), ["one/2", "two/2"]);
        assert_eq!(
            targets("#global"),
            ["one/2", "one/3", "two/1", "two/2", "two/3"]
        );
        assert_eq!(targets("#room/music"), Vec::<String>::new());
        assert_eq!(targets("local/2"), Vec::<String>::new());
        assert_eq!(
            mentions(
                &directory,
                "one/1",
                "#project/project",
                "@local/2 @everyone!"
            )
            .unwrap(),
            (
                vec!["one/2".to_owned()],
                vec!["two/1".to_owned(), "two/2".to_owned()]
            )
        );
        assert_eq!(
            mentions(
                &directory,
                "one/1",
                "#global",
                "x@everyone @everyone-else `@everyone`"
            )
            .unwrap(),
            (vec![], vec![])
        );
        directory.peers[0].machine = machine("two", "unrelated");
        assert_eq!(
            mentions(&directory, "one/1", "#project/project", "@everyone")
                .unwrap()
                .1,
            ["one/2"]
        );
    }

    #[test]
    fn everyone_in_older_chat_logs_remains_plain_text() {
        let saved = serde_json::json!({
            "origin": "peer", "sequence": 1, "time": 0, "sender": "peer/1",
            "to": "#global", "text": "@everyone", "mentions": ["peer/2"]
        });
        let message: Message = serde_json::from_value(saved).unwrap();
        assert!(message.addressed_to("peer/2"));
        assert!(!message.addressed_to("peer/3"));
        assert_eq!(message.broadcast, Vec::<String>::new());
    }

    #[test]
    fn everyone_rejects_empty_and_oversize_broadcasts() {
        let mut directory = Directory {
            local: Machine {
                key: "one".into(),
                ..Machine::default()
            },
            peers: Vec::new(),
        };
        let targets = |d: &Directory| mentions(d, "one/owner", "#global", "@everyone");
        assert!(targets(&directory).is_err());
        directory.local.sessions = (1..=64).map(|id| agent(id, None)).collect();
        assert_eq!(targets(&directory).unwrap().1.len(), 64);
        directory.local.sessions.push(agent(65, None));
        assert!(targets(&directory).is_err());
    }

    #[test]
    fn delayed_chat_can_identify_a_tab_closed_before_the_first_message() {
        let folder = tempfile::tempdir().unwrap();
        let key = "b".repeat(64);
        let participant = Participant {
            address: format!("{key}/7"),
            machine: "laptop".into(),
            project: Some("deck".into()),
            title: "Build".into(),
            icon: deck_protocol::SurfaceIcon::Codex,
        };
        let mut chat = Chat::load(folder.path()).unwrap();
        chat.remember([participant.clone()]);
        assert_eq!(chat.archived(0), Vec::new());
        drop(chat);

        let mut chat = Chat::load(folder.path()).unwrap();
        chat.insert(
            Message {
                origin: key,
                sequence: 1,
                sender: participant.address.clone(),
                to: "#global".into(),
                text: "Done".into(),
                mentions: vec![],
                broadcast: vec![],
                time: 0,
            },
            true,
        )
        .unwrap();
        assert_eq!(chat.archived(0), std::slice::from_ref(&participant));
        let directory = Directory {
            local: control::Machine::default(),
            peers: vec![],
        };
        let digest = [7; 32];
        chat.remember_notice(&digest, &[chat.messages[0].id()], &directory)
            .unwrap();
        let prompt = control::inbox_prompt(&digest);
        assert!(!prompt.contains("Build"));
        let restored = Chat::load(folder.path()).unwrap();
        let lines = restored
            .receipt(control::inbox_receipt(&prompt).unwrap(), &directory)
            .unwrap();
        assert_eq!(lines[0].from, "Build/deck/laptop");
        assert_eq!(lines[0].text, "Done");
        assert!(restored.receipt("missing", &directory).is_err());
        assert_eq!(
            Chat::load(folder.path()).unwrap().receipts.captions
                [control::inbox_receipt(&prompt).unwrap()],
            "Received chat from Build/deck/laptop"
        );
        let mut directory = directory;
        directory.local.key = participant.address.split_once('/').unwrap().0.to_owned();
        directory.local.name = "laptop".into();
        directory.local.sessions.push(control::Session {
            awaits: Some(false),
            seen: false,
            id: deck_protocol::SurfaceId(7),
            icon: participant.icon,
            title: String::new(),
            directory: "/home".into(),
            project: None,
            state: "working".into(),
        });
        assert_eq!(
            chat.sender_name(&participant.address, &directory).unwrap(),
            "Session #7/general/laptop"
        );
        directory.local.sessions[0].title = "A\n".repeat(120);
        assert_eq!(
            chat.sender_name(&participant.address, &directory).unwrap(),
            format!("{}…/general/laptop", "A".repeat(80))
        );
        assert_eq!(
            Chat::load(folder.path()).unwrap().archived(0),
            [participant]
        );
    }

    #[test]
    fn agent_notices_cover_only_the_visible_page_and_claude_claims_expire_on_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let mut chat = Chat::load(tmp.path()).unwrap();
        let key = "a".repeat(64);
        let recipient = format!("{key}/7");
        for sequence in 1..=201 {
            chat.insert(
                Message {
                    origin: key.clone(),
                    sequence,
                    sender: format!("{key}/owner"),
                    to: recipient.clone(),
                    text: "mail".into(),
                    mentions: vec![],
                    broadcast: vec![],
                    time: 0,
                },
                false,
            )
            .unwrap();
        }
        chat.defer_claude(&recipient);
        assert!(!chat.claim_claude(&recipient, None));
        chat.claude_notices
            .get_mut(&recipient)
            .unwrap()
            .awaiting_receipt = Some(Instant::now().checked_sub(Duration::from_secs(3)).unwrap());
        assert!(chat.claim_claude(&recipient, None));
        assert!(!chat.claim_claude(&recipient, None));
        let page = chat.inbox(&recipient, true, false, None).unwrap();
        assert_eq!(page.len(), 200);
        let ids: Vec<_> = page.iter().map(Message::id).collect();
        assert_eq!(chat.notices(&recipient), ids);
        chat.notified(&recipient, &ids).unwrap();
        assert_eq!(chat.notices(&recipient), Vec::<String>::new());
        chat.acknowledge(recipient.clone(), ids).unwrap();
        assert_eq!(chat.notices(&recipient), [format!("{key}:201")]);
        assert!(chat.claim_claude(&recipient, None));
        assert!(!chat.claim_claude(&recipient, None));
        chat.forget_claude(&recipient);
        assert!(chat.claim_claude(&recipient, None));
        assert_eq!(chat.inbox(&recipient, true, false, None).unwrap().len(), 1);
    }

    #[test]
    fn mentioning_a_third_session_in_a_dm_does_not_notify_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut chat = Chat::load(tmp.path()).unwrap();
        let key = "a".repeat(64);
        let other = format!("{key}/3");
        let mut message = Message {
            origin: key.clone(),
            sequence: 1,
            sender: format!("{key}/1"),
            to: format!("{key}/2"),
            text: "Ask @local/3".into(),
            mentions: vec![other.clone()],
            broadcast: vec![],
            time: 0,
        };
        chat.insert(message.clone(), true).unwrap();
        assert!(chat.has_unread(&message.to));
        assert!(!chat.has_unread(&other));
        assert_eq!(chat.notices(&other), Vec::<String>::new());
        message.sequence = 2;
        message.to = "#global".into();
        chat.insert(message.clone(), true).unwrap();
        assert_eq!(chat.notices(&other), [message.id()]);
    }

    #[test]
    fn replication_pages_skip_untrusted_origins_and_notices_are_distinct_from_acknowledgement() {
        let tmp = tempfile::tempdir().unwrap();
        let mut chat = Chat::load(tmp.path()).unwrap();
        let key = "a".repeat(64);
        let remote = "b".repeat(64);
        let recipient = format!("{remote}/3");
        let mut message = Message {
            origin: key.clone(),
            sequence: 1,
            sender: format!("{key}/owner"),
            to: recipient.clone(),
            text: "hello".into(),
            mentions: vec![],
            broadcast: vec![],
            time: 0,
        };
        for sequence in 1..=65 {
            message.sequence = sequence;
            chat.insert(message.clone(), true).unwrap();
        }
        chat.insert(message.clone(), true).unwrap();
        message.sequence = 67;
        assert!(chat.insert(message, true).is_err());
        assert_eq!(
            chat.requested(&Clock::from([(remote, 0)])),
            Vec::<Message>::new()
        );
        assert_eq!(chat.requested(&Clock::from([(key.clone(), 0)])).len(), 64);
        assert_eq!(chat.requested(&Clock::from([(key, 64)])).len(), 1);
        let notices = chat.notices(&recipient);
        assert_eq!(notices.len(), 65);
        chat.notified(&recipient, &notices).unwrap();
        let mut chat = Chat::load(tmp.path()).unwrap();
        assert_eq!(chat.notices(&recipient), Vec::<String>::new());
        assert!(chat.has_unread(&recipient));
        chat.acknowledge(recipient.clone(), notices).unwrap();
        assert!(!Chat::load(tmp.path()).unwrap().has_unread(&recipient));
    }
}

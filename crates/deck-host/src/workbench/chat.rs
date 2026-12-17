//! Immutable messages are indexed by (origin, sequence). Only contiguous
//! prefixes are advertised, so an interrupted exchange resumes at the gap.
use super::{read, save};
use anyhow::{Context as _, ensure};
use deck_protocol::control::{Clock, Message};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Default, Clone, Serialize, Deserialize)]
struct Receipts {
    read: BTreeMap<String, BTreeSet<String>>,
    rooms: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    notified: BTreeSet<String>,
}

pub(super) struct Chat {
    folder: PathBuf,
    messages: Vec<Message>,
    receipts: Receipts,
    pub clock: Clock,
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
            && message.mentions.len() <= 64
            && message.mentions.iter().all(|m| m.len() <= 128)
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
            folder,
            messages: Vec::new(),
            receipts,
            clock: Clock::new(),
        };
        for (_, message) in messages {
            chat.insert(message, false)?;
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
            return Ok(messages.take(200).cloned().collect());
        }
        let mut tail: Vec<_> = messages.by_ref().rev().take(200).cloned().collect();
        tail.reverse();
        Ok(tail)
    }
    pub(super) fn has_unread(&self, recipient: &str) -> bool {
        self.messages.iter().any(|message| {
            self.addressed(message, recipient) && !self.seen(recipient, &message.id())
        })
    }
    pub(super) fn notices(&self, recipient: &str) -> Vec<String> {
        self.messages
            .iter()
            .filter(|m| {
                self.addressed(m, recipient)
                    && !self.seen(recipient, &m.id())
                    && !self
                        .receipts
                        .notified
                        .contains(&format!("{recipient}:{}", m.id()))
            })
            .map(Message::id)
            .collect()
    }
    fn update(&mut self, change: impl FnOnce(&mut Receipts)) -> anyhow::Result<()> {
        let mut updated = self.receipts.clone();
        change(&mut updated);
        save(&self.folder.join("receipts.json"), &updated)?;
        self.receipts = updated;
        Ok(())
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
            ids.len() <= 200
                && ids
                    .iter()
                    .all(|id| self.messages.iter().any(|m| m.id() == *id)),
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

#[cfg(test)]
mod tests {
    use super::*;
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

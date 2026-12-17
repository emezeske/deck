//! One outgoing link per paired machine. Send only clock and presence
//! changes on a quiet link. Never forward commands or trust an address
//! without proving the paired key on this connection.
use super::{Host, lock, read, save};
use crate::agents::now;
use anyhow::{bail, ensure};
use deck_protocol::{
    control::{Clock, Command, Link, Machine, Message, Peer, Reply, Update},
    discovery, secure,
};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Cursor {
    sent: Option<u64>,
    received: Option<u64>,
    clock: Option<Clock>,
}

fn peer_record<'a>(peers: &'a mut BTreeMap<String, Peer>, key: &str) -> &'a mut Peer {
    peers.entry(key.to_owned()).or_insert_with(|| Peer {
        machine: Machine {
            key: key.to_owned(),
            ..Machine::default()
        },
        address: None,
        online: false,
        seen: None,
    })
}

impl Host {
    pub(crate) fn remember_address(&self, key: &str, address: SocketAddr) -> anyhow::Result<()> {
        ensure!(self.pairing.is_paired_hex(key), "pair the machine first");
        let mut peers = lock(&self.work.peers);
        let peer = peer_record(&mut peers, key);
        if peer.address != Some(address) {
            peer.address = Some(address);
            save(&self.folder.join("directory.json"), &*peers)?;
        }
        Ok(())
    }
    fn update_clock(&self, chat: &super::chat::Chat) -> Clock {
        self.pairing
            .identities()
            .into_iter()
            .map(|(key, _)| key)
            .map(|key| {
                let sequence = chat.clock.get(&key).copied().unwrap_or_default();
                (key, sequence)
            })
            .collect()
    }

    pub(super) fn update(
        &self,
        remote: Option<&Clock>,
        known: Option<u64>,
    ) -> anyhow::Result<Update> {
        let machine = self.machine();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        serde_json::to_vec(&machine)?.hash(&mut hasher);
        let stamp = hasher.finish();
        let chat = lock(&self.work.chat);
        Ok(Update {
            clock: self.update_clock(&chat),
            stamp,
            machine: (known != Some(stamp)).then_some(machine),
            messages: remote.map_or_else(Vec::new, |clock| chat.requested(clock)),
        })
    }

    pub(super) fn receive(
        &self,
        key: &str,
        machine: Option<Machine>,
        messages: Vec<Message>,
    ) -> anyhow::Result<()> {
        ensure!(self.pairing.is_paired_hex(key), "machine unpaired");
        ensure!(messages.len() <= 64, "too many messages");
        let mut closed = Vec::new();
        {
            let mut peers = lock(&self.work.peers);
            let peer = peer_record(&mut peers, key);
            let changed = machine.as_ref().is_some_and(|value| value != &peer.machine);
            if let Some(machine) = machine {
                ensure!(machine.key == key, "wrong machine identity");
                if changed {
                    for session in &peer.machine.sessions {
                        if !machine.sessions.iter().any(|s| s.id == session.id) {
                            closed.push(peer.machine.participant(session));
                        }
                    }
                }
                peer.machine = machine;
            }
            peer.seen = Some(now());
            if changed {
                save(&self.folder.join("directory.json"), &*peers)?;
            }
        }
        lock(&self.work.heartbeats).insert(key.to_owned(), Instant::now());
        let mut chat = lock(&self.work.chat);
        for message in messages {
            if message.origin != self.work.key && self.pairing.is_paired_hex(&message.origin) {
                chat.insert(message, true)?;
                self.work.messages.notify_all();
            }
        }
        chat.remember(closed);
        Ok(())
    }

    // Either host may be the only one able to initiate a TCP connection.
    fn exchange(&self, key: &str, link: &mut Link, cursor: &mut Cursor) -> anyhow::Result<bool> {
        let update = self.update(cursor.clock.as_ref(), cursor.sent)?;
        let stamp = update.stamp;
        let full = update.messages.len() == 64;
        let Reply::Exchange(reply) = link.call(Command::Exchange {
            update: Box::new(update),
            known: cursor.received,
        })?
        else {
            bail!("expected an exchange reply")
        };
        let more = full || reply.messages.len() == 64;
        self.receive(key, reply.machine, reply.messages)?;
        cursor.received = Some(reply.stamp);
        cursor.sent = Some(stamp);
        cursor.clock = Some(reply.clock);
        Ok(more)
    }
    fn find_peer(key: &str) -> anyhow::Result<SocketAddr> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_broadcast(true)?;
        socket.send_to(
            &discovery::query(),
            (Ipv4Addr::BROADCAST, discovery::port()),
        )?;
        let until = Instant::now() + Duration::from_millis(650);
        let mut bytes = [0; discovery::QUERY_BYTES];
        while Instant::now() < until {
            socket.set_read_timeout(Some(Duration::from_millis(200)))?;
            match socket.recv_from(&mut bytes) {
                Ok((n, from)) => {
                    if let Some(found) = discovery::decode_announcement(&bytes[..n])
                        && secure::key_to_hex(&found.public_key) == key
                    {
                        return Ok(SocketAddr::new(from.ip(), found.port));
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        bail!("paired host not discovered")
    }
    fn follow(&self, key: &str) {
        let mut logged = false;
        while self.pairing.is_paired_hex(key) {
            let result = (|| -> anyhow::Result<()> {
                let address = lock(&self.work.peers)
                    .get(key)
                    .and_then(|peer| peer.address);
                let connect = |address| Link::connect(address, key, &self.identity);
                let mut link = if let Some(link) = address.and_then(|value| connect(value).ok()) {
                    link
                } else {
                    let discovered = Self::find_peer(key)?;
                    let link = connect(discovered)?;
                    self.remember_address(key, discovered)?;
                    link
                };
                let mut cursor = Cursor::default();
                while self.pairing.is_paired_hex(key) {
                    let more = self.exchange(key, &mut link, &mut cursor)?;
                    logged = false;
                    if !more {
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                if !logged {
                    tracing::info!(%key,%error,"peer offline");
                    logged = true;
                }
                std::thread::sleep(Duration::from_secs(4));
            }
        }
    }
}

pub(super) fn load(host_dir: &std::path::Path) -> anyhow::Result<BTreeMap<String, Peer>> {
    let mut peers: BTreeMap<String, Peer> = read(&host_dir.join("directory.json"))?;
    for (key, peer) in &mut peers {
        ensure!(peer.machine.key == *key, "invalid saved peer");
        peer.online = false;
    }
    Ok(peers)
}

pub(crate) fn start(host: &Arc<Host>) -> anyhow::Result<()> {
    let host = host.clone();
    std::thread::Builder::new()
        .name("peer-directory".into())
        .spawn(move || {
            let mut workers = BTreeMap::new();
            loop {
                let keys: BTreeSet<_> = host
                    .pairing
                    .identities()
                    .into_iter()
                    .map(|(key, _)| key)
                    .collect();
                workers.retain(|_, worker: &mut std::thread::JoinHandle<()>| !worker.is_finished());
                for key in keys {
                    if workers.contains_key(&key) {
                        continue;
                    }
                    let target = key.clone();
                    let owner = host.clone();
                    match std::thread::Builder::new()
                        .name("peer-updates".into())
                        .spawn(move || owner.follow(&target))
                    {
                        Ok(worker) => {
                            workers.insert(key, worker);
                        }
                        Err(error) => tracing::warn!(%error,"starting peer updates"),
                    }
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        })?;
    Ok(())
}

//! Which other machines the host serves: the ones paired with it, saved in
//! `host/peers.json`, and the ones waiting to be approved.
//!
//! A machine the host does not know is refused with a code it shows its
//! user (`HostMessage::PairingRequired`); approving that code on the host's
//! machine (`deck-host approve <code>`) pairs it for good. The code comes
//! from a handshake's hash, which the client checks against its own, and
//! stays the same while the machine keeps retrying (it sends the code it
//! shows), so the person compares one code, not a new one each attempt.
//!
//! Codes are six digits, so the host rations them: a machine in the middle
//! that asked for codes until one matched the client's would otherwise
//! need only about a million handshakes.

use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use deck_protocol::secure::{fingerprint, key_to_hex, pairing_code};
use deck_protocol::{PairingRequest, paths};
use serde::{Deserialize, Serialize};

/// How long a request waits for approval before it is forgotten.
const REQUEST_LIFETIME: Duration = Duration::from_mins(10);

/// The most requests kept at once, so a stranger on the network cannot grow
/// the list without bound; the oldest gives way.
const MAX_REQUESTS: usize = 16;

/// The most new codes given out in a minute. A person pairing needs one;
/// at this rate, finding a given code by asking takes about two months.
const MAX_CODES_PER_MINUTE: usize = 10;

/// The longest machine name kept, in characters.
const MAX_MACHINE_NAME: usize = 64;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Peer {
    /// The machine's public key, in hex.
    key: String,
    machine: String,
    /// Unix seconds.
    paired_at: u64,
}

struct Request {
    key: Vec<u8>,
    code: String,
    machine: String,
    asked_at: Instant,
}

pub(crate) struct Pairing {
    peers: Mutex<Vec<Peer>>,
    requests: Mutex<Requests>,
}

#[derive(Default)]
struct Requests {
    waiting: Vec<Request>,
    /// When each code of the last minute was given out.
    issued: Vec<Instant>,
}

impl Requests {
    fn forget_expired(&mut self) {
        self.waiting
            .retain(|request| request.asked_at.elapsed() < REQUEST_LIFETIME);
        self.issued
            .retain(|issued| issued.elapsed() < Duration::from_mins(1));
    }
}

/// A machine's name as another machine sent it, made safe to print: no
/// control characters (a terminal escape sequence in the name would act on
/// the terminal of whoever lists the requests) or bidirectional overrides
/// (which could make it read as another line), and not too long.
pub(crate) fn printable_machine_name(name: &str) -> String {
    let reorders = |character: char| matches!(character, '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let printable: String = name
        .chars()
        .filter(|character| !character.is_control() && !reorders(*character))
        .take(MAX_MACHINE_NAME)
        .collect();
    let printable = printable.trim();
    if printable.is_empty() {
        "unnamed machine".to_owned()
    } else {
        printable.to_owned()
    }
}

fn peers_path() -> anyhow::Result<PathBuf> {
    Ok(paths::host_dir()?.join("peers.json"))
}

impl Pairing {
    pub(crate) fn load() -> anyhow::Result<Self> {
        let path = peers_path()?;
        let peers = match std::fs::read_to_string(&path) {
            Ok(json) => serde_json::from_str(&json)
                .with_context(|| format!("parsing {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self {
            peers: Mutex::new(peers),
            requests: Mutex::new(Requests::default()),
        })
    }

    fn lock_requests(&self) -> std::sync::MutexGuard<'_, Requests> {
        let mut requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        requests.forget_expired();
        requests
    }

    pub(crate) fn is_paired(&self, key: &[u8]) -> bool {
        let key = key_to_hex(key);
        self.peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|peer| peer.key == key)
    }

    /// Records that an unknown machine asked to pair, and returns the code
    /// its user is shown. That is the code it already shows (`shown_code`)
    /// while the host is still waiting under it; otherwise a new one from
    /// this connection's handshake, which the client can check. Fails when
    /// the host has given out its ration of codes for the minute.
    pub(crate) fn request(
        &self,
        key: &[u8],
        handshake_hash: &[u8],
        machine: &str,
        shown_code: Option<&str>,
    ) -> anyhow::Result<String> {
        let mut requests = self.lock_requests();
        if let Some(index) = requests
            .waiting
            .iter()
            .position(|request| request.key == key)
        {
            let request = &mut requests.waiting[index];
            if shown_code == Some(request.code.as_str()) {
                request.asked_at = Instant::now();
                machine.clone_into(&mut request.machine);
                return Ok(request.code.clone());
            }
            // The client does not show this code (it restarted, say), so it
            // could not check it: it gets one from this handshake instead.
            requests.waiting.remove(index);
        }
        if requests.issued.len() >= MAX_CODES_PER_MINUTE {
            bail!(
                "more than {MAX_CODES_PER_MINUTE} machines asked this host to pair in the last minute; try again in a minute"
            );
        }
        if requests.waiting.len() >= MAX_REQUESTS {
            requests.waiting.remove(0);
        }
        let code = pairing_code(handshake_hash);
        // Logged here, where the ration bounds how often it can happen.
        tracing::info!(machine, code, "a machine asked to pair");
        requests.issued.push(Instant::now());
        requests.waiting.push(Request {
            key: key.to_vec(),
            code: code.clone(),
            machine: machine.to_owned(),
            asked_at: Instant::now(),
        });
        Ok(code)
    }

    pub(crate) fn requests(&self) -> Vec<PairingRequest> {
        self.lock_requests()
            .waiting
            .iter()
            .map(|request| PairingRequest {
                code: request.code.clone(),
                machine: request.machine.clone(),
                fingerprint: fingerprint(&request.key),
            })
            .collect()
    }

    /// Pairs the machine that was shown `code`, and returns its name.
    pub(crate) fn approve(&self, code: &str) -> anyhow::Result<String> {
        let code = code.trim();
        let request = {
            let mut requests = self.lock_requests();
            let matching = requests
                .waiting
                .iter()
                .filter(|request| request.code == code)
                .count();
            if matching > 1 {
                // Two machines drew the same code: approving either could
                // let in the wrong one. Each gets a new code when it next
                // asks.
                requests.waiting.retain(|request| request.code != code);
                bail!(
                    "{matching} machines were waiting with code {code}, so none was paired; each now shows a new code"
                );
            }
            let index = requests
                .waiting
                .iter()
                .position(|request| request.code == code)
                .with_context(|| {
                    format!("no machine is waiting with code {code}; the code may have expired")
                })?;
            requests.waiting.remove(index)
        };
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        let key = key_to_hex(&request.key);
        let mut updated: Vec<Peer> = peers
            .iter()
            .filter(|peer| peer.key != key)
            .cloned()
            .collect();
        updated.push(Peer {
            key,
            machine: request.machine.clone(),
            paired_at: crate::agents::now(),
        });
        // Saved before it takes effect, so a pairing that could not be
        // saved does not quietly last only until the host restarts.
        let json = serde_json::to_vec_pretty(&updated).context("encoding the paired machines")?;
        paths::write_atomically(&peers_path()?, &json)?;
        *peers = updated;
        Ok(request.machine)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairing() -> Pairing {
        Pairing {
            peers: Mutex::new(Vec::new()),
            requests: Mutex::new(Requests::default()),
        }
    }

    /// A handshake hash whose pairing code is `code`.
    fn hash_for(code: u32) -> Vec<u8> {
        code.to_be_bytes().to_vec()
    }

    #[test]
    fn a_retry_showing_the_code_keeps_it_and_one_that_does_not_gets_a_new_one() {
        let pairing = pairing();
        let first = pairing
            .request(b"key", &hash_for(111_111), "laptop", None)
            .unwrap();
        assert_eq!(first, "111111");
        let kept = pairing
            .request(b"key", &hash_for(222_222), "laptop", Some("111111"))
            .unwrap();
        assert_eq!(kept, "111111");
        let replaced = pairing
            .request(b"key", &hash_for(333_333), "laptop", None)
            .unwrap();
        assert_eq!(replaced, "333333");
        assert_eq!(pairing.requests().len(), 1);
    }

    #[test]
    fn codes_are_rationed_so_a_matching_one_cannot_be_fished_for() {
        let pairing = pairing();
        for attempt in 0..MAX_CODES_PER_MINUTE {
            let code = u32::try_from(attempt).unwrap();
            pairing
                .request(b"key", &hash_for(code), "attacker", None)
                .unwrap();
        }
        let refused = pairing.request(b"other", &hash_for(999_999), "attacker", None);
        assert!(refused.unwrap_err().to_string().contains("try again"));
        // A machine already waiting keeps asking under its code.
        let code = u32::try_from(MAX_CODES_PER_MINUTE - 1).unwrap();
        pairing
            .request(
                b"key",
                &hash_for(code),
                "attacker",
                Some(&format!("{code:06}")),
            )
            .unwrap();
    }

    #[test]
    fn a_code_two_machines_drew_pairs_neither() {
        let pairing = pairing();
        pairing
            .request(b"first", &hash_for(424_242), "one", None)
            .unwrap();
        pairing
            .request(b"second", &hash_for(424_242), "two", None)
            .unwrap();
        let refused = pairing.approve("424242").unwrap_err().to_string();
        assert!(refused.contains("none was paired"), "{refused}");
        assert_eq!(pairing.requests(), Vec::new());
        assert!(!pairing.is_paired(b"first") && !pairing.is_paired(b"second"));
    }

    #[test]
    fn a_machine_name_cannot_drive_the_terminal_it_is_printed_on() {
        assert_eq!(
            printable_machine_name("\u{1b}[2J\u{1b}]0;x\u{7}evil\u{202e}pot\r\n"),
            "[2J]0;xevilpot"
        );
        assert_eq!(printable_machine_name(" \u{1b} "), "unnamed machine");
        assert_eq!(
            printable_machine_name(&"x".repeat(500)).chars().count(),
            MAX_MACHINE_NAME
        );
    }
}

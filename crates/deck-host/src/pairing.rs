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

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use deck_protocol::secure::{fingerprint, key_to_hex, pairing_code};
use deck_protocol::{PairedMachine, PairingRequest, paths};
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
    #[serde(default)]
    paired_at: u64,
}

impl Peer {
    /// Its key as the pairing tools show it, and as `unpair` takes it.
    fn fingerprint(&self) -> &str {
        self.key.get(..16).unwrap_or(&self.key)
    }
}

/// The shortest key prefix `unpair` takes, so a stray word is not read as
/// one.
const MIN_KEY_PREFIX: usize = 4;

struct Request {
    key: Vec<u8>,
    code: String,
    machine: String,
    asked_at: Instant,
}

pub(crate) struct Pairing {
    /// `peers.json`, which every change is saved to before it takes effect.
    path: PathBuf,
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

/// Where an unreadable `path` is moved: `<path>.corrupt`, else the first of
/// `<path>.corrupt.2`, `.corrupt.3`... not taken. Never an existing one:
/// renaming replaces its target, which would lose an earlier damaged file
/// nobody has looked at yet.
fn free_aside_path(path: &Path) -> anyhow::Result<PathBuf> {
    let mut number = 1_u32;
    loop {
        let mut aside = path.as_os_str().to_owned();
        aside.push(".corrupt");
        if number > 1 {
            aside.push(format!(".{number}"));
        }
        let aside = PathBuf::from(aside);
        let taken = aside
            .try_exists()
            .with_context(|| format!("checking whether {} exists", aside.display()))?;
        if !taken {
            return Ok(aside);
        }
        number = number
            .checked_add(1)
            .context("every name to move the unreadable paired machines aside to is taken")?;
    }
}

/// The paired machines saved in `path`, read leniently. Unknown fields are
/// ignored, and an entry that cannot be read is dropped with a warning:
/// that machine must pair again, which fails closed. A file that is not a
/// list at all is moved aside (`free_aside_path`) with an error, and
/// the host starts with no paired machines, so neither does a damaged file
/// keep the host from starting nor does the next approval quietly
/// overwrite what was in it.
fn read_peers(path: &Path) -> anyhow::Result<Vec<Peer>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let entries: Vec<serde_json::Value> = match serde_json::from_slice(&bytes) {
        Ok(entries) => entries,
        Err(error) => {
            let aside = free_aside_path(path)?;
            std::fs::rename(path, &aside).with_context(|| {
                format!(
                    "moving the unreadable {} aside to {}",
                    path.display(),
                    aside.display()
                )
            })?;
            tracing::error!(
                file = %aside.display(),
                %error,
                "the paired machines could not be read, so the file was moved aside and no machine is paired; pair them again"
            );
            return Ok(Vec::new());
        }
    };
    Ok(entries
        .into_iter()
        .filter_map(|entry| match serde_json::from_value::<Peer>(entry) {
            Ok(peer) => Some(peer),
            Err(error) => {
                tracing::warn!(
                    file = %path.display(),
                    %error,
                    "dropped a paired machine that could not be read; it must pair again"
                );
                None
            }
        })
        .collect())
}

impl Pairing {
    pub(crate) fn load_from(path: PathBuf) -> anyhow::Result<Self> {
        let peers = read_peers(&path)?;
        Ok(Self {
            path,
            peers: Mutex::new(peers),
            requests: Mutex::new(Requests::default()),
        })
    }

    fn lock_peers(&self) -> std::sync::MutexGuard<'_, Vec<Peer>> {
        self.peers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Saves `updated` as the paired machines, then makes it so: a change
    /// that could not be saved does not quietly last only until the host
    /// restarts.
    fn replace_peers(&self, peers: &mut Vec<Peer>, updated: Vec<Peer>) -> anyhow::Result<()> {
        let json = serde_json::to_vec_pretty(&updated).context("encoding the paired machines")?;
        paths::write_atomically(&self.path, &json)?;
        *peers = updated;
        Ok(())
    }

    pub(crate) fn identities(&self) -> Vec<(String, String)> {
        // Hand-edited lists can repeat a key in either case. The directory,
        // replication clock and automatic links use the handshake spelling.
        let mut seen = std::collections::BTreeSet::new();
        self.lock_peers()
            .iter()
            .map(|peer| {
                (
                    peer.key.to_ascii_lowercase(),
                    printable_machine_name(&peer.machine),
                )
            })
            .filter(|(key, _)| seen.insert(key.clone()))
            .collect()
    }

    /// The paired machines, oldest first.
    pub(crate) fn paired(&self) -> Vec<PairedMachine> {
        let mut paired: Vec<PairedMachine> = self
            .lock_peers()
            .iter()
            .map(|peer| PairedMachine {
                machine: printable_machine_name(&peer.machine),
                fingerprint: peer.fingerprint().to_owned(),
                paired_at: peer.paired_at,
            })
            .collect();
        paired.sort_by_key(|machine| machine.paired_at);
        paired
    }

    /// Unpairs the one machine named `target` (any case) or whose key starts
    /// with it (at least `MIN_KEY_PREFIX` hex digits). Returns its name and
    /// its key in hex, for closing its connections. Refuses when several
    /// machines match, listing them, rather than guess.
    pub(crate) fn unpair(&self, target: &str) -> anyhow::Result<(String, String)> {
        let target = target.trim();
        if target.is_empty() {
            bail!("name the machine to unpair, or the start of its key");
        }
        let prefix = target.to_ascii_lowercase();
        let is_prefix =
            prefix.len() >= MIN_KEY_PREFIX && prefix.bytes().all(|byte| byte.is_ascii_hexdigit());
        let mut peers = self.lock_peers();
        let mut matching: Vec<&Peer> = peers
            .iter()
            .filter(|peer| {
                peer.machine.eq_ignore_ascii_case(target)
                    || (is_prefix && peer.key.to_ascii_lowercase().starts_with(&prefix))
            })
            .collect();
        // A file edited by hand can list one key twice, or in both cases.
        // That is one machine, not an ambiguity, and every entry for it goes
        // below: `is_paired` ignores case, so one left behind would still
        // admit the machine after it was reported unpaired.
        matching.sort_by_key(|peer| peer.key.to_ascii_lowercase());
        matching.dedup_by(|later, earlier| later.key.eq_ignore_ascii_case(&earlier.key));
        let peer = match matching.as_slice() {
            [] => bail!(
                "no paired machine is named {target} or has a key starting with it; `deck-host pairing` lists them"
            ),
            [peer] => (*peer).clone(),
            several => {
                let names: Vec<String> = several
                    .iter()
                    .map(|peer| {
                        format!(
                            "{} (key {})",
                            printable_machine_name(&peer.machine),
                            peer.fingerprint()
                        )
                    })
                    .collect();
                bail!(
                    "{} paired machines match {target}: {}; give the start of the key instead",
                    several.len(),
                    names.join(", ")
                );
            }
        };
        let updated: Vec<Peer> = peers
            .iter()
            .filter(|kept| !kept.key.eq_ignore_ascii_case(&peer.key))
            .cloned()
            .collect();
        self.replace_peers(&mut peers, updated)?;
        Ok((printable_machine_name(&peer.machine), peer.key))
    }

    fn lock_requests(&self) -> std::sync::MutexGuard<'_, Requests> {
        let mut requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        requests.forget_expired();
        requests
    }

    pub(crate) fn is_paired(&self, key: &[u8]) -> bool {
        self.is_paired_hex(&key_to_hex(key))
    }

    /// `is_paired` for a key already in hex, any case.
    pub(crate) fn is_paired_hex(&self, key: &str) -> bool {
        self.lock_peers()
            .iter()
            .any(|peer| peer.key.eq_ignore_ascii_case(key))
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
        let mut peers = self.lock_peers();
        let key = key_to_hex(&request.key);
        let mut updated: Vec<Peer> = peers
            .iter()
            .filter(|peer| !peer.key.eq_ignore_ascii_case(&key))
            .cloned()
            .collect();
        updated.push(Peer {
            key,
            machine: request.machine.clone(),
            paired_at: crate::agents::now(),
        });
        self.replace_peers(&mut peers, updated)?;
        Ok(request.machine)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_pairing(folder: &tempfile::TempDir) -> Pairing {
        Pairing::load_from(folder.path().join("peers.json")).unwrap()
    }

    /// Pairs a machine through a request and its approval, as a person would.
    fn pair(pairing: &Pairing, key: &[u8], machine: &str, code: u32) {
        let shown = pairing
            .request(key, &hash_for(code), machine, None)
            .unwrap();
        pairing.approve(&shown).unwrap();
    }

    #[test]
    fn unpairing_by_name_or_key_prefix_removes_the_machine_for_good() {
        let folder = tempfile::tempdir().unwrap();
        let pairing = new_pairing(&folder);
        pair(&pairing, &[0xab; 32], "laptop", 111_111);
        pair(&pairing, &[0xcd; 32], "desktop", 222_222);
        let listed = pairing.paired();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[1].fingerprint, "cdcdcdcdcdcdcdcd");

        let (machine, key) = pairing.unpair("LAPTOP").unwrap();
        assert_eq!(machine, "laptop");
        assert_eq!(key, key_to_hex(&[0xab; 32]));
        assert!(!pairing.is_paired(&[0xab; 32]));
        // The prefix as `pairing` lists it, in any case.
        pairing.unpair("CDCD").unwrap();
        assert!(!pairing.is_paired(&[0xcd; 32]));
        // Saved: a host that restarts has forgotten both.
        assert_eq!(new_pairing(&folder).paired(), Vec::new());
    }

    #[test]
    fn unpairing_refuses_an_ambiguous_or_unknown_machine() {
        let folder = tempfile::tempdir().unwrap();
        let pairing = new_pairing(&folder);
        pair(&pairing, &[0xab; 32], "twin", 111_111);
        pair(&pairing, &[0xac; 32], "twin", 222_222);
        let refused = pairing.unpair("twin").unwrap_err().to_string();
        assert!(refused.contains("2 paired machines match"), "{refused}");
        assert!(refused.contains("abababababababab"), "{refused}");
        // Too short to be read as a prefix, and an unknown name.
        assert!(pairing.unpair("ab").is_err());
        assert!(pairing.unpair("nobody").is_err());
        assert!(pairing.unpair("  ").is_err());
        assert_eq!(pairing.paired().len(), 2);
        pairing.unpair("abab").unwrap();
        assert_eq!(pairing.paired().len(), 1);
    }

    #[test]
    fn unpairing_a_machine_listed_twice_removes_every_entry_for_it() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("peers.json");
        let key = key_to_hex(&[0xab; 32]);
        let entries = serde_json::json!([
            {"key": key.to_ascii_uppercase(), "machine": "laptop", "paired_at": 1},
            {"key": key, "machine": "old laptop", "paired_at": 2},
            {"key": key, "machine": "old laptop", "paired_at": 3},
        ]);
        std::fs::write(&path, entries.to_string()).unwrap();
        let pairing = Pairing::load_from(path.clone()).unwrap();
        assert_eq!(pairing.identities().len(), 1);
        assert_eq!(pairing.identities()[0].0, key);
        pairing.unpair("old laptop").unwrap();
        assert!(!pairing.is_paired(&[0xab; 32]));
        assert_eq!(Pairing::load_from(path).unwrap().paired(), Vec::new());
    }

    #[test]
    fn an_unreadable_entry_is_dropped_and_the_rest_kept() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("peers.json");
        std::fs::write(
            &path,
            r#"[
                {"key": "abab", "machine": "kept", "paired_at": 5, "added_later": true},
                {"machine": "no key"},
                {"key": "cdcd", "machine": "no date"}
            ]"#,
        )
        .unwrap();
        let pairing = Pairing::load_from(path).unwrap();
        let names: Vec<String> = pairing
            .paired()
            .into_iter()
            .map(|paired| paired.machine)
            .collect();
        assert_eq!(names, vec!["no date", "kept"]);
    }

    #[test]
    fn a_file_that_will_not_parse_is_moved_aside_not_overwritten() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("peers.json");
        std::fs::write(&path, "{ not json").unwrap();
        let pairing = Pairing::load_from(path.clone()).unwrap();
        assert_eq!(pairing.paired(), Vec::new());
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(folder.path().join("peers.json.corrupt")).unwrap(),
            "{ not json"
        );
        // Pairing again writes a new file and leaves the damaged one alone.
        pair(&pairing, &[0xab; 32], "laptop", 111_111);
        assert_eq!(Pairing::load_from(path.clone()).unwrap().paired().len(), 1);
        assert_eq!(
            std::fs::read_to_string(folder.path().join("peers.json.corrupt")).unwrap(),
            "{ not json"
        );
        // A second damaged file goes beside the first, not over it.
        std::fs::write(&path, "null").unwrap();
        assert_eq!(Pairing::load_from(path).unwrap().paired(), Vec::new());
        assert_eq!(
            std::fs::read_to_string(folder.path().join("peers.json.corrupt")).unwrap(),
            "{ not json"
        );
        assert_eq!(
            std::fs::read_to_string(folder.path().join("peers.json.corrupt.2")).unwrap(),
            "null"
        );
    }

    /// A handshake hash whose pairing code is `code`.
    fn hash_for(code: u32) -> Vec<u8> {
        code.to_be_bytes().to_vec()
    }

    #[test]
    fn a_retry_showing_the_code_keeps_it_and_one_that_does_not_gets_a_new_one() {
        let folder = tempfile::tempdir().unwrap();
        let pairing = new_pairing(&folder);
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
        let folder = tempfile::tempdir().unwrap();
        let pairing = new_pairing(&folder);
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
        let folder = tempfile::tempdir().unwrap();
        let pairing = new_pairing(&folder);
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

//! Asking every paired machine at once, and the one poll behind Home's
//! overview, the count on the home button and the badges on agents' tabs.
use crate::style::Indicator;
use deck_protocol::control::{Command, Directory, JobOrigin, Link, Machine, Reply, Session};
use deck_protocol::overview::{Load, Overview};
use deck_protocol::{SurfaceIcon, SurfaceId};
use gpui_kit::{App, AppContext as _, Context, Entity, Global, Task};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// The local host already hears from its peers every few seconds, so the
/// badges cost one local request.
const BADGES: Duration = Duration::from_secs(2);
const WATCHED: Duration = Duration::from_secs(Load::PERIOD);
/// A visible overview draws after every poll. A machine that does not answer
/// delays that by the wait, a connection and a request, 12 s in all.
const UNWATCHED: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Answer<T> {
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) reply: Result<T, String>,
}

/// Every machine at once, so one that is slow to answer delays the others
/// no longer than its own timeout.
pub(crate) fn ask<T: Send>(
    directory: &Directory,
    name: &str,
    call: impl Fn(Link) -> anyhow::Result<T> + Sync,
) -> Vec<Answer<T>> {
    let machines = std::iter::once((&directory.local, true)).chain(
        directory
            .peers
            .iter()
            .map(|peer| (&peer.machine, peer.online)),
    );
    let call = &call;
    std::thread::scope(|scope| {
        let threads: Vec<_> = machines
            .map(|(machine, online)| {
                let thread = online.then(|| {
                    std::thread::Builder::new()
                        .name(name.into())
                        .spawn_scoped(scope, move || call(Link::target(directory, &machine.key)?))
                });
                (machine, thread)
            })
            .collect();
        threads
            .into_iter()
            .map(|(machine, thread)| Answer {
                key: machine.key.clone(),
                name: machine.name.clone(),
                reply: match thread {
                    None => Err("Offline".into()),
                    Some(thread) => thread
                        .map_err(anyhow::Error::from)
                        .and_then(|thread| {
                            thread
                                .join()
                                .map_err(|_| anyhow::anyhow!("request stopped unexpectedly"))?
                        })
                        .map_err(|error| format!("{error:#}")),
                },
            })
            .collect()
    })
}

/// Whether an agent stays stopped until the Captain acts.
pub(crate) fn needs_you(session: &Session) -> bool {
    indicator(session.icon, &session.state).is_some_and(stopped)
}

fn stopped(indicator: Indicator) -> bool {
    matches!(indicator, Indicator::Approval | Indicator::Failed)
}

fn agent(icon: SurfaceIcon) -> bool {
    matches!(icon, SurfaceIcon::ClaudeCode | SurfaceIcon::Codex)
}

/// The badge that an agent's state alone gives its icon. [`Fleet::badges`]
/// adds those of idle agents.
pub(crate) fn indicator(icon: SurfaceIcon, state: &str) -> Option<Indicator> {
    if !agent(icon) {
        return None;
    }
    match state {
        "working" => Some(Indicator::Working),
        "approval" => Some(Indicator::Approval),
        "failed" => Some(Indicator::Failed),
        _ => None,
    }
}

/// A machine's key and one of its sessions.
pub(crate) type Key = (String, SurfaceId);
pub(crate) type Badges = HashMap<Key, Indicator>;

fn reachable(directory: &Directory) -> impl Iterator<Item = &Machine> {
    let online = directory.peers.iter().filter(|peer| peer.online);
    std::iter::once(&directory.local).chain(online.map(|peer| &peer.machine))
}

/// Whether each idle agent waits for background work: its own commands or
/// Deck jobs it started on any machine. None while unknown. Jobs last seen
/// on a machine that is now offline count: it may only be asleep.
struct Waits<'a>(HashSet<&'a JobOrigin>);

impl<'a> Waits<'a> {
    fn new(directory: &'a Directory) -> Self {
        let peers = directory.peers.iter().map(|peer| &peer.machine);
        let machines = std::iter::once(&directory.local).chain(peers);
        Self(machines.flat_map(|machine| &machine.awaited_by).collect())
    }

    fn get(&self, machine: &Machine, session: &Session) -> Option<bool> {
        let origin = JobOrigin {
            machine: machine.name.clone(),
            session: session.id,
        };
        if self.0.contains(&origin) {
            return Some(true);
        }
        session.awaits
    }
}

fn idle(state: &str) -> bool {
    matches!(state, "idle" | "online")
}

fn badges(directory: &Directory, previous: &Badges, settling: &HashSet<Key>) -> Badges {
    let waits = Waits::new(directory);
    let mut badges = Badges::new();
    for machine in reachable(directory) {
        for session in &machine.sessions {
            if !agent(session.icon) {
                continue;
            }
            let key = (machine.key.clone(), session.id);
            let badge = if idle(&session.state) {
                match waits.get(machine, session) {
                    Some(true) => Some(Indicator::Waiting),
                    Some(false) if !settling.contains(&key) => None,
                    // The answer comes within a poll or two. Until then the
                    // badge would only flicker.
                    _ => previous
                        .get(&key)
                        .copied()
                        .filter(|badge| matches!(badge, Indicator::Working | Indicator::Waiting)),
                }
            } else {
                indicator(session.icon, &session.state)
            };
            badges.extend(badge.map(|badge| (key, badge)));
        }
    }
    badges
}

#[derive(Default)]
pub(crate) struct Fleet {
    badges: Badges,
    /// Agents that have work under way, so that one going idle has finished.
    busy: HashSet<Key>,
    /// Those of them that the last poll found with nothing left to wait for.
    /// A job on another machine reaches the local host at their next
    /// exchange, up to 2 s later. So with other machines paired, an agent is
    /// finished only if the next poll agrees.
    settling: HashSet<Key>,
    /// Those that finished and have not been looked at since, on this client
    /// or another. Kept only while this client runs.
    finished: HashSet<Key>,
    machines: Vec<Answer<Overview>>,
    /// Why this machine's host could not be asked at all.
    error: Option<String>,
    watched: Option<Instant>,
    poll: Option<Task<()>>,
}

struct Shared(Entity<Fleet>);
impl Global for Shared {}

/// Starts the poll, which runs until the client exits.
pub(crate) fn register(cx: &mut App) {
    shared(cx).update(cx, Fleet::poll);
}

/// The client's one copy. Observe it to redraw when it changes.
pub(crate) fn shared(cx: &mut App) -> Entity<Fleet> {
    if let Some(shared) = cx.try_global::<Shared>() {
        return shared.0.clone();
    }
    let fleet = cx.new(|_| Fleet::default());
    cx.set_global(Shared(fleet.clone()));
    fleet
}

/// The badge of one session, if the fleet is already being read.
pub(crate) fn badge(key: &Key, cx: &App) -> Option<Indicator> {
    let fleet = cx.try_global::<Shared>()?.0.read(cx);
    fleet.badges.get(key).copied()
}

impl Fleet {
    /// How many agents are stopped until the Captain acts.
    pub(crate) fn waiting(&self) -> usize {
        self.badges
            .values()
            .filter(|indicator| stopped(**indicator))
            .count()
    }

    pub(crate) fn badges(&self) -> &Badges {
        &self.badges
    }

    /// The agent's tab is on screen.
    pub(crate) fn seen(&mut self, key: &Key, cx: &mut Context<'_, Self>) {
        if self.finished.remove(key) {
            self.badges.remove(key);
            cx.notify();
            // Clients on other machines drop their mark once they hear of it
            // from the agent's host.
            let (machine, session) = key.clone();
            cx.background_executor()
                .spawn(async move {
                    let told = Link::local()
                        .and_then(|mut link| link.directory())
                        .and_then(|directory| Link::target(&directory, &machine))
                        .and_then(|mut link| link.call(Command::Seen(session)));
                    if let Err(error) = told {
                        tracing::warn!(session = session.0, "marking an agent as seen: {error:#}");
                    }
                })
                .detach();
        }
    }

    fn note_finished(&mut self, directory: &Directory) {
        let waits = Waits::new(directory);
        for machine in reachable(directory) {
            // A machine that is offline keeps its marks: its agents may
            // finish before it is back.
            let open = |key: &Key| {
                key.0 != machine.key || machine.sessions.iter().any(|session| session.id == key.1)
            };
            self.busy.retain(open);
            self.settling.retain(open);
            self.finished.retain(open);
            for session in &machine.sessions {
                if !agent(session.icon) {
                    continue;
                }
                let key = (machine.key.clone(), session.id);
                let state = session.state.as_str();
                let waits = idle(state).then(|| waits.get(machine, session));
                let settled = self.settling.remove(&key) || directory.peers.is_empty();
                match (state, waits) {
                    // "waiting" is an agent in `deck wait`, mid-turn.
                    ("working" | "approval" | "waiting", _) | (_, Some(Some(true))) => {
                        self.finished.remove(&key);
                        self.busy.insert(key);
                    }
                    (_, Some(None)) => {}
                    (_, Some(Some(false))) if session.seen => {
                        self.busy.remove(&key);
                        self.finished.remove(&key);
                    }
                    (_, Some(Some(false))) => {
                        if !self.busy.contains(&key) {
                            continue;
                        }
                        if settled {
                            self.busy.remove(&key);
                            self.finished.insert(key);
                        } else {
                            self.settling.insert(key);
                        }
                    }
                    _ => {
                        self.busy.remove(&key);
                        self.finished.remove(&key);
                    }
                }
            }
        }
    }

    pub(crate) fn machines(&self) -> &[Answer<Overview>] {
        &self.machines
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Called by the overview each time it draws. A hidden one does not
    /// draw, so the machines are then left alone.
    pub(crate) fn watch(&mut self, cx: &mut Context<'_, Self>) {
        let starting = !self.watching();
        self.watched = Some(Instant::now());
        if starting {
            // Replacing the task drops its wait, so opening the tab asks now.
            self.poll(cx);
        }
    }

    fn watching(&self) -> bool {
        self.watched
            .is_some_and(|drawn| drawn.elapsed() < UNWATCHED)
    }

    fn poll(&mut self, cx: &mut Context<'_, Self>) {
        self.poll = Some(cx.spawn(async move |this, cx| {
            loop {
                let Ok(watching) = this.read_with(cx, |this, _| this.watching()) else {
                    return;
                };
                let found = cx
                    .background_executor()
                    .spawn(async move { read(watching) })
                    .await;
                let Ok(()) = this.update(cx, |this, cx| {
                    if this.apply(found) {
                        cx.notify();
                    }
                }) else {
                    return;
                };
                let wait = if watching { WATCHED } else { BADGES };
                cx.background_executor().timer(wait).await;
            }
        }));
    }

    /// Whether to draw what was found.
    fn apply(&mut self, found: anyhow::Result<Status>) -> bool {
        let mut draw = false;
        let error = match found {
            Ok((directory, machines)) => {
                self.note_finished(&directory);
                let mut badges = badges(&directory, &self.badges, &self.settling);
                for machine in reachable(&directory) {
                    let finished = self.finished.iter().filter(|key| key.0 == machine.key);
                    badges.extend(finished.map(|key| (key.clone(), Indicator::Finished)));
                }
                draw |= self.badges != badges;
                self.badges = badges;
                if let Some(machines) = machines {
                    self.machines = machines;
                    // Even if nothing changed, as when every machine repeats
                    // its error. Drawing is what keeps the overview watched.
                    draw = true;
                }
                None
            }
            Err(error) => Some(format!("{error:#}")),
        };
        if self.error != error {
            if let Some(error) = &error {
                tracing::warn!("reading the machines' status: {error}");
            }
            self.error = error;
            draw = true;
        }
        draw
    }
}

type Status = (Directory, Option<Vec<Answer<Overview>>>);

fn read(watching: bool) -> anyhow::Result<Status> {
    let directory = Link::local()?.directory()?;
    let machines = watching.then(|| {
        ask(&directory, "machine-overview", |mut link| {
            match link.call(Command::Overview)? {
                Reply::Overview(overview) => Ok(*overview),
                _ => anyhow::bail!("unexpected reply about this machine"),
            }
        })
    });
    Ok((directory, machines))
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::control::Peer;

    fn machine(key: &str, sessions: &[(u64, SurfaceIcon, &str)]) -> Machine {
        Machine {
            key: key.into(),
            sessions: sessions
                .iter()
                .map(|(id, icon, state)| Session {
                    id: SurfaceId(*id),
                    icon: *icon,
                    title: String::new(),
                    directory: String::new(),
                    project: None,
                    state: (*state).into(),
                    awaits: Some(false),
                    seen: false,
                })
                .collect(),
            ..Machine::default()
        }
    }

    fn local(state: &str) -> Directory {
        Directory {
            local: machine("desktop", &[(1, SurfaceIcon::ClaudeCode, state)]),
            peers: vec![],
        }
    }

    #[test]
    fn a_watched_poll_draws_even_when_the_same_error_comes_back() {
        let mut fleet = Fleet::default();
        let failed = || Answer {
            key: "desktop".into(),
            name: "desktop".into(),
            reply: Err("damaged job file".into()),
        };
        assert!(fleet.apply(Ok((local("idle"), Some(vec![failed()])))));
        assert!(fleet.apply(Ok((local("idle"), Some(vec![failed()])))));
        // Badges alone draw only when they change, and keep the answers.
        assert!(!fleet.apply(Ok((local("idle"), None))));
        assert!(fleet.apply(Ok((local("working"), None))));
        assert_eq!(fleet.waiting(), 0);
        assert_eq!(fleet.machines(), [failed()]);
        assert!(fleet.apply(Err(anyhow::anyhow!("no host"))));
        assert!(!fleet.apply(Err(anyhow::anyhow!("no host"))));
        assert!(fleet.apply(Ok((local("working"), None))));
    }

    #[test]
    fn badges_are_for_active_and_stopped_agents_on_reachable_machines() {
        let peer = |key, online, state| Peer {
            machine: machine(key, &[(1, SurfaceIcon::Codex, state)]),
            address: None,
            online,
            seen: None,
        };
        let directory = Directory {
            local: machine(
                "local",
                &[
                    (1, SurfaceIcon::ClaudeCode, "approval"),
                    (2, SurfaceIcon::ClaudeCode, "working"),
                    (3, SurfaceIcon::Codex, "idle"),
                    (4, SurfaceIcon::Terminal, "failed"),
                ],
            ),
            peers: vec![peer("mac", true, "failed"), peer("pc", false, "approval")],
        };
        let mut fleet = Fleet::default();
        fleet.apply(Ok((directory, None)));
        // Session numbers repeat across machines.
        let expected = Badges::from([
            (("local".into(), SurfaceId(1)), Indicator::Approval),
            (("local".into(), SurfaceId(2)), Indicator::Working),
            (("mac".into(), SurfaceId(1)), Indicator::Failed),
        ]);
        assert_eq!(*fleet.badges(), expected);
        assert_eq!(fleet.waiting(), 2);
    }

    #[test]
    fn an_agent_is_finished_once_its_work_ends_until_it_works_again_or_closes() {
        let mut fleet = Fleet::default();
        let mut badge = |directory| {
            fleet.apply(Ok((directory, None)));
            fleet.badges().values().next().copied()
        };
        // Idle since before the client started.
        assert_eq!(badge(local("idle")), None);
        for (state, shown) in [
            ("working", Some(Indicator::Working)),
            ("waiting", None),
            ("idle", Some(Indicator::Finished)),
            ("idle", Some(Indicator::Finished)),
            ("working", Some(Indicator::Working)),
            ("ended", None),
            ("idle", None),
            ("approval", Some(Indicator::Approval)),
            ("online", Some(Indicator::Finished)),
        ] {
            assert_eq!(badge(local(state)), shown, "{state}");
        }
        let closed = Directory {
            local: machine("desktop", &[]),
            peers: vec![],
        };
        assert_eq!(badge(closed), None);
        assert_eq!(badge(local("idle")), None);
    }

    #[test]
    fn an_agent_is_finished_only_once_the_background_work_it_awaits_ends() {
        let mut fleet = Fleet::default();
        let mut badge = |directory| {
            fleet.apply(Ok((directory, None)));
            fleet.badges().values().next().copied()
        };
        let idle = |awaits| {
            let mut directory = local("idle");
            directory.local.sessions[0].awaits = awaits;
            directory
        };
        // Its machine has a name of its own, which jobs record.
        let job_on_mac = |online| {
            let mut directory = idle(Some(false));
            directory.local.name = "GLADOS".into();
            let mut mac = machine("mac", &[]);
            mac.awaited_by = vec![JobOrigin {
                machine: "GLADOS".into(),
                session: SurfaceId(1),
            }];
            directory.peers = vec![Peer {
                machine: mac,
                address: None,
                online,
                seen: None,
            }];
            directory
        };
        let mut unheard = job_on_mac(true);
        unheard.peers[0].machine.awaited_by.clear();
        let job_ended = || unheard.clone();
        for (step, directory, shown) in [
            ("before anything ran", idle(None), None),
            ("a turn", local("working"), Some(Indicator::Working)),
            ("not known yet", idle(None), Some(Indicator::Working)),
            ("its command", idle(Some(true)), Some(Indicator::Waiting)),
            ("still not known", idle(None), Some(Indicator::Waiting)),
            ("a job", job_on_mac(true), Some(Indicator::Waiting)),
            ("all ended", idle(Some(false)), Some(Indicator::Finished)),
            ("a later job", job_on_mac(true), Some(Indicator::Waiting)),
            (
                "its machine offline",
                job_on_mac(false),
                Some(Indicator::Waiting),
            ),
            ("still offline", job_on_mac(false), Some(Indicator::Waiting)),
            ("back, job ended", job_ended(), Some(Indicator::Waiting)),
            ("confirmed", job_ended(), Some(Indicator::Finished)),
            // A job elsewhere shows up here only at that machine's next
            // update, which can be after its agent went idle.
            ("a turn", local("working"), Some(Indicator::Working)),
            ("job not heard of", job_ended(), Some(Indicator::Working)),
            ("job heard of", job_on_mac(true), Some(Indicator::Waiting)),
        ] {
            assert_eq!(badge(directory), shown, "{step}");
        }
        assert_eq!(fleet.waiting(), 0);
    }

    #[test]
    fn an_agent_looked_at_on_another_machine_loses_its_mark_until_it_works_again() {
        let mut fleet = Fleet::default();
        let mut badge = |state, seen| {
            let mut directory = local(state);
            directory.local.sessions[0].seen = seen;
            fleet.apply(Ok((directory, None)));
            fleet.badges().values().next().copied()
        };
        for (state, seen, shown) in [
            ("working", false, Some(Indicator::Working)),
            ("idle", false, Some(Indicator::Finished)),
            ("idle", true, None),
            // Its host restarted, which forgets that it was seen.
            ("idle", false, None),
            ("working", false, Some(Indicator::Working)),
            // Seen elsewhere before this client noticed that it finished.
            ("idle", true, None),
            ("working", false, Some(Indicator::Working)),
            ("idle", false, Some(Indicator::Finished)),
        ] {
            assert_eq!(badge(state, seen), shown, "{state} {seen}");
        }
    }

    #[test]
    fn work_that_ends_while_its_machine_is_offline_still_counts() {
        let peer = |online, state| Directory {
            peers: vec![Peer {
                machine: machine("mac", &[(1, SurfaceIcon::Codex, state)]),
                address: None,
                online,
                seen: None,
            }],
            local: machine("desktop", &[]),
        };
        let mut fleet = Fleet::default();
        fleet.apply(Ok((peer(true, "working"), None)));
        fleet.apply(Ok((peer(false, "working"), None)));
        assert!(fleet.badges().is_empty());
        for _ in 0..2 {
            fleet.apply(Ok((peer(true, "idle"), None)));
        }
        let key = ("mac".to_owned(), SurfaceId(1));
        assert_eq!(fleet.badges().get(&key), Some(&Indicator::Finished));
        fleet.apply(Ok((peer(false, "idle"), None)));
        assert!(fleet.badges().is_empty());
        assert!(fleet.finished.contains(&key));
    }
}

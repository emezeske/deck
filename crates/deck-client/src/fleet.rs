//! Asking every paired machine at once, and the one poll behind Home's
//! overview, the count on the home button and the badges on agents' tabs.
use crate::style::Indicator;
use deck_protocol::control::{Command, Directory, Link, Machine, Reply, Session};
use deck_protocol::overview::{Load, Overview};
use deck_protocol::{SurfaceIcon, SurfaceId};
use gpui_kit::{App, AppContext as _, Context, Entity, Global, Task};
use std::collections::HashMap;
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

/// The badge on an agent's icon. An idle agent has none.
pub(crate) fn indicator(icon: SurfaceIcon, state: &str) -> Option<Indicator> {
    if !matches!(icon, SurfaceIcon::ClaudeCode | SurfaceIcon::Codex) {
        return None;
    }
    match state {
        "working" => Some(Indicator::Working),
        "approval" => Some(Indicator::Approval),
        "failed" => Some(Indicator::Failed),
        _ => None,
    }
}

/// By machine key and session.
pub(crate) type Badges = HashMap<(String, SurfaceId), Indicator>;

fn badges(directory: &Directory) -> Badges {
    let online = directory.peers.iter().filter(|peer| peer.online);
    std::iter::once(&directory.local)
        .chain(online.map(|peer| &peer.machine))
        .flat_map(|machine: &Machine| {
            machine.sessions.iter().filter_map(|session| {
                let indicator = indicator(session.icon, &session.state)?;
                Some(((machine.key.clone(), session.id), indicator))
            })
        })
        .collect()
}

#[derive(Default)]
pub(crate) struct Fleet {
    badges: Badges,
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
            Ok((badges, machines)) => {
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

type Status = (Badges, Option<Vec<Answer<Overview>>>);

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
    Ok((badges(&directory), machines))
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::control::Peer;

    #[test]
    fn a_watched_poll_draws_even_when_the_same_error_comes_back() {
        let mut fleet = Fleet::default();
        let failed = || Answer {
            key: "desktop".into(),
            name: "desktop".into(),
            reply: Err("damaged job file".into()),
        };
        let none = Badges::new;
        assert!(fleet.apply(Ok((none(), Some(vec![failed()])))));
        assert!(fleet.apply(Ok((none(), Some(vec![failed()])))));
        // Badges alone draw only when they change, and keep the answers.
        assert!(!fleet.apply(Ok((none(), None))));
        let working = Badges::from([(("desktop".into(), SurfaceId(1)), Indicator::Working)]);
        assert!(fleet.apply(Ok((working.clone(), None))));
        assert_eq!(fleet.waiting(), 0);
        assert_eq!(fleet.machines(), [failed()]);
        assert!(fleet.apply(Err(anyhow::anyhow!("no host"))));
        assert!(!fleet.apply(Err(anyhow::anyhow!("no host"))));
        assert!(fleet.apply(Ok((working, None))));
    }

    #[test]
    fn badges_are_for_active_and_stopped_agents_on_reachable_machines() {
        let session = |id, icon, state: &str| Session {
            id: SurfaceId(id),
            icon,
            title: String::new(),
            directory: String::new(),
            project: None,
            state: state.into(),
        };
        let machine = |key: &str, sessions| Machine {
            key: key.into(),
            sessions,
            ..Machine::default()
        };
        let peer = |key, online, state| Peer {
            machine: machine(key, vec![session(1, SurfaceIcon::Codex, state)]),
            address: None,
            online,
            seen: None,
        };
        let directory = Directory {
            local: machine(
                "local",
                vec![
                    session(1, SurfaceIcon::ClaudeCode, "approval"),
                    session(2, SurfaceIcon::ClaudeCode, "working"),
                    session(3, SurfaceIcon::Codex, "idle"),
                    session(4, SurfaceIcon::Terminal, "failed"),
                ],
            ),
            peers: vec![peer("mac", true, "failed"), peer("pc", false, "approval")],
        };
        // Session numbers repeat across machines.
        let expected = Badges::from([
            (("local".into(), SurfaceId(1)), Indicator::Approval),
            (("local".into(), SurfaceId(2)), Indicator::Working),
            (("mac".into(), SurfaceId(1)), Indicator::Failed),
        ]);
        assert_eq!(badges(&directory), expected);
        let mut fleet = Fleet::default();
        fleet.apply(Ok((expected, None)));
        assert_eq!(fleet.waiting(), 2);
    }
}

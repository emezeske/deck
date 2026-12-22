//! The background commands of every agent on this machine, for the overview
//! and to tell an agent that waits for one from an agent that is finished.
//! Each session's owner has them in its conversation journal.
use super::{jobs, lock, upgrade::latest_status};
use crate::{Host, RunningSurface};
use deck_protocol::{
    SurfaceId,
    control::Session,
    live::{Action, Cursor, Event, OWN_TURN, Page, Request, STATUS_VERSION, Work},
};
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

/// An owner gets several seconds to answer, as long as a client waits for
/// the whole overview. One stuck owner must not hide the machine's load and
/// jobs, so past this the overview shows what the owners last reported.
const PATIENCE: Duration = Duration::from_millis(500);

/// An agent's activity and when it entered it, as in `Workbench::since`.
type Entered = (String, Option<u64>);

#[derive(Clone, Default)]
struct Known {
    /// What the agent was doing when the last complete read began. An agent
    /// reports its commands before it reports going idle, so a read that
    /// began after that has every command it left running.
    entered: Option<Entered>,
    /// Where the last read ended. An overview asks every few seconds, and
    /// from here an owner sends only what is new.
    cursor: Option<Cursor>,
    commands: Vec<Work>,
    /// Logged once, not at every request.
    failure: Option<String>,
}

#[derive(Default)]
struct State {
    known: BTreeMap<SurfaceId, Known>,
    /// One thread at a time asks the owners.
    reading: bool,
    stopping: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    read: Condvar,
}

impl Shared {
    fn wait(&self, limit: Duration) -> std::sync::MutexGuard<'_, State> {
        self.read
            .wait_timeout_while(lock(&self.state), limit, |state| state.reading)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }
}

#[derive(Default)]
pub(super) struct Commands(Arc<Shared>);

impl Drop for Commands {
    fn drop(&mut self) {
        lock(&self.0.state).stopping = true;
        // Longer than one owner may take to answer.
        if self.0.wait(Duration::from_secs(6)).reading {
            tracing::warn!("the background command reader did not stop");
        }
    }
}

/// Ends a read however its thread ends, or later reads would never start.
struct Reading(Arc<Shared>);

impl Drop for Reading {
    fn drop(&mut self) {
        lock(&self.0.state).reading = false;
        self.0.read.notify_all();
    }
}

struct Conversation {
    id: SurfaceId,
    name: String,
    surface: Arc<RunningSurface>,
    entered: Option<Entered>,
}

/// Which owners to ask.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    All,
    /// The idle agents whose commands are unknown or may end. An idle agent
    /// cannot start one, so the others are left alone.
    Idle,
}

fn idle((state, _): &Entered) -> bool {
    matches!(state.as_str(), "idle" | "online")
}

/// Whether to ask an agent again, if it is idle.
fn stale(known: Option<&Known>, entered: Option<&Entered>) -> bool {
    entered.is_some_and(idle)
        && known.is_none_or(|known| {
            known.entered.as_ref() != entered || known.commands.iter().any(|work| work.running)
        })
}

/// Whether an agent waits for a command of its own. None while unknown.
fn awaits(known: Option<&Known>, entered: Option<&Entered>) -> Option<bool> {
    // An agent that never reported a state has run nothing.
    let Some(entered) = entered else {
        return Some(false);
    };
    // Not for a working agent: it may go idle before the caller reads its
    // state, with new commands running.
    let known = known.filter(|known| idle(entered) && known.entered.as_ref() == Some(entered))?;
    Some(known.commands.iter().any(Work::awaited))
}

impl Commands {
    fn read(&self, mut conversations: Vec<Conversation>, ask: Ask) {
        {
            let mut state = lock(&self.0.state);
            // Keeps nothing for a session that ended.
            state
                .known
                .retain(|id, _| conversations.iter().any(|item| item.id == *id));
            if ask == Ask::Idle {
                conversations.retain(|conversation| {
                    let known = state.known.get(&conversation.id);
                    stale(known, conversation.entered.as_ref())
                });
            }
            if state.reading || conversations.is_empty() {
                return;
            }
            state.reading = true;
        }
        // A thread that fails to start drops this, which takes the lock.
        let reading = Reading(self.0.clone());
        let started = std::thread::Builder::new()
            .name("agent-commands".into())
            .spawn(move || {
                for conversation in conversations {
                    // Not locked during the read: overviews use what is
                    // known in the meantime.
                    let mut known = {
                        let state = lock(&reading.0.state);
                        if state.stopping {
                            return;
                        }
                        state
                            .known
                            .get(&conversation.id)
                            .cloned()
                            .unwrap_or_default()
                    };
                    if known.refresh(&conversation) {
                        known.entered = conversation.entered;
                    }
                    lock(&reading.0.state).known.insert(conversation.id, known);
                }
            });
        if let Err(error) = started {
            tracing::warn!("starting the background command reader: {error}");
        }
    }
}

impl Known {
    /// Whether that is the last word for now. An owner that cannot answer
    /// counts as running nothing, or its agent would never look finished.
    fn refresh(&mut self, conversation: &Conversation) -> bool {
        let read = self.read(|action| {
            let request = Request {
                version: STATUS_VERSION,
                action,
            };
            conversation
                .surface
                .program
                .live(conversation.name.clone(), Box::new(request))
        });
        let error = match read {
            Ok(complete) => {
                self.failure = None;
                return complete;
            }
            Err(error) => error,
        };
        let failure = format!("{error:#}");
        if self.failure.as_ref() != Some(&failure) {
            tracing::warn!(
                session = conversation.id.0,
                "reading background commands: {failure}"
            );
        }
        *self = Self {
            failure: Some(failure),
            ..Self::default()
        };
        true
    }

    /// Whether it got everything there was.
    fn read(
        &mut self,
        mut call: impl FnMut(Action) -> anyhow::Result<Box<Page>>,
    ) -> anyhow::Result<bool> {
        let page = call(Action::Read {
            after: self.cursor.clone(),
        })?;
        let draft_revision = page
            .state
            .as_ref()
            .map(|state| state.draft.revision)
            .or_else(|| Some(self.cursor.as_ref()?.draft_revision))
            .unwrap_or_default();
        let sequence = match page.entries.last() {
            Some(entry) => entry.sequence,
            None if page.reset => 0,
            None => self.cursor.as_ref().map_or(0, |cursor| cursor.sequence),
        };
        let cursor = Cursor {
            draft_revision,
            launch: page.launch.clone(),
            sequence,
        };
        if page.reset {
            // Too much is new for one page, or the agent restarted.
            let Ok(status) = latest_status(page, call)? else {
                // The next request starts over from the same cursor.
                return Ok(false);
            };
            self.commands = status.map_or_default(|status| status.commands);
        } else if let Some(status) = page.entries.into_iter().rev().find_map(|entry| {
            let Event::Status(status) = entry.event else {
                return None;
            };
            Some(status)
        }) {
            self.commands = status.commands;
        }
        self.cursor = Some(cursor);
        Ok(true)
    }
}

impl Host {
    fn conversations(&self) -> Vec<Conversation> {
        let surfaces = self.lock_surfaces();
        let saved = self.lock_saved();
        let since = lock(&self.work.since);
        let records = saved.surfaces.iter().filter(|record| record.kind.native());
        records
            .filter_map(|record| {
                Some(Conversation {
                    id: record.id,
                    name: record.agent_session.clone()?,
                    surface: surfaces.get(&record.id)?.clone(),
                    entered: since.get(&record.id).cloned(),
                })
            })
            .collect()
    }

    /// Asks idle agents what they left running, without waiting for the
    /// answers: `awaits` has them at a later request.
    pub(super) fn check_commands(&self) {
        self.work.commands.read(self.conversations(), Ask::Idle);
    }

    /// For each agent, whether it waits for a background command of its own.
    /// None while that is unknown. See `Session::awaits`.
    pub(super) fn awaits(&self) -> BTreeMap<SurfaceId, Option<bool>> {
        let conversations = self.conversations();
        let state = lock(&self.work.commands.0.state);
        conversations
            .into_iter()
            .map(|conversation| {
                let known = state.known.get(&conversation.id);
                (
                    conversation.id,
                    awaits(known, conversation.entered.as_ref()),
                )
            })
            .collect()
    }

    /// Those running and those that finished as recently as a job the
    /// overview still lists. Leaves out a turn an agent started by itself:
    /// that is the agent working, which its state already says.
    pub(super) fn agent_commands(&self, sessions: &[Session]) -> BTreeMap<SurfaceId, Vec<Work>> {
        let mut conversations = self.conversations();
        conversations.retain(|item| sessions.iter().any(|session| session.id == item.id));
        self.work.commands.read(conversations, Ask::All);
        let oldest = super::now().saturating_sub(jobs::RECENT.as_secs());
        let state = self.work.commands.0.wait(PATIENCE);
        let listed = |work: &&Work| {
            work.id != OWN_TURN
                && (work.running || work.finished.is_some_and(|time| time >= oldest))
        };
        state
            .known
            .iter()
            .map(|(id, known)| {
                let commands = known.commands.iter().filter(listed);
                (*id, commands.cloned().collect())
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deck_protocol::live::{Draft, Driver, Launch, PAGE, Provider, Status};

    #[test]
    fn an_idle_agent_waits_for_a_command_once_asked_and_until_it_ends() {
        let entered = |state: &str, time| Some((state.to_owned(), Some(time)));
        let command = |title: &str, running| Work {
            id: title.into(),
            title: title.into(),
            running,
            started: Some(1),
            finished: None,
        };
        let known = |entered, commands: &[Work]| Known {
            entered,
            commands: commands.to_vec(),
            ..Known::default()
        };
        // Whether it waits, and whether to ask its owner again.
        let check = |known: Option<&Known>, now: Option<Entered>| {
            (awaits(known, now.as_ref()), stale(known, now.as_ref()))
        };
        assert_eq!(check(None, None), (Some(false), false));
        assert_eq!(check(None, entered("idle", 5)), (None, true));
        assert_eq!(check(None, entered("working", 5)), (None, false));

        // Read during the turn, or during the idle time before it.
        for before in [entered("working", 4), entered("idle", 3)] {
            let known = known(before, &[]);
            assert_eq!(check(Some(&known), entered("idle", 5)), (None, true));
        }
        let idle = || entered("idle", 5);
        let build = known(idle(), &[command("build", true)]);
        assert_eq!(check(Some(&build), idle()), (Some(true), true));
        let server = known(idle(), &[command("Service: web", true)]);
        assert_eq!(check(Some(&server), idle()), (Some(false), true));
        let done = known(idle(), &[command("build", false)]);
        assert_eq!(check(Some(&done), idle()), (Some(false), false));
        assert_eq!(check(Some(&build), entered("working", 6)), (None, false));
    }

    #[test]
    fn later_reads_fetch_only_what_is_new_and_follow_a_restart() {
        let driver = |generation: &str| {
            let launch = Launch {
                provider: Provider::Claude,
                conversation: "thread".into(),
                generation: generation.into(),
            };
            Driver::new(launch, Draft::default(), true)
        };
        let status = |driver: &mut Driver, titles: &[&str]| {
            let commands = titles.iter().map(|title| Work {
                id: (*title).into(),
                title: (*title).into(),
                running: true,
                started: Some(1),
                finished: None,
            });
            let status = Status {
                commands: commands.collect(),
                ..Status::default()
            };
            driver.status(status).unwrap();
        };
        // Returns the titles and how many entries the owner sent for them.
        let read = |known: &mut Known, driver: &mut Driver| {
            let mut sent = 0;
            known
                .read(|action| {
                    let request = Request {
                        version: STATUS_VERSION,
                        action,
                    };
                    let page = driver.transact(request, |_| Ok(()), |_, _| Ok(()))?;
                    sent += page.entries.len();
                    Ok(Box::new(page))
                })
                .unwrap();
            let titles: Vec<_> = known
                .commands
                .iter()
                .map(|work| work.title.clone())
                .collect();
            (titles, sent)
        };
        let mut known = Known::default();
        let mut owner = driver("first");
        assert_eq!(read(&mut known, &mut owner).0, [""; 0]);
        status(&mut owner, &["build"]);
        assert_eq!(read(&mut known, &mut owner), (vec!["build".into()], 1));
        assert_eq!(read(&mut known, &mut owner), (vec!["build".into()], 0));
        // More than one page later, the status is not on the newest one.
        status(&mut owner, &["build", "serve"]);
        for index in 0..PAGE * 2 {
            let task = Event::ClaudeTask {
                task: index.to_string(),
                status: "running".into(),
            };
            owner.publish(task).unwrap();
        }
        assert_eq!(read(&mut known, &mut owner).0, ["build", "serve"]);
        assert_eq!(read(&mut known, &mut owner).1, 0);
        let mut owner = driver("second");
        assert_eq!(read(&mut known, &mut owner).0, [""; 0]);
    }
}

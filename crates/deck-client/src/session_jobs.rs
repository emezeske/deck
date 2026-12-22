//! One poll of every paired machine for the Deck jobs sessions started,
//! shared by the whole client. A job lives only on the machine that runs
//! it, so no single host knows them all; views filter this one list instead
//! of each asking every machine, so many visible tabs cost one round of
//! requests every few seconds.
use deck_protocol::control::{Command, Directory, Job, JobOrigin, Link, Machine, Reply};
use deck_protocol::live::Work;
use gpui_kit::{App, AppContext as _, Context, Entity, Global, Task};
use std::time::Duration;

/// Jobs change on a human scale; asking every machine faster buys nothing.
const POLL: Duration = Duration::from_secs(5);

/// One Deck job and the machine that runs it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MachineJob {
    pub(crate) machine: String,
    /// The machine's key, to tell whether the job runs on a session's own
    /// machine, which may not be the one this client runs on.
    pub(crate) key: String,
    pub(crate) job: Job,
}

/// The name to list an agent's own background command under. The agent need
/// not describe it.
pub(crate) fn command_title(work: &Work) -> &str {
    if work.title.is_empty() {
        "Background command"
    } else {
        &work.title
    }
}

#[derive(Default)]
pub(crate) struct SessionJobs {
    jobs: Vec<MachineJob>,
    /// Machines that did not answer the last poll, each with its reason.
    unreachable: Vec<String>,
    poll: Option<Task<()>>,
    /// Set by a view that asked while a poll was in flight or waiting.
    wanted: bool,
}

struct Shared(Entity<SessionJobs>);
impl Global for Shared {}

/// The client's one list. Observe it to redraw when it changes.
pub(crate) fn shared(cx: &mut App) -> Entity<SessionJobs> {
    if let Some(shared) = cx.try_global::<Shared>() {
        return shared.0.clone();
    }
    let jobs = cx.new(|_| SessionJobs::default());
    cx.set_global(Shared(jobs.clone()));
    jobs
}

impl SessionJobs {
    /// Jobs one session started, running first, then the newest.
    pub(crate) fn started_by(&self, origin: &JobOrigin) -> Vec<MachineJob> {
        self.jobs
            .iter()
            .filter(|entry| entry.job.origin.as_ref() == Some(origin))
            .cloned()
            .collect()
    }

    pub(crate) fn unreachable(&self) -> &[String] {
        &self.unreachable
    }

    /// Called by a view each time it draws. Polling continues while some
    /// view keeps asking; a hidden view does not draw, so once none is
    /// visible the poll stops after its current period.
    pub(crate) fn want(&mut self, cx: &mut Context<'_, Self>) {
        if self.poll.is_some() {
            self.wanted = true;
            return;
        }
        self.wanted = false;
        self.poll = Some(cx.spawn(async move |this, cx| {
            let found = cx.background_executor().spawn(async { poll() }).await;
            let _closed = this.update(cx, |shared, cx| {
                let (jobs, unreachable) = match found {
                    Ok(found) => found,
                    Err(error) => {
                        let message = format!("{error:#}");
                        if shared.unreachable.first() != Some(&message) {
                            tracing::warn!(%error, "listing session jobs");
                        }
                        // Keep the last listing beside the error.
                        (shared.jobs.clone(), vec![message])
                    }
                };
                if shared.jobs != jobs || shared.unreachable != unreachable {
                    shared.jobs = jobs;
                    shared.unreachable = unreachable;
                    cx.notify();
                }
            });
            cx.background_executor().timer(POLL).await;
            let _closed = this.update(cx, |shared, cx| {
                shared.poll = None;
                // Observers redraw, which also keeps an open popup's
                // durations current, and a visible one asks again.
                cx.notify();
            });
        }));
    }
}

fn poll() -> anyhow::Result<(Vec<MachineJob>, Vec<String>)> {
    let directory: Directory = Link::local()?.directory()?;
    let machines = std::iter::once((&directory.local, true)).chain(
        directory
            .peers
            .iter()
            .map(|peer| (&peer.machine, peer.online)),
    );
    let replies = machines.map(|(machine, online)| {
        // A known-offline peer's stale address can hold a connect for the
        // full query timeout on the shared background thread: skip it.
        let listed = if online {
            Link::target(&directory, &machine.key)
                .and_then(|mut link| link.call(Command::AttributedJobs))
        } else {
            Err(anyhow::anyhow!("offline"))
        };
        (machine, listed)
    });
    gather(replies)
}

/// Merges each machine's reply, running jobs first, then the newest.
fn gather<'a>(
    replies: impl Iterator<Item = (&'a Machine, anyhow::Result<Reply>)>,
) -> anyhow::Result<(Vec<MachineJob>, Vec<String>)> {
    let mut jobs = Vec::new();
    let mut unreachable = Vec::new();
    for (machine, listed) in replies {
        match listed {
            Ok(Reply::Jobs(list)) => jobs.extend(list.into_iter().map(|job| MachineJob {
                machine: machine.name.clone(),
                key: machine.key.clone(),
                job,
            })),
            Ok(_) => anyhow::bail!("unexpected reply from {}", machine.name),
            // Keep the reason: a peer on another Deck version refuses with
            // a message naming both, which is what the person needs.
            Err(error) => unreachable.push(format!("{} ({error:#})", machine.name)),
        }
    }
    jobs.sort_by_key(|entry| {
        (
            entry.job.state != "running",
            std::cmp::Reverse(entry.job.started),
        )
    });
    Ok((jobs, unreachable))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_poll_serves_every_session_and_refusals_keep_their_reason() {
        let machine = |key: &str, name: &str| Machine {
            key: key.into(),
            name: name.into(),
            ..Machine::default()
        };
        let origin = |session| JobOrigin {
            machine: "desktop".into(),
            session: deck_protocol::SurfaceId(session),
        };
        let job = |id: &str, state: &str, started, session| Job {
            service: false,
            id: id.into(),
            state: state.into(),
            started,
            launched: false,
            invocation: None,
            finished: None,
            origin: Some(origin(session)),
            description: None,
            program: "cargo".into(),
            arguments: String::new(),
            project: "deck".into(),
            exit: None,
        };
        let (laptop, desktop, mac) = (
            machine("aa", "laptop"),
            machine("bb", "desktop"),
            machine("cc", "mac"),
        );
        let (jobs, unreachable) = gather(
            [
                (
                    &laptop,
                    Ok(Reply::Jobs(vec![job("old", "succeeded", 1, 3)])),
                ),
                (
                    &desktop,
                    Ok(Reply::Jobs(vec![
                        job("build", "running", 2, 3),
                        job("other", "running", 3, 4),
                    ])),
                ),
                (&mac, Err(anyhow::anyhow!("protocol 42, expected 43"))),
            ]
            .into_iter(),
        )
        .unwrap();
        let shared = SessionJobs {
            jobs,
            unreachable,
            ..SessionJobs::default()
        };
        let mine: Vec<_> = shared
            .started_by(&origin(3))
            .into_iter()
            .map(|entry| (entry.job.id, entry.key))
            .collect();
        assert_eq!(
            mine,
            [("build".into(), "bb".into()), ("old".into(), "aa".into())]
        );
        assert_eq!(shared.unreachable(), ["mac (protocol 42, expected 43)"]);
    }
}

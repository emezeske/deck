//! Sub-agents, background commands and context use for one conversation.
//! Each provider reports them in its own events; its adapter feeds the ones
//! it understands here, and the driver publishes the merged snapshot.
use deck_protocol::live::{ContextUse, Driver, MAX_WORK, Status, Work};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    Subagent,
    Command,
}

/// Whether an event is happening now or is being replayed from history.
/// Replayed events carry no usable time, so durations stay unknown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Seen {
    Live,
    Replayed,
}

#[derive(Default)]
pub(super) struct Tracker {
    status: Status,
}

impl Tracker {
    pub(super) fn context(&mut self, used: u64, window: u64) {
        self.status.context = (window > 0).then_some(ContextUse { used, window });
    }

    /// Starts tracking work, or marks known work running again. `alias` is
    /// an earlier ID for the same work: Claude reports a sub-agent first by
    /// its tool call and later by its task.
    pub(super) fn start(
        &mut self,
        kind: Kind,
        id: &str,
        alias: Option<&str>,
        title: &str,
        seen: Seen,
    ) {
        if id.is_empty() || id.len() > 256 {
            return;
        }
        let title = short(title);
        let list = self.list(kind);
        let known = list
            .iter()
            .position(|work| work.id == id || alias.is_some_and(|alias| work.id == alias));
        if let Some(index) = known {
            let work = &mut list[index];
            id.clone_into(&mut work.id);
            work.running = true;
            work.finished = None;
            if !title.is_empty() {
                work.title = title;
            }
            return;
        }
        list.push(Work {
            id: id.to_owned(),
            title,
            running: true,
            started: time(seen),
            finished: None,
        });
        // Beyond the cap the oldest finished entry goes first: running work
        // is what the indicator is for. Only when everything is running
        // does the oldest running entry go, since the driver refuses more.
        if list.len() > MAX_WORK {
            let oldest = list
                .iter()
                .position(|work| !work.running)
                .unwrap_or_default();
            list.remove(oldest);
        }
    }

    pub(super) fn knows(&self, subagent: &str) -> bool {
        self.status.subagents.iter().any(|work| work.id == subagent)
    }

    /// Takes a sub-agent as its provider describes it, and returns whether
    /// that is news.
    pub(super) fn report(&mut self, mut work: Work) -> bool {
        work.title = short(&work.title);
        let list = &mut self.status.subagents;
        if let Some(known) = list.iter_mut().find(|known| known.id == work.id) {
            // Later reports of a finished one can carry a later time.
            if known.running == work.running && known.title == work.title {
                return false;
            }
            *known = work;
            return true;
        }
        if list.len() >= MAX_WORK {
            // Finished ones that were dropped for running ones stay dropped.
            if !work.running {
                return false;
            }
            let oldest = list
                .iter()
                .position(|known| !known.running)
                .unwrap_or_default();
            list.remove(oldest);
        }
        list.push(work);
        true
    }

    /// Whether it was known and still running.
    pub(super) fn finish(&mut self, kind: Kind, id: &str, seen: Seen) -> bool {
        let Some(work) = self
            .list(kind)
            .iter_mut()
            .find(|work| work.id == id && work.running)
        else {
            return false;
        };
        work.running = false;
        work.finished = time(seen);
        true
    }

    /// Ends whatever replayed history left running. That work ran in the
    /// provider process that wrote the history, which has since exited, so
    /// it is no longer running; left as is, a sub-agent the previous process
    /// never saw finish would show as running for the rest of the session.
    /// Its end time stays unknown.
    pub(super) fn end_replayed(&mut self) {
        for work in self
            .status
            .subagents
            .iter_mut()
            .chain(&mut self.status.commands)
            .filter(|work| work.running && work.started.is_none())
        {
            work.running = false;
        }
    }

    pub(super) fn publish(&self, driver: &mut Driver) -> anyhow::Result<()> {
        driver.status(self.status.clone())
    }

    fn list(&mut self, kind: Kind) -> &mut Vec<Work> {
        match kind {
            Kind::Subagent => &mut self.status.subagents,
            Kind::Command => &mut self.status.commands,
        }
    }
}

/// A title fit for a tab: a sub-agent tab takes its title from here, and
/// the host refuses one with control characters.
fn short(text: &str) -> String {
    let text = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(char::is_control, "");
    text.get(..text.floor_char_boundary(512))
        .unwrap_or_default()
        .to_owned()
}

fn time(seen: Seen) -> Option<u64> {
    (seen == Seen::Live).then(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_is_renamed_restarted_and_capped_without_losing_running_entries() {
        let mut tracker = Tracker::default();
        let live = Seen::Live;
        tracker.start(
            Kind::Subagent,
            "toolu_1",
            None,
            "Review   the\nparser\u{1b}",
            live,
        );
        tracker.start(Kind::Subagent, "a1b2", Some("toolu_1"), "", live);
        let subagents = &tracker.status.subagents;
        assert_eq!(subagents.len(), 1);
        assert_eq!(subagents[0].id, "a1b2");
        assert_eq!(subagents[0].title, "Review the parser");
        assert!(subagents[0].started.is_some());
        tracker.finish(Kind::Subagent, "a1b2", live);
        assert!(!tracker.status.subagents[0].running);
        assert!(tracker.status.subagents[0].finished.is_some());
        tracker.start(Kind::Subagent, "a1b2", None, "", live);
        assert!(tracker.status.subagents[0].running);
        for index in 0..MAX_WORK {
            let id = format!("done-{index}");
            tracker.start(Kind::Command, &id, None, "build", live);
            tracker.finish(Kind::Command, &id, live);
        }
        tracker.start(Kind::Command, "live", None, "server", live);
        let commands = &tracker.status.commands;
        assert_eq!(commands.len(), MAX_WORK);
        assert!(commands.iter().all(|work| work.id != "done-0"));
        assert!(
            commands
                .iter()
                .any(|work| work.id == "live" && work.running)
        );
    }

    #[test]
    fn replayed_work_has_no_times_but_still_finishes() {
        let mut tracker = Tracker::default();
        tracker.start(Kind::Subagent, "thread", None, "review", Seen::Replayed);
        tracker.finish(Kind::Subagent, "thread", Seen::Replayed);
        let work = &tracker.status.subagents[0];
        assert!(!work.running);
        assert_eq!((work.started, work.finished), (None, None));
    }
}

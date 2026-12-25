//! The invoking CLI outlives its host. It remembers addresses and pinned
//! identities before staging, so a workspace protocol bump is harmless.
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    control::{self, Directory},
    secure::Identity,
    update::{self, Action, Request, Status},
};
use std::{
    io::Write as _,
    net::SocketAddr,
    time::{Duration, Instant},
};

struct Target<'a> {
    address: SocketAddr,
    key: &'a str,
    name: &'a str,
}
fn targets(directory: &Directory, online_only: bool) -> anyhow::Result<Vec<Target<'_>>> {
    ensure!(
        directory.local.package.is_none(),
        "this machine installs builds made elsewhere: update from a machine that compiles Deck"
    );
    let mut targets = Vec::new();
    for peer in &directory.peers {
        // Another host sends it this release once it runs it. A laptop
        // that is off must not hold up the others.
        if peer.machine.package.is_some() {
            continue;
        }
        if online_only && !peer.online {
            continue;
        }
        ensure!(
            peer.online,
            "{} is offline. No builds started.",
            peer.machine.name
        );
        targets.push(Target {
            address: peer.address.context("missing peer address")?,
            key: &peer.machine.key,
            name: &peer.machine.name,
        });
    }
    targets.push(Target {
        address: control::local_address(std::env::var("DECK_ADDRESS").ok().as_deref())?,
        key: &directory.local.key,
        name: &directory.local.name,
    });
    Ok(targets)
}
struct Rollout<'a> {
    targets: Vec<Target<'a>>,
    identity: Identity,
    operation: String,
}
impl Rollout<'_> {
    fn call(&self, target: &Target<'_>, action: Action) -> anyhow::Result<Status> {
        let request = Request {
            operation: self.operation.clone(),
            action,
        };
        let status = update::call(target.address, target.key, &self.identity, &request)
            .with_context(|| format!("{} {action:?}", target.name))?;
        if let Status::Failed(error) = status {
            bail!("{}: {error}", target.name);
        }
        Ok(status)
    }
    fn send(&self, action: Action) -> anyhow::Result<()> {
        for target in &self.targets {
            writeln!(std::io::stderr().lock(), "{} {action:?}", target.name)?;
            self.call(target, action)?;
        }
        Ok(())
    }

    fn wait(&self, revision: Option<&str>) -> anyhow::Result<String> {
        let timeout = Duration::from_secs(if revision.is_some() { 90 } else { 1260 });
        let start = Instant::now();
        let mut expected = revision.map(str::to_owned);
        let mut waiting: Vec<_> = self.targets.iter().collect();
        while !waiting.is_empty() {
            let mut next = Vec::new();
            for target in waiting {
                let status = self.call(target, Action::Poll);
                let hash = match status {
                    Ok(Status::Staged(hash)) if revision.is_none() => hash,
                    Ok(Status::Healthy(hash)) if revision.is_some() => hash,
                    Err(error) if revision.is_none() => return Err(error),
                    result => {
                        ensure!(
                            start.elapsed() < timeout,
                            "{} timed out ({result:?})",
                            target.name
                        );
                        next.push(target);
                        continue;
                    }
                };
                ensure!(
                    expected.get_or_insert_with(|| hash.clone()) == &hash,
                    "{} built a different commit, {hash}",
                    target.name
                );
                writeln!(std::io::stderr().lock(), "{} ready at {hash}", target.name)?;
            }
            waiting = next;
            if !waiting.is_empty() {
                std::thread::sleep(Duration::from_millis(750));
            }
        }
        expected.context("no participating machines")
    }
    fn prepare(&self, stage_only: bool) -> anyhow::Result<String> {
        self.send(Action::Stage)?;
        let revision = self.wait(None)?;
        if !stage_only {
            self.send(Action::Activate)?;
            self.wait(Some(&revision))?;
        }
        Ok(revision)
    }
    fn finish(&self, action: Action) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(25);
        let mut errors = Vec::new();
        for target in &self.targets {
            let mut request = action;
            loop {
                match self.call(target, request) {
                    Ok(status) if confirmed(action, &status) => break,
                    Ok(status) if Instant::now() >= deadline => {
                        errors.push(format!(
                            "{} did not confirm {action:?}: {status:?}",
                            target.name
                        ));
                        break;
                    }
                    Ok(_) => {
                        // The marker only requests confirmation. A worker
                        // racing its timeout can still roll back.
                        request = Action::Poll;
                        std::thread::sleep(Duration::from_millis(250));
                    }
                    Err(error) if action == Action::Abort || Instant::now() >= deadline => {
                        errors.push(format!("{error:#}"));
                        break;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
            }
        }
        ensure!(
            errors.is_empty(),
            "{}: {}",
            self.operation,
            errors.join(", ")
        );
        Ok(())
    }
}
fn confirmed(action: Action, status: &Status) -> bool {
    matches!(
        (action, status),
        (Action::Commit, Status::Committed) | (Action::Abort, Status::Available)
    )
}

pub(super) fn run(
    directory: &Directory,
    online_only: bool,
    stage_only: bool,
) -> anyhow::Result<String> {
    let rollout = Rollout {
        targets: targets(directory, online_only)?,
        identity: Identity::load_or_create()?,
        operation: uuid::Uuid::new_v4().to_string(),
    };
    for peer in &directory.peers {
        if !stage_only && peer.machine.package.is_some() {
            writeln!(
                std::io::stderr().lock(),
                "{} takes a finished build afterwards, when it is on",
                peer.machine.name
            )?;
        }
    }
    rollout.send(Action::Check)?;
    finalize(rollout.prepare(stage_only), stage_only, |action| {
        rollout.finish(action)
    })
}

fn finalize(
    result: anyhow::Result<String>,
    stage_only: bool,
    finish: impl FnOnce(Action) -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    if let Err(error) = result {
        return match finish(Action::Abort) {
            Ok(()) => Err(error),
            Err(abort) => Err(error.context(format!("Abort failed: {abort:#}"))),
        };
    }
    if stage_only {
        finish(Action::Abort).context("builds passed but could not confirm cancellation")?;
    } else {
        finish(Action::Commit).context("verify the update on each host before retrying")?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_only_requires_abort_confirmation() {
        let result = finalize(Ok("revision".into()), true, |action| {
            assert_eq!(action, Action::Abort);
            bail!("peer offline")
        });
        assert!(format!("{:#}", result.unwrap_err()).contains("peer offline"));
    }

    #[test]
    fn a_machine_that_installs_finished_builds_never_blocks_the_others() {
        let machine = |name: &str, package: Option<&str>| control::Machine {
            key: name.into(),
            name: name.into(),
            package: package.map(str::to_owned),
            ..control::Machine::default()
        };
        let peer = |machine| control::Peer {
            machine,
            address: Some("192.0.2.1:7710".parse().unwrap()),
            online: false,
            seen: None,
        };
        let mut directory = Directory {
            local: machine("local", None),
            peers: vec![peer(machine("laptop", Some("target")))],
        };
        let names: Vec<_> = targets(&directory, false)
            .unwrap()
            .iter()
            .map(|target| target.name.to_owned())
            .collect();
        assert_eq!(names, ["local"]);
        directory.peers.push(peer(machine("builder", None)));
        assert!(targets(&directory, false).is_err());
        directory.local.package = Some("target".into());
        assert!(targets(&directory, true).is_err());
    }

    #[test]
    fn healthy_is_not_confirmation_of_a_committed_release() {
        assert!(!confirmed(
            Action::Commit,
            &Status::Healthy("revision".into())
        ));
        assert!(!confirmed(Action::Commit, &Status::Available));
        assert!(confirmed(Action::Commit, &Status::Committed));
        assert!(confirmed(Action::Abort, &Status::Available));
    }
}

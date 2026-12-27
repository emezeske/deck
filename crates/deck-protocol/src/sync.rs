//! Working changes for the same checkout on another machine.
use crate::control::{Command, Link, Manifest, Reply};
use anyhow::{Context as _, bail, ensure};

impl Link {
    /// Applies the target's `plan` in as many batches as its files need. The
    /// source decides how many files fit in one.
    pub fn send_changes(&mut self, target: &mut Self, plan: &Manifest) -> anyhow::Result<()> {
        let total = plan.changes.len();
        let mut sent = 0;
        while sent < total {
            let count = self
                .send_batch(target, plan, sent)
                .with_context(|| format!("{sent} of {total} changes were applied before this"))?;
            sent += count;
        }
        Ok(())
    }

    fn send_batch(
        &mut self,
        target: &mut Self,
        plan: &Manifest,
        sent: usize,
    ) -> anyhow::Result<usize> {
        let rest = &plan.changes[sent..];
        let Reply::Contents(contents) = self.call(Command::Read {
            project: plan.project.id.clone(),
            revision: plan.revision.clone(),
            scope: plan.scope.clone(),
            changes: rest.to_vec(),
        })?
        else {
            bail!("expected file data")
        };
        let count = contents.len();
        ensure!((1..=rest.len()).contains(&count), "invalid file data");
        let mut manifest = Manifest {
            changes: rest[..count].to_vec(),
            ..plan.clone()
        };
        // The precondition covers exactly the files of one Apply. Sending the
        // old one along keeps the target from adding restores a second time.
        if count < plan.changes.len() {
            let Reply::Manifest(batch) = target.call(Command::Plan(manifest.clone()))? else {
                bail!("expected a transfer plan")
            };
            ensure!(
                batch.changes == manifest.changes,
                "destination changed, re-run the sync"
            );
            manifest = batch;
        }
        ensure!(
            target.call(Command::Apply { manifest, contents })? == Reply::Done,
            "no transfer confirmation"
        );
        Ok(count)
    }
}

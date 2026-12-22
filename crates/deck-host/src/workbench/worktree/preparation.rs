//! A spare starts hidden and cannot have tabs. Only assign it on explicit
//! request and at the identical revision. Never recycle a used checkout.
use super::{
    Checkout, Host, Registry, Reply, Uuid, available, git, lock, prepare, projects, save, transfer,
    valid_task_name, verify_clean,
};
use anyhow::{Context as _, ensure};
use std::path::Path;

fn spare(registry: &Registry, primary: &Checkout) -> Option<usize> {
    registry.archived.iter().position(|i| {
        i.project
            .task()
            .is_some_and(|(base, _)| base == primary.project.name)
            && registry.preparations.contains_key(&i.project.id)
    })
}

impl Host {
    pub(super) fn retire_spare(
        &self,
        original: &Registry,
        primary: &Checkout,
    ) -> anyhow::Result<Reply> {
        let pos = spare(original, primary).context("no spare for this primary")?;
        let item = &original.archived[pos];
        self.quiet(&item.project.name)?;
        // Recovery must still work if the directory has disappeared.
        // Retain the record and never touch the files.
        let mut next = original.clone();
        next.preparations.remove(&item.project.id);
        self.publish_worktrees(original, next, None)?;
        Ok(Reply::Done)
    }

    pub(super) fn quiet(&self, name: &str) -> anyhow::Result<()> {
        ensure!(
            !self
                .work
                .jobs
                .list()?
                .iter()
                .any(|j| j.project == name && j.state == "running"),
            "worktree has running jobs"
        );
        Ok(())
    }

    pub(super) fn prewarm(
        &self,
        original: &Registry,
        primary: &Checkout,
        head: &str,
        arguments: &[String],
        seconds: u64,
    ) -> anyhow::Result<Reply> {
        ensure!(primary.project.task().is_none(), "prepare from the primary");
        ensure!(
            !arguments.is_empty() && (1..=86400).contains(&seconds),
            "expected a command and 1 to 86400 seconds"
        );
        let id = Uuid::new_v4().to_string();
        ensure!(
            spare(original, primary).is_none(),
            "claim, restore or retire the existing spare first"
        );
        // Restoring an unsuccessful build must leave its files accessible
        // without tying up the name needed by the next preparation.
        let (item, folder) = prepare(
            original,
            primary,
            &format!("spare-{}", &id[..8]),
            &id,
            head,
            &[],
        )?;
        available(original, &item.project)?;
        let mut next = original.clone();
        next.archived.push(item.clone());
        // Register before starting anything. Even a failed launch or a
        // crash during handoff leaves a visible, recoverable archive.
        let _guard = self
            .work
            .transfers
            .try_write()
            .map_err(|_| anyhow::anyhow!("checkout busy, retry"))?;
        let _permit = self.job_permit()?;
        {
            let mut registry = lock(&self.work.registry);
            ensure!(*registry == *original, "registration changed, retry");
            save(&self.folder.join("projects.json"), &next)?;
            *registry = next.clone();
        }
        drop(folder.keep());
        let job = self.work.jobs.start(
            &item,
            arguments,
            seconds,
            None,
            super::super::jobs::Purpose {
                description: Some("Prepare the worktree".into()),
                ..Default::default()
            },
        )?;
        next.preparations.insert(id, (head.into(), job.id.clone()));
        let mut registry = lock(&self.work.registry);
        save(&self.folder.join("projects.json"), &next).with_context(|| {
            format!(
                "job {} started but the spare needs manual restoration",
                job.id
            )
        })?;
        *registry = next;
        Ok(Reply::Job(job))
    }

    pub(super) fn claim(
        &self,
        original: &Registry,
        primary: &Checkout,
        head: &str,
        name: &str,
    ) -> anyhow::Result<Reply> {
        ensure!(
            primary.project.task().is_none() && valid_task_name(name),
            "choose a new task name from the primary"
        );
        let mut next = original.clone();
        let pos = spare(original, primary).context("no spare, run worktree prepare first")?;
        let mut item = next.archived.remove(pos);
        let (_, task) = item.project.task().context("missing spare name")?;
        let old_branch = format!("deck/{task}");
        let (revision, job) = next
            .preparations
            .remove(&item.project.id)
            .context("an ordinary archive cannot be assigned as a spare")?;
        ensure!(
            revision == head,
            "primary advanced, restore the spare separately"
        );
        ensure!(
            self.work
                .jobs
                .list()?
                .iter()
                .any(|j| j.id == job && j.project == item.project.name && j.state == "succeeded"),
            "preparation has not succeeded, check deck logs {job}"
        );
        projects::verify(&item)?;
        let root = Path::new(&item.path);
        verify_clean(root, task, head)?;
        item.project.name = format!("{}/{name}", primary.project.name);
        available(&next, &item.project)?;
        next.projects.push(item.clone());
        let _guard = self
            .work
            .transfers
            .try_write()
            .map_err(|_| anyhow::anyhow!("checkout busy, retry"))?;
        ensure!(
            transfer::revision(Path::new(&primary.path))? == head,
            "primary advanced"
        );
        ensure!(
            *lock(&self.work.registry) == *original,
            "registration changed, retry"
        );
        // Rename only the branch. A checkout could invalidate every PCH.
        git(
            root,
            &["branch", "-m", &old_branch, &format!("deck/{name}")],
        )?;
        let mut registry = lock(&self.work.registry);
        if let Err(error) = save(&self.folder.join("projects.json"), &next) {
            git(
                root,
                &["branch", "-m", &format!("deck/{name}"), &old_branch],
            )
            .with_context(|| format!("could not save or revert the spare name: {error:#}"))?;
            return Err(error);
        }
        *registry = next;
        Ok(Reply::Checkout(item))
    }
}

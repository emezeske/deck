use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    control::{Directory, Link, Reply},
    worktree::Request,
};

#[derive(clap::Subcommand)]
pub(super) enum Action {
    /// Copy missing Git-ignored files listed in the local primary's .deck into this task. Keeps existing files.
    Provision,
    /// Prepare one unused checkout of the primary. Runs a background job.
    Prepare {
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Assign the prepared checkout at the same primary commit to a task.
    Claim { name: String },
    /// Release the preparation slot. Keep the archive and all its files.
    RetireSpare,
    /// Import primary HEAD as refs/deck/primary for local reconciliation.
    FetchPrimary,
    /// Offer this agent's committed changes for integration. Include tests and gaps.
    Ready {
        summary: String,
        #[arg(long)]
        verification: String,
    },
    /// Squash a report approved by the Captain into clean local main. Never pushes.
    Integrate {
        id: String,
        #[arg(long)]
        message: String,
    },
    /// Branch at the selected checkout's committed HEAD. Only create worktrees you trust to run commands.
    Create { name: String },
    /// Copy the selected task to a peer or fast-forward its clean branch.
    Send { machine: String },
    /// Hide a closed task and retain its files and history.
    Archive,
    /// List archived worktrees on this machine.
    Archived,
    /// Restore a local archived worktree by qualified name or UUID.
    Restore { name: String },
}

pub(super) fn run(
    json: bool,
    directory: &Directory,
    selector: Option<&str>,
    action: Action,
) -> anyhow::Result<()> {
    let mut local = Link::local()?;
    let scope = || super::project_id(directory, selector);
    let item = match action {
        Action::Provision => {
            let Reply::Text(result) = local.worktree(&scope()?, Request::Provision)? else {
                bail!("expected a provisioning summary")
            };
            return super::emit(json, &result, &result);
        }
        Action::RetireSpare => {
            let Reply::Done = local.worktree(&scope()?, Request::RetireSpare)? else {
                bail!("expected a retired spare")
            };
            return super::emit(json, &true, "Spare retained in archives");
        }
        Action::Prepare { timeout, command } => {
            let Reply::Job(job) = local.worktree(
                &scope()?,
                Request::Prepare {
                    arguments: command,
                    seconds: timeout,
                },
            )?
            else {
                bail!("expected preparation job")
            };
            return super::emit(json, &job, format!("{}/{}", directory.local.name, job.id));
        }
        Action::Claim { name } => {
            let Reply::Checkout(item) = local.worktree(&scope()?, Request::Claim { name })? else {
                bail!("expected a prepared checkout")
            };
            item
        }
        Action::FetchPrimary => {
            let Reply::Text(head) = local.worktree(&scope()?, Request::FetchPrimary)? else {
                bail!("expected primary commit")
            };
            return super::emit(json, &head, format!("refs/deck/primary  {head}"));
        }
        Action::Ready {
            summary,
            verification,
        } => {
            let surface =
                super::session_id()?.context("run ready in the worktree agent session")?;
            let Reply::Report(Some(report)) = local.worktree(
                &scope()?,
                Request::Ready {
                    surface,
                    summary,
                    verification,
                },
            )?
            else {
                bail!("expected a worktree report")
            };
            return super::emit(
                json,
                &report,
                format!(
                    "Ready {} at {} against main {}",
                    report.id, report.head, report.base
                ),
            );
        }
        Action::Integrate { id, message } => {
            let surface = super::session_id()?.context("integrate from the reporting session")?;
            let Reply::Text(head) = local.worktree(
                &scope()?,
                Request::Integrate {
                    surface,
                    id,
                    message,
                },
            )?
            else {
                bail!("expected integration commit")
            };
            return super::emit(json, &head, format!("Committed locally on main  {head}"));
        }
        Action::Create { name } => local.create_worktree(&scope()?, name)?,
        Action::Send { machine } => {
            let id = scope()?;
            let task = &directory
                .local
                .projects
                .iter()
                .find(|c| c.project.id == id)
                .context("source checkout is not registered on this machine")?
                .project;
            let (base, _) = task
                .task()
                .context("select a task with --project PROJECT/TASK")?;
            let primary = &directory
                .local
                .projects
                .iter()
                .find(|c| c.project.name == base)
                .context("primary checkout is not registered on this machine")?
                .project;
            let peer = directory.machine(&machine)?;
            ensure!(peer.key != directory.local.key, "choose another machine");
            ensure!(
                peer.projects.iter().any(|c| c.project.id == primary.id),
                "register the same primary project on {machine} first"
            );
            let exists = peer.projects.iter().any(|c| c.project.id == task.id);
            local.send_worktree(
                &mut Link::target(directory, &machine)?,
                &primary.id,
                task,
                exists,
            )?
        }
        Action::Archive => {
            local.worktree(&scope()?, Request::Archive)?;
            return super::emit(json, &true, "Archived");
        }
        Action::Archived | Action::Restore { .. } => {
            let Reply::Worktrees(items) = local.worktree("local", Request::Archived)? else {
                bail!("expected archived worktrees")
            };
            let Action::Restore { name } = action else {
                return super::emit(
                    json,
                    &items,
                    items
                        .iter()
                        .map(|i| format!("{}  {}", i.project.name, i.project.id))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            };
            let item = items
                .iter()
                .find(|i| i.project.name.eq_ignore_ascii_case(&name) || i.project.id == name)
                .context("unknown archived worktree")?;
            let Reply::Checkout(restored) = local.worktree(&item.project.id, Request::Restore)?
            else {
                bail!("expected restored worktree")
            };
            restored
        }
    };
    super::emit(
        json,
        &item,
        format!(
            "{}  {}  {}",
            item.project.name,
            item.project.id,
            deck_protocol::paths::display_path(&item.path)
        ),
    )
}

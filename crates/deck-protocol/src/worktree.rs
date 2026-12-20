//! Checkout operations carry identities and revisions. Only the owning
//! machine chooses filesystem locations.
use crate::control::{Checkout, Command, Link, Reply, valid_name};
use anyhow::{bail, ensure};
use serde::{Deserialize, Serialize};

/// Evidence is the submitting agent's account of verification. Deck
/// independently checks checkout identities, branch tips and cleanliness.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub tree: String,
    pub id: String,
    pub project: String,
    pub head: String,
    pub base: String,
    pub summary: String,
    pub verification: String,
}

/// Task names must also be valid as the final component of a Git ref.
#[must_use]
pub fn valid_task_name(name: &str) -> bool {
    valid_name(name)
        && !name.eq_ignore_ascii_case("main")
        && !name.contains("..")
        && !std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Approve {
        surface: crate::SurfaceId,
        id: String,
    },
    Ready {
        surface: crate::SurfaceId,
        summary: String,
        verification: String,
    },
    Report {
        surface: crate::SurfaceId,
    },
    Integrate {
        surface: crate::SurfaceId,
        id: String,
        message: String,
    },
    FetchPrimary,
    Ports,
    Create {
        name: String,
    },
    Archived,
    Archive,
    Restore,
    Head,
    Contains(String),
    Pack {
        head: String,
        base: String,
    },
    Receive {
        primary: String,
        name: String,
        id: String,
        head: String,
        previous: String,
        pack: Vec<u8>,
    },
    Prepare {
        arguments: Vec<String>,
        seconds: u64,
    },
    Claim {
        name: String,
    },
    RetireSpare,
    /// Fill missing local files from the registered primary on this host.
    Provision,
}

impl Link {
    pub fn worktree(&mut self, project: &str, request: Request) -> anyhow::Result<Reply> {
        self.call(Command::Worktree {
            project: project.into(),
            request,
        })
    }

    pub fn create_worktree(&mut self, project: &str, name: String) -> anyhow::Result<Checkout> {
        let Reply::Checkout(item) = self.worktree(project, Request::Create { name })? else {
            bail!("expected a worktree registration")
        };
        Ok(item)
    }

    /// Send only committed objects. The receiver checks the previously
    /// observed tip again before allowing a fast-forward.
    pub fn send_worktree(
        &mut self,
        target: &mut Self,
        primary: &str,
        task: &crate::control::Project,
        exists: bool,
    ) -> anyhow::Result<Checkout> {
        let scope = task.id.as_str();
        ensure!(task.task().is_some(), "select a secondary worktree");
        let destination = if exists { &task.id } else { primary };
        let Reply::Text(head) = self.worktree(scope, Request::Head)? else {
            bail!("missing source commit")
        };
        let Reply::Text(previous) = target.worktree(destination, Request::Head)? else {
            bail!("missing destination commit")
        };
        let pack = match target.worktree(destination, Request::Contains(head.clone()))? {
            Reply::Done => {
                // No pack request will recheck the sender's tip in this case.
                ensure!(
                    matches!(self.worktree(scope, Request::Head)?, Reply::Text(current) if current == head),
                    "source changed, retry"
                );
                Vec::new()
            }
            Reply::Text(_) => {
                let Reply::Chunk(pack) = self.worktree(
                    scope,
                    Request::Pack {
                        head: head.clone(),
                        base: previous.clone(),
                    },
                )?
                else {
                    bail!("missing Git pack")
                };
                pack
            }
            _ => bail!("invalid commit lookup"),
        };
        let Reply::Checkout(item) = target.worktree(
            destination,
            Request::Receive {
                primary: primary.into(),
                name: task.name.clone(),
                id: task.id.clone(),
                head,
                previous,
                pack,
            },
        )?
        else {
            bail!("missing destination worktree")
        };
        ensure!(
            item.project.id == task.id && item.project.name == task.name,
            "destination worktree identity differs"
        );
        Ok(item)
    }
}

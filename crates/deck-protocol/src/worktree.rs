//! Checkout operations carry identities and revisions. Only the owning
//! machine chooses filesystem locations.
use crate::control::{Checkout, Command, Link, Reply, valid_name};
use anyhow::{Context as _, bail, ensure};
use serde::{Deserialize, Serialize};

/// One message's share of a pack.
pub const PACK_CHUNK: usize = 4 << 20;
/// Smaller packs travel inside `Receive`, which older hosts also understand.
/// They accept up to 32 MiB there.
const INLINE_PACK: u64 = 30 << 20;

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
    /// Fast-forwards the primary's main to the task's current commit.
    Integrate {
        /// The worktree's own agent, which rebased and tested it.
        surface: crate::SurfaceId,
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
    /// Fails unless the task's branch has included this commit at some time,
    /// also if a rebase has since replaced it.
    Had(String),
    Pack {
        head: String,
        base: String,
    },
    Receive {
        primary: String,
        name: String,
        id: String,
        head: String,
        /// The receiver's tip, which `head` replaces. For an existing task the
        /// sender's branch must have had it: see [`Request::Had`].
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
    // Older hosts do not know the requests below and close the connection.
    /// Builds the pack `Pack` would return and answers its size in bytes.
    PackOpen {
        head: String,
        base: String,
    },
    /// The opened pack's next chunk, empty after the last.
    PackNext,
    /// Adds a chunk to the pack this connection is sending.
    PackAppend(Vec<u8>),
    /// Adds the sent pack's objects to the repository. `Receive` then moves
    /// the branch, without a pack of its own.
    PackImport {
        head: String,
        bytes: u64,
    },
    /// `Archive`, with what to do with each of the checkout's task folders,
    /// by name. `Archive` refuses if there are any.
    ArchiveData {
        keep: Vec<String>,
        delete: Vec<String>,
    },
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
    /// observed tip again before its branch moves.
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
        if exists {
            self.worktree(scope, Request::Had(previous.clone()))?;
        }
        let pack = match target.worktree(destination, Request::Contains(head.clone()))? {
            Reply::Done => {
                // No pack request will recheck the sender's tip in this case.
                ensure!(
                    matches!(self.worktree(scope, Request::Head)?, Reply::Text(current) if current == head),
                    "source changed, retry"
                );
                Vec::new()
            }
            Reply::Text(_) => self
                .send_pack(target, scope, destination, &head, &previous)
                .with_context(|| {
                    if exists {
                        format!(
                            "{} was not moved there and is still at {previous}",
                            task.name
                        )
                    } else {
                        format!("{} was not created there", task.name)
                    }
                })?,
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

    /// Returns the pack to put in `Receive`, empty if the target already
    /// imported it. A rebase onto a newer main makes a pack of everything new
    /// on main too, which can be more than one message carries.
    fn send_pack(
        &mut self,
        target: &mut Self,
        scope: &str,
        destination: &str,
        head: &str,
        base: &str,
    ) -> anyhow::Result<Vec<u8>> {
        let open = Request::PackOpen {
            head: head.into(),
            base: base.into(),
        };
        let Reply::Text(size) = self.worktree(scope, open)? else {
            bail!("missing Git pack")
        };
        let size: u64 = size.parse().context("invalid pack size")?;
        let mut inline = Vec::new();
        let mut sent = 0;
        loop {
            let Reply::Chunk(chunk) = self.worktree(scope, Request::PackNext)? else {
                bail!("missing Git pack")
            };
            if chunk.is_empty() {
                break;
            }
            sent += chunk.len() as u64;
            if size <= INLINE_PACK {
                inline.extend(chunk);
                continue;
            }
            let reply = target
                .worktree(destination, Request::PackAppend(chunk))
                .with_context(|| {
                    format!(
                        "sending {} MiB of commits, which needs a current Deck on the other machine",
                        size >> 20
                    )
                })?;
            ensure!(reply == Reply::Done, "invalid pack reply");
        }
        ensure!(sent == size, "read {sent} of {size} bytes of the pack");
        if size > INLINE_PACK {
            let import = Request::PackImport {
                head: head.into(),
                bytes: size,
            };
            ensure!(
                target.worktree(destination, import)? == Reply::Done,
                "invalid pack reply"
            );
        }
        Ok(inline)
    }
}

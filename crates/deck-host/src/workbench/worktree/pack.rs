//! Commits for a task's counterpart, sent in chunks. The staged pack belongs
//! to the connection, so an interrupted send leaves nothing behind.
use super::{commit, git_command, index, jobs, object, transfer};
use crate::workbench::{FileStream, Host};
use anyhow::{Context as _, bail, ensure};
use deck_protocol::{
    control::Reply,
    worktree::{PACK_CHUNK, Request},
};
use std::{
    fs::File,
    io::{Read as _, Seek as _, Write as _},
    path::Path,
};

/// Bounds the disk a send takes on either machine.
const LIMIT: u64 = 1 << 30;
/// The client gives up on a worktree request after 620 seconds.
pub(super) const SECONDS: u64 = 600;

pub(in crate::workbench) enum Staged {
    Reading(File),
    Writing { file: File, bytes: u64 },
}

/// Every object of `head` that a checkout with `base` lacks.
fn build(root: &Path, revision: &str, head: &str, base: &str) -> anyhow::Result<File> {
    ensure!(
        revision == head && commit(root, base)?,
        "source changed or lacks the receiver's commit"
    );
    let mut input = tempfile::tempfile()?;
    writeln!(input, "{head}\n^{base}")?;
    input.rewind()?;
    jobs::capture_file(
        git_command(root).args(["pack-objects", "--stdout", "--revs"]),
        SECONDS,
        &std::sync::atomic::AtomicBool::new(false),
        input.into(),
    )
}

/// For a CLI that predates `PackOpen`. One message carries the pack, and its
/// receiver accepts up to 32 MiB.
pub(super) fn whole(
    root: &Path,
    revision: &str,
    head: &str,
    base: &str,
) -> anyhow::Result<Vec<u8>> {
    let mut file = build(root, revision, head, base)?;
    ensure!(
        file.metadata()?.len() <= 32 << 20,
        "too many commits for one message, update Deck"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl FileStream {
    pub(crate) fn pack(
        &mut self,
        host: &Host,
        project: &str,
        request: Request,
    ) -> anyhow::Result<Reply> {
        match request {
            Request::PackOpen { head, base } => {
                let checkout = host.work.checkout(project)?;
                let root = Path::new(&checkout.path);
                self.pack = None;
                let file = build(root, &transfer::revision(root)?, &head, &base)?;
                let bytes = file.metadata()?.len();
                ensure!(
                    bytes <= LIMIT,
                    "the commits to send take {} MiB, more than the {} MiB limit. Push the branch and fetch it on the other machine instead",
                    bytes >> 20,
                    LIMIT >> 20
                );
                self.pack = Some(Staged::Reading(file));
                Ok(Reply::Text(bytes.to_string()))
            }
            Request::PackNext => {
                let Some(Staged::Reading(file)) = &mut self.pack else {
                    bail!("no pack to read")
                };
                let mut bytes = Vec::new();
                file.take(PACK_CHUNK as u64).read_to_end(&mut bytes)?;
                if bytes.is_empty() {
                    self.pack = None;
                }
                Ok(Reply::Chunk(bytes))
            }
            Request::PackAppend(chunk) => {
                if !matches!(self.pack, Some(Staged::Writing { .. })) {
                    self.pack = Some(Staged::Writing {
                        file: tempfile::tempfile()?,
                        bytes: 0,
                    });
                }
                let Some(Staged::Writing { file, bytes }) = &mut self.pack else {
                    bail!("no pack to write")
                };
                *bytes += chunk.len() as u64;
                ensure!(*bytes <= LIMIT, "pack exceeds {} MiB", LIMIT >> 20);
                file.write_all(&chunk)?;
                Ok(Reply::Done)
            }
            // Adds objects only. No branch moves until Receive, which finds
            // the commit already here.
            Request::PackImport { head, bytes } => {
                let Some(Staged::Writing {
                    mut file,
                    bytes: received,
                }) = self.pack.take()
                else {
                    bail!("no pack to import")
                };
                ensure!(received == bytes, "received {received} of {bytes} bytes");
                let checkout = host.work.checkout(project)?;
                let root = Path::new(&checkout.path);
                file.rewind()?;
                index(root, file).context("importing the commits")?;
                ensure!(commit(root, object(&head)?)?, "missing worktree commit");
                Ok(Reply::Done)
            }
            _ => bail!("unexpected pack request"),
        }
    }
}

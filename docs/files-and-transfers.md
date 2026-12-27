# Files and transfers

The host owns the directory of each Files tab. The viewer owns selection,
sorting, scroll position and transfers it started. The [project window](project-windows.md)
that contains the tab stays the same as the tab changes directories.

## Browsing

Ctrl+Alt+F opens Files. The host saves the current directory with the tab.
Back and Forward share history among viewers until the host restarts.
The host watches just the displayed directory. Changes mark attached
views dirty through the same queue used for terminal screens. The viewer
receives a complete listing with breadcrumbs in the host's path syntax.
The host rejects a listing at 8 MiB of estimated metadata or above
100,000 entries. It hides Deck's partial uploads.

The owning host resolves paths. Text opens in [Neovim](editor.md).
Project Markdown can open in a [viewer](project-windows.md#markdown).
The viewing machine's system handler opens supported media and PDFs.
[HTML links in agent conversations](native-agents.md) open locally too.
A remote preview uses a
temporary local file kept until client exit. Only the selected file is
transferred. Self-contained HTML can include embedded audio and images.

## Interactive copies

Copy and paste, desktop imports and drops between Files tabs all use
`deck-client/src/file_ops.rs`. The viewer opens a dedicated authenticated
link to each endpoint. For a copy between two remote machines, it relays
one 512 KiB chunk at a time. Transfers appear in the client's status bars.
Closing a tab leaves accepted copies running. Failures remain visible until
dismissed.

1. The source link binds to a live Files tab's current directory or one
   of its last 100 locations. A desktop import binds a local read-only link
   to the selection and its descendants. The destination link binds to
   the displayed directory. Interactive copies can use registered
   checkouts, Downloads, the host temp directory and the user's home tree.
2. Planning enumerates up to 10,000 entries and 64 nested levels.
   Existing directories cannot be merged. The client asks before
   overwriting regular files or transferring more than 100 MiB. The size
   prompt also applies to remote previews.
3. Each source read checks the declared size and reads through one handle.
   Before returning the last chunk the host checks for growth and a
   changed modification time. This catches ordinary in-place edits.
   An edit preserving both size and timestamp can escape detection.
4. Each destination link owns one staging file at a time. The host
   verifies registration, parent directory and staging file identity
   during upload. Finish requires the exact byte count and flushes the
   file. A new name uses a no-replace rename. A replacement needs the
   same link's confirmation for the recorded file identity, size and
   modification time. The host checks again just before publication.

Files serializes that final check and rename with other publications,
renames and deletions. External writers can still race the final rename.
Cancel or disconnect removes the incomplete upload. A lost reply to
Finish leaves the outcome uncertain. Check the destination before
retrying. Earlier completed files and directories remain in place.
Delete accepts regular files and empty directories only.

Dropping paths into a session requires confirmation. Across machines,
the viewer can use machine-qualified paths, verified counterparts in
the same project and worktree, or a private copy in host temp. The host
discards an incomplete temporary directory on disconnect. After explicit
completion it leaves the copy to OS temp cleanup so another program can
keep using the path.

## CLI copy and sync

The [CLI guide](agents/README.md#build-and-test) gives commands and
examples. The CLI selects registered roots independently on each host.

| Operation | Source | Destination |
|---|---|---|
| `deck copy` | A file or directory under a project, `@downloads/` or `@tmp/` | Skips identical bytes and refuses an existing different file. |
| `deck sync` | Working changes against HEAD and nonignored untracked files | Requires matching project, worktree and Git HEAD. Refuses staged paths that would change and independent destination edits. |

Copy pins a root on each link and validates its identity on each page
and file. It collects at most 100,000 paths with a 16 MiB name budget,
and sends at most 128 entries per page. Planning checks every page
before copying. The same 512 KiB chunks and private staging files as
Files carry the data. Finish verifies the BLAKE3 digest against the
plan before publishing the file with a no-replace operation.

Sync takes up to 4,096 files of up to 256 MiB each. The source returns as
many of the planned files as fit in 32 MiB, at least one. The CLI has the
destination plan and apply that batch, then asks for the rest.
The source exports names and content digests. Literal paths match a
file or descendants of a directory on both endpoints. The receiver
filters previous deliveries by the same scope before requesting any
restore. It computes its own plan and a stamp covering the checkout,
scope and current bytes. A dry
run stops here. Otherwise the source checks requested contents again,
and the destination recomputes the plan and verifies the batch before
writing. Each write or deletion checks the current bytes once more.

Sync compares destination bytes with Git blobs or the last recorded
delivery for this peer, checkout and revision. It records each delivery
individually. When a tracked source file returns to its baseline and
disappears from the diff, the receiver can request the baseline bytes
from the source. Only a tracked path can be deleted, with a limit of 32
deletions per sync. Removing an untracked source file leaves its copy
alone. A failure can leave a partial batch. Replan before retrying.

Both transfer paths descend through directory handles without following
links. They validate relative paths and reject protected names, including
Git metadata, credential files and temporary upload names. These checks
guard file operations. Paired hosts can also run programs with the user's
permissions. See [network trust](network.md).

## Checked patches

The source builds a temporary index and object database using the
checkout's objects as read-only alternates. It saves a mark as a binary
delta from HEAD. A later comparison reconstructs that snapshot, so Git
garbage collection cannot remove a mark's uncommitted blobs. A mark
belongs to this checkout and HEAD. An immutable patch ID covers the
project, worktree, base commit, path scope, marked prerequisites and diff.
Objects and delivery receipts live under `host/patches-v1`.

The receiver requires the source commit in its ancestry. It applies the
diff to a disposable index containing the destination's current files.
For independent edits it compares that result with Git's built-in
three-way file merge to catch ambiguous context in repeated blocks.
Only expected regular files are materialized in scratch storage. Neither
participant changes the developer's index.

Dry runs stop before writing destination files. Publication uses the
same per-file preimage checks as sync. A pending receipt retains the
checked result bytes so a retry can finish after partial publication.
Completed receipts retain fingerprints. A reverse is checked again
against current contents. See [examples](agents/fleet.md#patches).

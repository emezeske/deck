# Embedded editor

The session host starts one `nvim --embed --headless -n` process per editor
tab. Every attached viewer sees the same buffer, mode, cursor and splits.
The host embeds Neovim directly. A host restart starts a fresh editor
from a checkpoint. Closing a tab lets Neovim exit by itself, so it saves its
history, and ends it after half a second. See [runtime](runtime.md) for other session lifetimes.

## Input and display

`deck-host/src/neovim.rs` attaches an RGB UI with `ext_linegrid`.
The reader applies MessagePack redraw batches to a screen of characters
and highlight IDs. It resolves colors when producing a grid, so changes
to the palette apply to existing cells. The right half of a wide glyph
is marked as padding. A flush marks the screen dirty. The client uses
the same grid renderer as terminals.

The client reserves 16 logical pixels on each side, four above and below,
and a separate scrollbar gutter. Code size defaults to 12 logical pixels
in the built-in IBM Plex Mono. Ctrl+Plus, Ctrl+Minus and Ctrl+0
adjust or reset the client's code size. The client saves the size in
`client/font.json`. The embedded editor gets its own highlight palette
from `highlights.lua`, which follows VS Code's Dark+ theme.

The focused grid receives Tab and Shift+Tab for completion. The host
translates keys into Neovim notation and sends literal pastes through
`nvim_paste`. Ctrl+V stays available for visual block mode.
Ctrl+Shift+V pastes. [Dictation](native-agents.md#dictating-with-sotto-on-windows)
uses a single-use ticket checked inside Neovim before insertion.

Clicks and wheel events use mouse RPC. Neovim reports the active window's
first and last visible lines, total lines and path on editor events.
`surface_panel/scrollbar.rs` converts that range into scroll offsets.
Dragging the thumb sends a target top line to `scroll_editor.lua`.
The editor adjusts the view and brings the cursor into it when needed.

## Opening a location

Files, links and [source search](project-windows.md#source-search) send
the owning host a path, line and UTF-8 byte column. Positions start at
one. The host canonicalizes the file and looks for it in reported
buffers, preferring a modified buffer. If none matches, it opens a new
editor in the file's directory. `edit.lua` takes the path as data,
changes buffers with hidden edits preserved and opens folds at the cursor.

## Git comparisons

The Git tab can open a vertical Neovim diff. Working changes compare
the index with the editable buffer. The cumulative worktree view uses
its merge base instead. The host reuses an existing buffer and preserves
unsaved edits. Staged and historical comparisons use two read-only
snapshots. A deleted file has an empty read-only side.

The host resolves literal paths to Git blobs and passes text as data to
`git_diff.lua`. Snapshots are unlisted scratch buffers. Closing them
does not change the index. Only the real working buffer participates in
recovery, so reopen the comparison from Git after an editor restart.

## Recovery

Neovim reports listed ordinary buffers, including unnamed buffers and
buffers hidden behind others. A version 1 checkpoint records paths,
active buffer and known cursor positions. Modified buffers also carry
their lines and the disk version seen at read or write. Events are
grouped for 150 ms. A crash can lose edits still pending. Deck disables
swap files for these embedded processes.

The host validates checkpoint notifications and atomically replaces
`host/output/ID.txt`. The publisher makes one attempt per event batch.
On failure it schedules retries after 50 ms, 200 ms, 1 s and 5 s without
sleeping between frames. Each editor has one pending snapshot. New input
supersedes it and closing the tab prevents further writes. A crash during
retries or a persistent error can leave only the last successful copy
on disk. The host logs exhausted retries.

The host keeps modified lines in memory for Git's list
of unsaved files and for live Markdown previews. Cursor-only changes
do not invalidate document text.

Recovery loads named files from disk and overlays unsaved lines in
memory. A changed size or modification time makes a recovered edit
read-only. If two saved paths now identify one Neovim buffer, restoring
both could discard one edit. Deck leaves the tab ended and retains
the checkpoint in that case, as it does for unreadable checkpoints.
The saver is installed only after restoration succeeds. A later host
restart retries recovery. Explicitly closing the tab removes its checkpoint.

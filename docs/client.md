# Desktop client

The GPUI client in [deck-client](../crates/deck-client/src) presents sessions
owned by a host. A workspace has one host connection and one scope, either
General or a checkout. Home has its own window and can navigate across hosts.
Connecting by address resolves the host identity first. A typed address
that points back to this machine uses the same local window and layout.
See [runtime](runtime.md) for process ownership and [network](network.md)
for discovery, pairing and host identity.

## Home chat

Type `@` in a message to list agents in the room. Filter by session name,
project, machine, address or agent type. Use Up and Down to select a row,
Tab or Enter to insert it, and Escape to dismiss. Clicking a row also
keeps focus in the draft. The inserted address identifies the session
even if it gets renamed.

Home and the sending host use the same directory rules for project,
worktree and global rooms. In those rooms `@everyone` addresses all open
agents in scope except the sender. Custom room subscriptions stay on
each host, so Home suggests agents who have posted or been mentioned
there. Direct chats only suggest participants.

## Windows and connections

`main.rs` routes explicit navigation. To open a session by id it looks up
the session on its owner, resolves the checkout and activates or creates
that window. Passive session updates refresh existing views. Closing a
workspace leaves its sessions running. Closing the last workspace opens
Home. Quit Deck preserves the windows to restore on launch.

`host_list.rs` merges discovered and pinned machines by key. A typed
address can acquire its identity only at the welcome. `workspace.rs`
checks for an existing window then and can restore the corresponding
layout. `hosts.rs` keeps the list of open workspaces. `window_state.rs`
handles window bounds. Each client saves its own dock tree, including
splits, sizes and active tabs. Panels restored from that tree look up the
connection by window id. The active panel takes keyboard focus.

Home and workspaces save normal bounds, zoom and the last activation
time per window. Startup reopens them back to front, with the most
recent visible window taking focus. Windows and macOS also restore
minimization. Explicit navigation brings the chosen window forward.
Wayland cannot report minimization, so a hidden window on Linux
reopens normally.

Development launches leave the desktop in front. On Windows, development
windows open behind other applications at their normal size to avoid
activating them on maximize. UI tests use the same stacking order.
On macOS development and test windows open behind other apps. Linux
uses a private display for both.

`connection.rs` reads and writes on separate threads. GPUI drains the
incoming channel and updates the window. A pending open can wait for the
first welcome. Keys and pastes require a live connection. After a loss
the window reports the failure and reconnects with increasing delays,
from half a second to 30 seconds. Tabs attach again on welcome. A split
that needs a new terminal targets the requesting pane's live tab when
its own open reply arrives. An unrelated broadcast cannot claim the split.

## Panels and input

`surface_panel.rs` owns the dock tab, focus and the view for a surface.
An empty title gets the application name and session id. Renaming edits
the underlying title, so the generated label stays local. Two consecutive
clicks on the same tab start a rename. Right-click also offers rename,
close and session actions, and copies an agent session's name. Closing an
agent checks its activity with the host and asks for confirmation unless
the agent is idle or has exited.

`surface_panel/tabs.rs` offers a list of a pane's tabs once they need more
room than the bar has, and fades the edges where it cuts them off. The dock
does not expose the bar's scroll position, so each title records where it was
drawn. A restored layout is first drawn once the host has named its tabs, or
after a second, because the dock scrolls to the selected tab only once.

`screens.rs` applies grid updates to the preceding frame. A gap requests
one full frame and leaves further deltas alone until it arrives.
`grid_view.rs` lays out the cells. `cell_shapes.rs` draws adjoining rules
and blocks to the cell edges. Selection belongs to the client. Copy
joins soft wraps, skips wide-cell padding and blanks concealed text.
Ctrl+C copies a selection and otherwise reaches the program. Escape
clears the selection. Ctrl+V pastes except in Neovim, where it starts
visual block mode. Ctrl+Shift+C and Ctrl+Shift+V work across panels.

The [native agent](native-agents.md) panel renders structured turns and
keeps draft edits separate from the host's transcript. A drop that waits
for confirmation or transfer checks its destination again before inserting
anything. Restarting the session or changing the draft can invalidate it.
`reading.rs` keeps a passage in view when a pane changes size.

Files tracks the cursor and selection anchor by name across listing
refreshes. A row menu targets that row for single-file actions. See
[files and transfers](files-and-transfers.md) for copying and previews.
Source hits and Output diagnostics use one-based lines and UTF-8 byte
columns for [editor jumps](editor.md). [Project windows](project-windows.md)
covers actions, Git, diffs and Markdown.

## Home

`home.rs` polls the local directory and incremental message history.
`home/participants.rs` resolves names and links from machine keys and
session ids. Failed agents have a distinct badge and a restart hint.
Room names and sorted pairs of participant addresses identify threads.
Rooms stay at the top. Direct messages follow in order of latest activity,
newest first. Select text in a message and right-click to copy it. A click
on a resolved session address opens that session.
The Chat and Machines tabs share the left panel. Drag the divider to resize
it. Its width is saved in `client/home/sidebar.json`. The conversation is
beside Chat, the overview beside Machines.

The overview (`home/overview.rs`) lists agents that need an answer or
failed, each machine's load, working and idle agents, then jobs, for all
machines or one. While it is visible, `fleet.rs` sends every online machine
`Command::Overview` every 2 s. Otherwise it reads only the local directory,
every 2 s, for the count of stopped agents on the home button and the
working, waiting, approval, failed and finished badges on agents, in Home and
on their tabs. A waiting agent is idle until
[background work](native-agents.md#session-ownership) it started ends. An
agent is finished from when all that work ends until its tab is on screen in
the active window. With other machines paired, the mark takes one more read,
since a job there can still be on its way into the local directory. Each
client keeps its own marks, in memory. Looking at an agent also sends its host
`Command::Seen`, so clients on other machines drop theirs. The host's note
lasts until the agent changes state.
A host takes load readings (`workbench/load.rs`) only while someone asks and stops 15 s
after the last request. A session's usage is its owner process and
everything below it. A job's is its own, on whichever machine runs it. A
process that outlives its parent counts toward neither. Jobs mixes Deck
jobs with the agents' own background commands, which the host reads from
each session's journal (`workbench/commands.rs`), only what is new each
time. A session that is slow to answer shows what it last reported. Their
usage counts toward the agent. A job shows its description, else its project
action's label, else its command, with a network icon when another machine
started it. GPU load comes from Windows' performance counters, `ioreg`
on macOS and `nvidia-smi` on Linux, where other GPUs show none.

The Quota tab (`home/quota.rs`) draws [quota history](native-agents.md#quota-history).
It asks every machine when opened and each minute while shown, and keeps the
last answers for the next time. Each session comes with its use by the hour,
so dragging over the graph sums the table again without asking a host.

Home keeps unsent text per thread in memory while open. A successful send
clears only the unchanged draft in the sending thread.

[History](history.md) searches hosts independently and loads conversation
pages on demand. Source searches saved files in checkout order within
four concurrent lanes. Changing the query drops the previous tasks and
their links. Each checkout keeps up to 500 matching lines. The GPUI list
has one header per checkout and one item per hit. It builds visible rows
on demand. Context shared by nearby hits appears once, including where
two pages meet.

Follow the [UI style guide](ui-style.md) for shared controls, type,
spacing and visual checks.

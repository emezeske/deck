# Project windows and development tools

Home lists each machine's projects and sessions. Opening the same project on
two machines gives each checkout its own window. General holds sessions that
belong to no project. See [runtime](runtime.md) for startup and persistence,
[files and transfers](files-and-transfers.md) for copying work, and
[the editor](editor.md) for shared buffers and recovery.

## Windows and sessions

Use the fork icon beside a project in Home or **+ → New worktree** in
a project window. Choose Empty, Codex or Claude. To carry conversation
context, right-click an agent tab and choose **Fork into new worktree**.
Deck checks out the last commit and copies any local files listed by
the primary. The new window opens as `task/project/machine`.
Its Git tab includes **Worktree**, a cumulative view from the merge base
with the local primary through working edits. See [worktrees](worktrees.md).

The client identifies a window by the host key and project UUID, or by
the host key and General. Opening it again raises the existing window.
Each window has a connection to its host. Explicit navigation to a session
looks up its owner and scope. A broadcast can change tabs in an open
window without opening another window on a passive viewer.

The host chooses each session's scope once. For a saved session without
a scope it uses the deepest matching registration. Changing a shell's
directory or navigating in Files keeps that assignment. New project tabs
start in the host's checkout. New General tabs start in its home folder.

| Operation | What persists |
|---|---|
| Move a tab, split a pane or select a tab | The client saves a layout per host and scope. |
| Close a window | Its sessions remain open on the host. Closing the last workspace brings up Home. |
| Quit Deck with Ctrl+Shift+Q | The client remembers which windows to reopen. |
| Close a tab | The host removes it for everyone. Agent transcripts remain searchable. |

Project UUIDs and default worktree UUIDs travel between hosts. Checkout
paths are local. Only the local machine can override a path. Registrations
cannot overlap. When the project declares a Git origin, the host verifies
the checkout root and origin before using the registration. A Git tab
bound to a different path must be reopened after a project moves.

## Source search

The title bar magnifier lists recent conversations for the project across
online machines. Scroll for older sessions or start typing to filter
the loaded names, ignoring case. **Load older sessions** applies the
same filter to another page. Press Enter for the first match or click
a row to visit or resume it. The fixed search button at the bottom
opens [History](native-agents.md) in Home with the project selected.
Ctrl+Shift+H opens that search directly. In a General window both searches
cover sessions outside registered checkouts across online machines.

Ctrl+Shift+F searches saved source. Source search starts
in the active machine and project, or across local projects from Home.
The project and machine filters are independent.

The client waits 200 ms after input and runs up to four checkout searches
at once. A new query drops the queued work and connections. Each link owns
its walk on the checkout's host (`workbench/source.rs`). The host returns
up to 64 matching lines per request, checking a 90 ms budget between
entries and lines. A walk expires after 90 seconds. The client displays up
to 500 matching lines per checkout.

The default query is literal and case insensitive. Case, whole word and
regular expression options affect matching. Include and exclude globs
are relative to the checkout. An exclusion wins. Hidden and untracked
files participate, subject to the ignore settings. Searches skip Git
metadata, links, binary data, invalid UTF-8 and files over 4 MiB.
Navigation uses the first match on each line and a one-based byte
column, so tabs and multibyte text reach the right place in Neovim.

## Project actions

The status bar reads version 1 TOML from a file named `.deck` at the
checkout root. To use [dictation vocabulary](native-agents.md#dictating-with-sotto-on-windows)
in the same checkout, put the TOML in `.deck/actions.toml` alongside
`.deck/dictionary.txt` instead. Both files in that directory are optional.
Register only projects you trust. Opening a project window can run its
discovery commands on the checkout's machine. This applies to every worktree.
Use [local worktree files](worktrees.md#local-worktree-files) for required
ignored inputs such as `.env.local` that each new checkout needs.

```toml
version = 1
inputs = ["scripts/build.py", "scripts/test.py"]

[select.target]
choices = ["Anukari_Standalone", "Anukari_RunUnitTests"]
default = "Anukari_Standalone"

[action.build]
label = "Build"
shortcut = "Alt+B"
argv = ["uv", "run", "scripts/build.py", "${target}"]
timeout_seconds = 1800

[action.test]
label = "Test"
shortcut = "Alt+T"
argv = ["uv", "run", "scripts/test.py"]
timeout_seconds = 1800
locks = ["foreground"]
shared_locks = ["cpu"]

[ports]
next = 3000
worker = 8787
```

Use locks only when the launcher does not acquire them itself. Waiting
counts toward the action deadline. Stop cancels a wait. Interactive
commands use `deck lock` in the terminal. Services receive stable
`DECK_PORT_NEXT` and `DECK_PORT_WORKER` values for this checkout.
Use the same assignments in proxy targets and application URLs.

Each selector supplies static `choices` or a `discover` command. Discovery
writes a JSON list such as `[{"value":"app","label":"Standalone"}]` to
stdout. Each selector reference fills one argument with the value.
Discovery pins the previous selection, including an implicit first choice.
If that choice disappears, the affected command stays disabled until a
valid selection is available.

For a versioned kit selector, use `prefer_latest = true` instead of
`default`. The default follows the largest numeric components in the labels
on discovery. For example, SDK 14.10 ranks above SDK 14.9. Ties follow menu
order. A manual selection takes precedence.

An optional `shortcut` binds Alt and one letter in the project window.
Each shortcut must be unique. Hover over an action to see its shortcut.
The same selector values and confirmations apply by mouse and keyboard.
An action with `confirm = true` always prompts.

The host stores choices and configuration state under `host/controls/`.
It refreshes choices when the checkout path, configuration bytes or declared
`inputs` change. Use the refresh icon to pick up external changes such as
a new compiler. Each input and the
TOML file must be a regular file of at most 1 MiB, reachable without
following links. Requests carry the revision of the displayed configuration
and selectors. The host rejects stale requests. The bar then reloads
and repeats the click if it still means the same command or choice.
Otherwise nothing runs, and a notice asks to check the updated choices.

| Action | Execution on the project host |
|---|---|
| Ordinary job | Runs an argument vector with a timeout of 1 to 86,400 seconds. |
| `configure = true` | Shows Unconfigured until a successful run records the current configuration and refreshes choices. |
| `launch = ["program", ...]` | On build success, rechecks configuration and runs the application with its own deadline in the same log. Another build can start while it runs. |
| `terminal = true` | Opens a PTY with the normal terminal lifetime. It cannot configure or launch a second program. |

One Output tab per project shows runs and logs. Closing it leaves the
jobs running. A project can have one active action job before its launch
phase. The host accepts up to 32 concurrent jobs including CLI jobs.
Output follows new text while at the bottom. While reading earlier rows,
the viewer uses measured line heights to keep retained rows in place as
the 600-line, 512 KiB display window advances.
Drag across log lines and use Ctrl+C (Cmd+C on macOS) or right-click
and choose Copy. Clicking a diagnostic opens its source location.
Stop requests cancellation of the process group. Job records and logs
survive disconnection. A [detached owner](runtime.md#background-jobs)
keeps the build and launch running through host replacement.

## Git and diffs

The branch control and new tab menu open the repository's Git tab.
Submodules open their own Git tabs. The host watches the checkout and
Git directory. Each viewer keeps its own selected changes and diff.
Drag the divider to resize the file list. Hover a path to see its full
name. Right-click a row to open the diff, edit the working file or copy
its absolute or repository-relative path.
For large lists or submodules an overview can arrive before verification.
Only a complete status carries a revision that authorizes changes.

The host serializes mutations per repository. It checks the displayed
revision against a fresh status including repository path, branch and
index records, changed file contents, refs and in-progress operations.
The full review budget for worktree file contents is 256 MiB. This check
detects changes since review. External writers can still race Git itself.

- The Changes view separates staged and working edits. A partially staged file
  has two entries. Unsaved editor buffers are listed separately. Git
  reads disk and the index.
- Stage and unstage move the row immediately. The host checks the reviewed
  revision, updates the index and returns the resulting status in one call.
  Other mutations wait for that reply. A failure restores the reviewed
  rows and requests a fresh status. The heading's plus stages all reviewed
  changes, including untracked files.
- Discard restores a working file from the index after confirmation. The
  undo arrow beside Unstaged applies to tracked working changes only.
  Deleting an untracked file requires a separate confirmation on that file.
  The host refuses conflicts, modified editor buffers, obstructed restores
  and paths without a staged version. No discard recurses into a directory.
- Commit staged uses the current index. Stage all and commit adds reviewed
  working paths by exact name before committing. Git runs its normal hooks.
  A rejected commit can leave staged changes.
- History reads 60 commits per page and loads more as the last rows come
  into view. Diff requests name full object IDs for historical trees. A
  compact label keeps local main visible beside a task branch at the same
  commit, each branch in its own segment. Blue means the checked-out
  branch, green another local branch, purple remote and amber tag. Dots
  flag other kinds of ref at the commit. Hover the label to see all names.
  The graph draws lanes as lines that meet at row edges; a branch tip
  starts its lane at its own dot.
- Git's output, such as the file list a commit prints, opens in the right
  pane as selectable text. The bar above both panes keeps its first line,
  with **Show output** to bring the rest back.
  The viewer supports inline and side-by-side
  layouts, more context, previous and next changes, and swapping revisions.
  The host limits Git patches and untracked file inputs to 2 MB each.
  A status reply can include small local patches. The pop-out button
  opens a [Neovim comparison](editor.md#git-comparisons) on the owning host.

Switch and fast-forward merge refuse to overwrite ignored files. Pull
fetches the configured upstream ref and allows only a fast-forward, with
automatic stashing disabled. Git Sync follows that pull with a normal
push of the verified commit to the configured upstream. A push failure
can leave the local fast-forward in place. [CLI sync](files-and-transfers.md#cli-copy-and-sync)
transfers working changes between checkouts separately from Git remotes.

When branches diverge, Deck stops before any merge or push. The viewer
can address an editable rebase request to an agent in this project on
this host. Pull asks the agent to leave the branch unpushed. Sync asks
for a normal push only after checks pass and upstream is unchanged.
Sending rechecks the repository revision and recipient, then sends a DM.
The receipt confirms delivery to Deck. Inspect Git for the result.

## Markdown

Files, Neovim and project links open a viewer on the document's host.
In agent chat and History, click a local or remote Markdown file link
to read it. Right-click and choose **Open in Neovim** to edit at the
linked line and column. The Neovim tab and editor menus both offer
**View Markdown** for Markdown buffers in the same pane.
The host watches the parent directory for replacement saves. It prefers
an unsaved Neovim buffer when available. A revision covers the text and
whether it is modified. Each viewer keeps its own position and anchors
near the center of the viewport during a resize.

The host limits documents to 2 MiB and local images to 8 MiB each. The
viewer caches up to 64 image names and 32 MiB of image data per revision.
Relative links and images resolve inside the checkout, or inside the
containing folder of a standalone document. Deck rejects paths that
leave that root. HTTP and HTTPS links open in the viewer's browser on
click. The viewer does not fetch remote images.

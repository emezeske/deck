# Project windows and development tools

Design notes for discussion. This file records decisions and proposals
separately. [Architecture](../ARCHITECTURE.md) describes the current app.
Implementation waits for approval. Keep Home focused on finding machines,
projects, people and conversations. Put work on a checkout in its window.

| Area | Direction |
|---|---|
| [Windows](#windows-and-sessions) | One window per machine and project, plus General |
| [Neovim](#editor-and-typography) | Fix focus, improve scrolling and match VS Code typography |
| [Search](#source-search) | Ctrl+Shift+F for files, Ctrl+Shift+H for agent sessions |
| [Project actions](#project-actions-and-the-status-bar) | A checked-in `.deck` file drives the bottom bar |
| [Git](#git-and-diffs) | Review staged work, compare commits and hand divergent pulls to an agent |
| [Previews](#markdown-and-web-apps) | Native Markdown and independent browser sessions at a shared URL |
| [Plan](#suggested-sequence) | Proposed order and [questions to revisit](#questions-to-revisit) |

## Windows and sessions

**Decided.** One project per window, with a separate window for each
machine's checkout. Anukari on Windows and Anukari on Mac can sit side by
side. Each machine also has a General window for unassigned sessions.

**Proposed behavior**

- Use the host key and project UUID as the window identity. General is
  a distinct scope. Use the project name and machine name in the title.
  Opening a project again focuses its existing window on that client.
  Keep the checkout identity available for future worktrees.
- Home opens the requested project or General window. Clicking a session
  in Home, a search match, a chat byline or a notification raises the
  correct window and selects the tab. Preserve the current host and tab
  identifiers used by chat, history, scripts and CLI commands.
- New tabs in a project start in that machine's checkout. Explicitly
  opening a file in another registered project routes to that project.
  Assign a session once at creation. Changing a shell's directory or
  browsing up in Files must not make its tab jump to another window.
  General starts new tabs in the host's home folder.
- Keep sessions and their project membership on the host. Open, rename
  and close propagate to clients viewing the same project. Do not pop
  open another window on a passive client. Layout, window placement,
  selected tab and which windows reopen are per client. Reuse the host
  connection where practical and subscribe only to visible content.
- Closing a window hides its sessions on this client. Closing a tab closes
  the session everywhere. Only Claude and Codex retain closed history.
  Keep Home accessible after closing the last project window. Keep Quit
  separate so closing one particular window can no longer end the app.
- A missing checkout or offline host keeps its window identity and layout.
  Show what is disconnected. Never redirect a pending action to another
  machine. If a project directory moved, let the owner reconnect it.

**Migration and verification.** Preserve the original layout until migration
succeeds. Partition each saved machine layout by registered checkout,
matching the most specific root first. Keep unmatched tabs in General.
Preserve tab order and useful splits by removing unrelated tabs and
collapsing empty panes. Do not restart sessions to move them. Verify with
a mixed layout, an unavailable host, a renamed project, an agent resumed
from history, and a second client with different splits. Repeat the
migration and check for missing or duplicate tabs.

**Tool tabs.** Keep the repository, file or app identity on the host.
Selections, search input, split widths and scroll positions are local
unless they are inherent to the shared session, as in a Neovim buffer.
Opening a diff on one machine should not replace another reader's diff.
No new tool needs an agent archive entry.

## Editor and typography

**Requested.** Give Neovim some breathing room, a scrollbar, working Tab
completion and a way to see the shape of a file. Make the monospace font
adjustable globally. Aim for the owner's VS Code C and C++ colors.

**Decided.** Add the scrollbar. Leave the minimap out of the current scope.

**Proposed.** Reproduce the focus bug first. Type `:edit ` and a partial
filename, then Tab and Shift+Tab. Both keys belong to the focused editor
in command, insert and normal modes. A focused rename field, dialog or menu
keeps its own keyboard handling. The host already knows the Neovim key
names. Trace input through GPUI and the dock before changing key translation.
Exercise completion after tab switches, splits, reconnect and restore.

Start with 8 logical pixels on the left, 4 above and below, and space for
a slim, always visible scrollbar on the right. Use one content rectangle
for grid sizing, painting, pointer input and selection. The bar follows the
active Neovim split. Drag its thumb or click the track to scroll the actual
editor, preserving modes and letting Neovim handle folds and wraps. Do not
change the buffer just because the pointer moves. Check the
[Neovim viewport events](https://neovim.io/doc/user/api-ui-events/) against
Deck's single-grid attachment. If necessary, report visible lines from
inside Neovim. Avoid per-frame polling.

If revisited, try the minimap as a separate option on a large C++ file.
The host could send a bounded overview of the live buffer on edits and
just the viewport position when scrolling. Hide the map first when space
is tight.

The Windows VS Code settings specify IBM Plex Mono Medium, size 13,
normal weight, ligatures on, window zoom -1 and Dark+. Deck uses a 14 px
font with platform-specific families today. Compare actual glyph widths and
rows per screen at the same display scale before choosing a default.
Use Ctrl+Plus (also Ctrl+=), Ctrl+Minus and Ctrl+0 to adjust and reset all
code grids on this client, including remote editors, terminals, agents
and diffs. Persist across restarts. Keep the rest of the UI stable. Test
mouse targeting and the active client's grid size at different scales.

Use a Deck-only Neovim palette matching Dark+. Start with background
`#1E1E1E`, text `#D4D4D4`, keywords `#569CD6`, control flow `#C586C0`,
functions `#DCDCAA`, types `#4EC9B0`, variables `#9CDCFE`, comments
`#6A9955` and strings `#CE9178`. Leave standalone Neovim settings alone.
Compare a real C++ file. Matching the palette is feasible. Matching every
token depends on syntax and semantic information supplied by the editor.

## Source search

**Decided.** Default to the active machine. Offer All machines explicitly.
A search for the current project across all machines should make it easy
to spot a checkout where a change is missing.

Ctrl+Shift+F opens source search. Ctrl+Shift+H opens project
session history.

**Proposed.** Retain the tab-bar magnifier for history with a clear
tooltip. Keep both searches reachable from Home. A source search opened
from a project starts in that project. From Home it starts in all registered
projects on the local machine. Project and machine scope are independent.

Use literal text by default. Show case, whole-word and regex toggles next
to the query. Expand details for include and exclude globs and a checked
Respect .gitignore option. Include untracked files and hidden source such
as `.github`. Skip .git directories, binary files and symlink traversal.
Define globs relative to each checkout. An exclusion wins over an inclusion.
Include checked-out submodules and group their paths under the parent.
Keep results from different machines distinct even at the same revision.

Start with on-demand search on the host using the ripgrep engine. Search
saved files and label that scope. Stream matching lines with file, line
and column, grouping by machine, project and file. Make regex errors,
offline machines, limits and truncation visible. Cancel superseded searches.
Support expanding nearby lines and opening the exact match in Neovim on
the owning machine. Reuse an open buffer and protect unsaved edits. Test
columns with tabs, Unicode and CRLF. Defer replacement across files.

## Project actions and the status bar

**Requested.** Let the repository define buttons and menus. Anukari's
scripts are the authority for its build and tests. Deck should not need
an embedded CMake extension.

**Decided.** Use one reusable Output panel with a run picker, live logs
and Stop for builds and tests. Use terminals for interactive commands.

**Proposed.** Reserve one compact row at the bottom of the project window.
Use the terminal palette with a blue accent and high-contrast labels.
The active configuration should be legible without opening a menu.
Keep the machine and project visible when remote. Put infrequent actions
under More. At narrow widths collapse labels and selectors first.
Keep the running action and Stop visible.

```text
Anukari  Windows    main    Release    Build [Standalone]    Run [Standalone]    Test    More
```

Use a versioned TOML file named `.deck` at the checkout root. Keep the
format small. A selector has static choices or a command returning JSON.
An action has a label, argument vector, timeout and output mode. Reference
a selector as one argument. Keep branching, build sequences and tool
discovery in project scripts. Values and the last successful configuration
belong to the host, keyed by checkout and machine, outside the repository.
Missing configuration leaves a useful bar with Git, search and job state.

Illustrative syntax for two existing Anukari commands, with a fixed list
to show the shape. This is a design sketch.

```toml
version = 1

[select.target]
choices = ["Anukari_Standalone", "Anukari_RunUnitTests"]
default = "Anukari_Standalone"

[action.build]
label = "Build"
argv = ["uv", "run", "scripts/build.py", "${target}"]
timeout_seconds = 1800

[action.test]
label = "Test"
argv = ["uv", "run", "scripts/test.py"]
timeout_seconds = 1800
```

For a dynamic selector, a project script returns a JSON list such as
`[{"value":"Anukari_Standalone","label":"Standalone"}]` on stdout.
Diagnostics go to stderr. Pass the value as a single argument, never the
display label. Cache the results for that checkout and configuration.
If a saved target disappears, disable the affected button and ask for
a new target. Never build a different target silently.

**How Anukari would use it**

| Control | Behavior |
|---|---|
| Build target and Build | Select a buildable target or the default set. Call `uv run scripts/build.py` with the selected target, or no target for the default set. |
| Run target and Run | Independently select a runnable target. Build that target, then launch its executable on the host only if the build succeeded. Show where the app will appear. |
| Test | Run `uv run scripts/test.py` once. It already builds the tests. |
| Package | Invoke the repository's platform-specific packaging command, including CPack where appropriate. Keep signing and publication separate. |
| Toolkit and build type | Choose the available toolchain and configuration on this machine. Show a pending change until configure succeeds. Never label a failed configuration as active. |
| Reconfigure | Run the repository's configure command. A separate confirmed Reset cache and reconfigure names the exact build directory and clears only the intended CMake state. |

The [CMake File API](https://cmake.org/cmake/help/latest/manual/cmake-file-api.7.html)
can supply target types and artifacts to an Anukari script. The existing
Windows build contains a Ninja Release codemodel and 15 executable entries.
Several are imported tools. Filter out dependency tools, then let Anukari
decide which executables make sense to run. Use the executable artifact,
never a neighboring debug symbols file. Refresh choices after configure or
explicitly on request. If metadata is absent or stale, offer Configure.
Keep the Windows MSVC environment setup in Anukari's scripts.

**Execution.** Reuse Deck's host jobs for builds and tests. Include the
command, elapsed time, Rerun and clickable file locations in Output.
Success should not steal focus.
Surface failures immediately. Reattach after a client reconnect. Prevent
overlapping writers to the same build directory. A long-running
application has its own
process lifetime, separate from the build job. Closing Output hides it.
Stopping an app must target only the process Deck started.

Treat a checked-in command, including discovery, as executable code.
Reading configuration is passive. Run only on explicit action or after
trusting this checkout on this host. Show the command and request renewed
trust if the executable configuration changes. Use bounded waits, validate
selector values and avoid constructing shell strings. Do not run commands
merely because another client opened a window.

## Git and diffs

**Requested.** One Git session per repository, including submodules.
Show local changes, history with a graph, branches and the usual actions.
Prefer side-by-side diffs, fall back to inline when narrow, allow either
manually, and compare any two commits.

**Decided.** Commit uses the staged changes. Offer a separate Stage all
and commit action. Pull and the pull step of Sync can only fast-forward.
When the branch has diverged, let the owner choose an agent session and
preview an editable request to rebase onto the upstream and resolve
conflicts. For Sync, the approved request authorizes the selected agent
to finish with a normal push after verification. Never force push.

**Proposed.** Open Git from the status bar branch name or the new tab menu.
Reuse that repository's existing session. All operations run on its host.
Show the checkout and branch, upstream and ahead/behind counts, then
Changes and History. Refresh after Git operations, on focus and when
watched files change. Opening Git never pulls or edits files.

- Changes groups conflicts, staged changes, unstaged changes and untracked
  files. Include renames, additions and deletions. A partially staged file
  appears in both relevant groups. Show unsaved editor changes separately
  so a commit cannot silently imply that they went in.
- Clicking an unstaged path compares the index with disk. Clicking a staged
  path compares HEAD with the index. Untracked text opens as an addition.
  Start with whole-file stage and unstage. Keep a multiline commit draft
  scoped to the repository. Show the exact staged paths before committing.
  For Stage all and commit, preview the additional changes, including
  untracked files, deletions and unstaged parts of partially staged files.
  Respect ignores. Run normal Git hooks and keep the draft on failure.
- Keep Pull, Push and Sync separate from Deck's existing `deck sync`, which
  transfers local changes between machines. Git Sync pulls and then pushes
  the current branch to its upstream. Require [fast-forward only](https://git-scm.com/docs/git-pull)
  even when the local Git configuration prefers rebase. If it cannot
  fast-forward, stop before push. Distinguish divergence from a missing
  upstream, dirty files, authentication problems and network failures.
  Show what completed. No automatic stash, reset or force push.
  Branch switching lists local and remote branches, asks before creating a
  tracking branch and leaves conflicting work intact.
- History presents a paged graph, refs, subject, author and local time.
  Selecting a commit opens its full message and file list. The context menu
  copies the message or full hash. Diff against the first parent by default,
  offer other parents for merges, and treat a root commit as additions.
  Select two commits to compare their exact trees. Label both endpoints,
  allow swapping and show a changed-file list before the file diff.
- A submodule row shows the recorded and checked-out commits and whether
  the nested checkout is dirty. Open its own Git session with one click.
  Show an uninitialized submodule explicitly. No recursive commit or push.
  Anukari has four such paths, including lib/JUCE.

### Ask an agent to rebase

On divergence show local and upstream branch names, ahead/behind counts
and Ask agent to rebase. Offer live Claude and Codex sessions on this
machine in this project, with idle agents first. Never route to a similarly
named checkout elsewhere. For a submodule include its exact path. Offer to
start an agent here if there is no suitable session. Sending uses Deck's
normal DM delivery. A busy agent can finish its current turn first.

The preview shows the actual machine, repository path, local branch,
upstream and observed commit IDs. If the branch or checkout changes
before Send, refresh the preview. A Sync request might read as follows.

> In Anukari on Windows, the current branch main has diverged from
> origin/main. Check the checkout, branch and working changes before
> starting. Fetch upstream, rebase the local commits onto origin/main and
> resolve conflicts while preserving both sides' intended changes. Stop
> and ask if an edit is ambiguous or unrelated work is at risk. Run the
> relevant checks. If they pass and the intended changes are all accounted
> for, push normally to origin/main. Never force push. If upstream moved,
> stop and report it. Report the resulting HEAD, status, tests and push result.

For Pull alone, I propose ending the request after verification, with an
explicit instruction to leave the branch unpushed. Make that distinction
visible in the preview. A failed check or unresolved conflict blocks a push.

Show a link to the DM. Sending a request does not mean the rebase
succeeded. Refresh from Git when the repository changes and show any
rebase in progress. Never repeat a request on reconnect.

### Repository operations and diff viewer

Use Git itself on the host. Serialize Deck's mutations per repository.
Recheck the branch, index and relevant files before applying a change.
If a peer or external tool has changed the proposed commit, refresh the
preview and require another click. Never commit or push an unseen revision
as part of retrying a lost connection. Keep credentials in the host's
existing Git setup. Show a bounded error when interaction is required.

Build one native, read-only diff viewer for working changes, historical
files and two-commit comparisons. Keep navigation, file list and selection
as the layout changes. In Auto, try side-by-side when both panes can fit
about 80 code columns after gutters. Use actual font metrics. Keep the
user's explicit Inline or Side by side choice. Align changed lines, mark
intraline edits, show line numbers and allow expanding omitted context.
Support previous/next change, copy and opening the working file at the
matching line. Show binary, large-file, mode-only and rename-only changes
honestly. Load hunks on demand.

Neovim diff mode is a useful editing tool. Using it as the main review
surface would couple responsive layout and comparisons of historical
blobs to temporary buffers, editor configuration and modal input. Keep
editing in Neovim. Defer conflict resolution UI and staging individual hunks.

## Markdown and web apps

**Decided.** Markdown is a non-archived session. Agent-built web apps
should open inside a Deck tab, even if that adds a browser runtime.
Each viewer starts at the same URL and navigates independently.

**Proposed for Markdown.** Render natively. Open a saved file from Files,
a link or Neovim. A preview attached to a buffer follows unsaved edits.
Include headings, lists, tables, code blocks with copy, relative images
and links. Resolve assets on the owning host within the project. Never
execute embedded scripts or silently fetch external content. Offer Edit in
Neovim. Restore open previews by path. Closing a preview leaves no archive.

**Proposed for web apps.** Use a Chromium Embedded Framework (CEF)
process separate from Deck's main UI. Load it on demand. Give a tab Back,
Forward, Reload, the current address and Open externally. Start with local
HTML and HTTP apps served by the project. Support forms, keyboard input,
audio playback, file selection and downloads. Keep the browser sandbox,
isolate storage by project and machine, expose no Deck commands to pages
and handle renderer crashes without taking down terminals.

| Approach | What it buys | What it costs |
|---|---|---|
| Platform web views | Smaller install | Windows WebView2 and macOS/Linux WebKit can differ on the same page. |
| Embedded Chromium | A common engine and a real Deck tab | Packaging, updates, resource use, sandboxing and native input integration on three platforms. |
| External browser | Existing profiles and browser tools | Leaves the workspace. Keep as a secondary action. |

Prototype the hardest case first. Have an agent serve a preset comparison
tool on the Mac bound to loopback. Open it on Windows, play two examples,
fill in a rating, submit exactly once, switch tabs, disconnect and reconnect.
Also test Linux, high DPI, menu overlays, keyboard focus and an interrupted
form. The server stays on its machine. Opening a page should never publish
the server on the LAN or automatically run a script on restore.

Each client renders locally. Save the project's starting URL and owning
machine with the tab. For a remote loopback URL, explicitly connect that
one service through Deck's paired connection. Bind the client endpoint
only to loopback. Support HTTP, WebSockets and media range requests.
Keep a distinct origin for each app and avoid forwarding arbitrary ports.
If a page redirects to a different local service, require a separate grant.
Keep navigation, cookies, audio and unsent form data local. Keep submitted
feedback on the server. Never replay a form submission on reconnect.

**Before choosing the runtime.** Verify GPUI composition, local audio, cross-platform
distribution and updates before settling on CEF. If the cost is too high,
review a system web view with the same preset tool before changing course.
Do not use a web view as a general rendering layer for the rest of Deck.

References for the prototype include [system web view engines](https://v2.tauri.app/reference/webview-versions/)
and [CEF's off-screen rendering interface](https://github.com/chromiumembedded/cef/blob/master/include/cef_render_handler.h).

## Suggested sequence

1. Reproduce and fix Tab handling. Add padding, adjustable type and the
   scrollbar. Test the palette on real C++ at the same display scale.
2. Introduce project windows and General. Migrate existing layouts and
   verify that reconnect, close, resume and focus preserve session identity.
3. Add source search and reliable jumps to a file and line. Reuse the same
   navigation for build errors and diffs.
4. Add the project bar, Output and a small Anukari configuration. Validate
   Build, Run and Test before adding toolchain, configure and packaging.
5. Build the native diff viewer and read-only Git views. Add repository
   mutations only after reviewing staged and unstaged comparisons, hooks,
   conflicts and concurrent changes from other clients.
6. Add Markdown. Prototype embedded Chromium with a remote preset app as
   a separate project before taking on the runtime distribution work.

For every new tool, verify the local and remote case, a second client,
restart, loss of connection and a narrow window on Windows, macOS and
Linux. Keep transient view choices on the client. The host validates
actions against the selected checkout. Never run an operation twice when
the connection drops after the host has accepted it.

## Questions to revisit

- Optional minimap, deferred at the owner's request.
- Whether a Deck-specific C++ language server setup is needed after
  comparing Dark+ with the existing Neovim configuration.
- Exact toolkit discovery, reconfiguration commands and packaging scripts
  for Anukari on each OS. Confirm them with an actual build tree before
  exposing a reset action.
- Browser distribution size, update policy and origin handling for apps
  using absolute localhost URLs. Resolve with the preset comparison test.

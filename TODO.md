# To do

Open work and the roadmap. Mark an item done (`[x]`) in the commit that
finishes it; add items as they come up. Done items stay until the section they
are in is finished, then go.

## Foundation pass

Finish in order before any roadmap design work.

- [x] Stabilize idle connections, log the destination, measure traffic, and
      test restarts, disconnection and input during a network outage.
- [x] Synchronize tab closure, including across a reconnect, and offer Close
      on any tab.
- [x] Let the latest input or click control terminal size and restore
      keyboard focus to the content on macOS.
- [x] Check per-client window and layout restoration, recover Neovim files,
      positions and unsaved work, and disambiguate Codex sessions.
- [x] Run the full three-machine acceptance pass with matching builds,
      concurrent operations, repeated restarts, traffic and process checks.
- [x] Deep-review the entire codebase, simplify the architecture where it
      helps maintenance, fix defects with regression tests, and repeat
      validation on all three platforms.
- [x] Fuzz tabs, renames, saved content, window opens and closes, disconnects
      and restarts. Check invariants between rounds, record reproducible
      seeds and turn failures into regression tests.

## Three-machine checks

GLADOS (Windows), mac.lan and wintermute (Linux) each run one everyday
host on 7711. Keep the everyday identities paired. Use a private Xvfb
display for the Linux dev UI. Never send global input or stop other
programs on the Mac.

- Run `cargo xtask test-ui` on each machine with a desktop. The test uses
  its own windows, layouts and in-process key events.
- Run `cargo xtask fuzz 40000 64` with Neovim and a desktop. It checks
  frame round trips, two clients against a model of the host's tabs,
  file contents and unsaved edits across a forced host restart, and
  native windows against expected layouts after closing and reopening.
  Each phase prints `cargo xtask fuzz <seed> 1` before each round.
  Use the last printed command to replay the same sequence of actions.
  On Linux include `cargo xtask fuzz 2 1` to exercise a host crash
  during editor startup. Check that no process remains in the test folder.
- Run `cargo test -p deck-host --features test-support --test end_to_end`
  with Neovim, Claude Code and Codex installed. The CLI tests use isolated homes
  and a local provider with scripted responses.
- Check each direction with `cargo xtask check-peer <ip:port> <fingerprint>`.
  For live tabs, append `receive unix <token>` on one peer and then
  `send unix <token>` on the other. Use `windows` for a Windows host.
  Use a fresh alphanumeric token of 8 to 32 characters. Reverse the two
  roles and overlap runs. Verify the host's list and all window layouts
  return to the original set.
- Restart hosts separately, including during an edit. Check each client
  reconnects, input still works, sessions resume, ids stay stable and old
  processes disappear. Restart clients and compare saved layouts.
- Test a minute offline with an expiring block on Deck TCP traffic only.
  Check disconnected input stays dropped and all links recover. Compare
  idle and active TCP byte counters.
- [x] After the final checks remove test pairings for Linux (d0d029f3),
      Windows (0050c94e) and Mac (495c0f4f).

The Mac window-list test needs Screen Recording permission in the app
running it. The SSH session lacks that permission. The in-process UI
tests run over SSH.

One Linux loopback handshake failed authentication in an early fuzz
run at seed 40029. Replaying it, 2,048 handshake tests, 1,024 connections
to an isolated host and the next 64 rounds passed. The cause is unknown.
Keep the authentication check strict and capture both sides if it recurs.

PowerShell can lose initial input while its line editor starts. A scrolled
view can drift at the 10,000-line history limit. Both are accepted.

## Roadmap

See [Project windows and development tools](docs/project-windows.md)
for the workbench design and shortcuts.

- [x] Neovim input, padding, scrollbar and adjustable typography
- [x] Project windows per machine and General for unassigned sessions
- [x] Search source files across projects and machines
- [x] Repository-defined actions and build output
- [x] Git changes, commit graph, submodules and responsive diffs
- [x] Native Markdown viewer
- [x] Easy updates that restart into the same state, including agent version
      updates

### Next, in order

1. Design worktrees as the unit of work.
2. Design agent supervision in Home. Show current tasks, working and idle
   agents, completions, requests for attention and changes since the last
   visit. Jump directly to a question or result.

### Native agent conversations

See the [protocol findings and rollout gates](docs/native-agents.md).

- [x] Check both agent protocols and terminal resume on all three platforms.
- [x] Read saved Codex and Claude conversations in Home History with shared
      Markdown, collapsible activity, links and bounded page navigation.
- [x] Add native session ownership, reconnect, replay and persistent drafts.
      Rehearse host replacement during an approval with a scripted adapter.
- [x] Run Codex through its native app-server for new sessions, resume and fork.
- [x] Run Claude Code natively with streaming replies, queueing, restart and fork.
- [x] Check native workflows, account plans and metered usage on all three hosts.
- [x] Integrate revisioned drafts, multiline editing and attachments into the composer.
- [x] Connect the native composer to Sotto and verify remote targeting.
- [x] Dictate into search, Git commit messages, editable terminal drafts and
      Neovim. Use selective hints from visible documents, diffs and build output.

### Session lifecycle

- [x] Start the host at desktop login, recover after crashes and keep
      terminals and agents alive across updates and host restarts.
- [x] Restart one tab, continue a conversation, or shut down local
      sessions with bounded readiness checks and explicit force.
- [x] Coordinate matching builds, health checks and rollback across hosts.

Leave sleep and wake behavior to the OS.
Wake-on-LAN is out of scope.

If we revisit sleep management, consider delaying automatic sleep while
an agent, build or transfer is working or someone is using a remote
session. Let the display turn off, respect manual sleep and release the
request when work ends, including on cancellation or failure.

## Ideas on ice

These are outside the roadmap. Reconsider only after a new design discussion.

- Luau scripting if real workflows outgrow the CLI.
- Drag remote files into native apps if they can accept files on demand.
  Avoid downloading on drag start or requiring a separate preparation step.
  Today, copy to a local Files tab first.
- Claude Code Channels if generally available custom channels can start
  and resume unattended without repeated approval.
- Embedded browser with native rendering and Wayland support on Linux.

## Done this cycle

- [x] Retain Claude Code and Codex history, including older native sessions
- [x] Search agent conversations in Home and by project across paired hosts
- [x] Reopen closed agent tabs or fork a separate session on the owning machine

- [x] Wheel input for mouse-aware applications and Neovim, plus Shift+wheel for terminal history
- [x] Click URLs, terminal hyperlinks and file locations in session grids
- [x] Synchronized Files sessions, local and remote previews, editing and project-scoped file operations
- [x] Stream file and folder copies between machines with progress, cancellation and drag and drop
- [x] Drag local files to desktop apps and drop files on Deck sessions to open or paste paths

- [x] Select and copy grid text and paste through shortcuts and a context menu
- [x] Wake Claude Code tabs from the Deck inbox with file change hooks

- [x] Deck Home with machine presence, session navigation, projects and chat
- [x] Agent CLI, session context, on-disk guide and bounded remote jobs
- [x] Durable direct messages and rooms, mentions, subscriptions and inbox waits
- [x] Project-scoped copy and Git working changes across paired machines
- [x] Develop Deck inside Deck with a separate development network

- [x] Encrypted, authenticated connections and pairing by code (protocol 6)
- [x] Windows, macOS and Linux clients reach each other's hosts
- [x] `deck-host unpair`, and `pairing` lists paired machines
- [x] Hosts found on the local network (UDP 7711)
- [x] One window per host, "Connect to..." in the "+" menu, restored on
      restart
- [x] One host per state folder (`host/host.lock`); the client reaps hosts it
      starts
- [x] A failed open shows why in the window (protocol 7)
- [x] macOS: Deck.app in ~/Applications, the login shell's PATH, the window
      no longer grows at each start
- [x] Neovim tabs named after their buffer, with an end-to-end test
- [x] `xtask screenshot`, `click` and `type` on Windows, macOS and Linux, with
      `--window <title>`

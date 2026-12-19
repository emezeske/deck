# Deck architecture

The map of the code as it is. What Deck is for, and why it is shaped this
way, is in [the design doc](https://claude.ai/artifact/XSsq1qv4Rs2WgLkzJYWhW5).
Update this file in the change that alters what it describes.

## Workspace

| Package | What it is |
|---|---|
| `deck-protocol` | The messages between client and host, the `Grid` type, its run-length frames and diffs (`frames.rs`), and the encrypted connection (`secure.rs`), and the LAN discovery messages (`discovery.rs`) |
| `deck` | CLI for projects, terminals, agent history, remote jobs, file transfers, chat and agent notices |
| `deck-crash` | Local crash monitor, panic reports, UI heartbeat and rotating logs |
| `deck-host` | The host binary: owns surfaces and serves them over TCP |
| `deck-client` | The GPUI client binary: shows one host's surfaces as dock tabs |
| `xtask` | The dev commands, run as `cargo xtask <command>` |

## Processes

The installed desktop launcher doubles as a per-login supervisor
(`deck-client/src/service.rs`). Windows starts it through the user's Run
entry, macOS through a LaunchAgent and Linux through XDG autostart. It holds
`host/service.lock` and restarts the host and GUI independently with backoff.
The GUI owns the tray menu. A second launch requests Home. An explicit
shutdown leaves the stopped marker until the next launch.

Each machine runs one host (`deck-host [address]`, listening on
`0.0.0.0:7711`, every interface, by default). A client (`deck-client
[address]`, `127.0.0.1:7711` by default) is a window attached to a host.
The host owns every surface; a client draws grids and sends keys, pastes,
resizes and requests. Surfaces outlive clients: a client that restarts gets
the host's surface list in `Welcome` and reattaches. An unmanaged client whose first
window (this machine's host) finds no host on a loopback address starts
`deck-host` from beside itself, detached,
logging to the host's state folder; for the default address it passes none,
so that host listens on every interface. It reaps that process when it
exits, and a host that exits while starting has its error (from its log)
shown as the client's reason. A host holds an exclusive lock on
`host/host.lock` for its life (`deck-host/src/host_lock.rs`, the operating
system's, so it goes with the process however it ends): a second host on
one state folder, which would run every surface and agent session twice,
waits 2 s for an exiting one and then refuses to start.

### Session lifetime

Each terminal, Claude or Codex tab has a separate `deck-host --session`
process. It owns the PTY and emulator or the native app-server. An exclusive OS lock in
`host/sessions/ID` protects launch. The host proxies surface requests to its
owner on authenticated loopback with a separate session protocol version.
Reattachment preserves the original launch, agent identity and activity.
After logout or terminal loss, use saved output and native transcripts.
Explicit restart stops just one program and reuses its tab id. A continuation
is a local inbox entry bound to the native conversation and new launch.
Shutdown tickets track readiness separately from message receipts. See
[the CLI guide](docs/agents/README.md) for behavior and timeouts.

The [native conversation design](docs/native-agents.md) describes the
second driver in `session/live.rs`. A detached owner chooses a PTY or a
native adapter once at launch. Both agents use private stdio with shared process management in
`session/live/runtime.rs` and `wire.rs`. The native adapter
replays activity and the exact provider thread ID on host attachment.
The provider publishes into `deck_protocol::live::Driver`. The owner
serializes writes, retains numbered events and pending decisions, and
locks each conversation while its draft is open. A paired viewer uses
the same control link as a local one. Session protocol 2 negotiates a
terminal-only subset with version 1 owners independently of the client
protocol. Viewer state is disposable. The journal survives a host restart
for the lifetime of its owner.

The composer sends revisioned edits to the detached owner. The read cursor
tracks draft revision separately so typing cannot evict earlier replies.
A viewer keeps local edits alongside their base until a save succeeds.
A competing revision requires a choice before the next save or send.
The owner accepts a submission only for the displayed launch and agent
control revision. It persists the text and image references until the
provider acknowledges delivery. A crash restores an unconfirmed draft
without sending it. A fresh Codex thread inherits the draft from its
predecessor when an unused tab restarts.

On Windows the client connects to the local Sotto daemon over an
owner-only, versioned named pipe. Each peer checks the other process,
its executable path and logon. The keyboard hook snapshots the foreground
window and an opaque composer generation. An explicit mic request has a
separate token. Connection, utterance ID, host key, launch, draft, selection
and local edit generation identify the destination. The preview stays on
the microphone machine. All targets share a live preview component. The
component advertises the recording token on its window for Sotto to suppress
its floating preview. Partial updates go directly to that view.
For agents a final conditional `Action::Dictate` reaches
the session owner. It checks draft and launch, rejects intervening agent
questions and persists without submitting. A lost receipt never retries.
Local inputs bind the same pipe to a focused field and validate the original
selection and text on delivery. Terminals stage a command locally until
explicit Paste. The host rejects in-flight pastes from views detached
by a restart. Protocol 27 adds a single-use Neovim ticket on the session host.
It compares the insertion point and changedtick and inserts literal text
in one Lua call. Visible pane vocabulary is sampled locally at recording
start, without directory scans or another network round trip.
See [dictation](docs/native-agents.md#dictating-with-sotto-on-windows).

Run `cargo xtask agent-compatibility` to compare installed versions.

### Coordinated updates

The invoking CLI pins the participating addresses and keys. A versioned
update exchange uses the existing encrypted listener and paired identities,
independent of the workspace version. Each host starts an independent
installer from its own installation. The coordinator supplies an operation
UUID and phase only. Each installer builds origin/main in a separate
checkout. The installer lock protects a stable checkout path and a
dedicated Cargo cache under `updates/`. Cached build tools embed their
source paths, so the installer must never write to the developer's target
directory. Once a commit clears the recovery marker, the installer prunes
verified rollback copies and retries files held open by older processes.
All revisions must match before activation. Local workers keep the previous
files, ask the supervisor to reload, and verify the new host and GUI before
reporting health. A live GUI holds the managed client lock. Each terminal
still open must have reattached to its original owner. Coordinators wait
for the workers to record their final decision. Workers restore previous
files if verification fails or confirmation times out. If the installer
exits in the middle of a swap, the supervisor takes its lock and restores
each backed-up file unless the worker recorded a commit.
This is a bounded rollout. A partition during
final confirmation can leave different revisions on different machines.

## Connections and pairing

Every connection is encrypted and authenticated with Noise
(`Noise_XX_25519_ChaChaPoly_BLAKE2s`, `deck-protocol/src/secure.rs`), then
carries postcard frames split into Noise messages. Each state folder has an
identity, a key pair in `identity.key`, made on first use; the host and the
client of one instance share it, which is how a host knows a client on its
own machine (the handshake proves the client holds that private key). The
host serves its own machine and machines paired with it; nothing else gets
past `Hello`.

A machine the host does not know gets `PairingRequired` with a six-digit
code, which the client shows; `deck-host approve <code>` on the host's
machine pairs it (`deck-host pairing` lists the waiting machines and the
paired ones), and only the host's own machine may approve. `deck-host
unpair <name or key prefix>` removes a paired machine and ends its open
connections at once; a connection that was being admitted as it happened
checks again under the client list lock before it receives Welcome.
The code comes from the handshake hash,
and the client refuses a code no handshake of its own produced, so a
machine in the middle cannot pass on the code the host gave it. The waiting
client asks again every 3 s, sending the code it shows so the host keeps
it. The window checks the host key on every retry before sending that code.
Tab actions can wait for the first pairing. Keys and pasted text cannot.
The host forgets a request after 10 minutes, keeps 16 at most, and
gives out at most 10 new codes a minute (`deck-host/src/pairing.rs`).

Until a connection is trusted it has 10 s in all to finish the handshake
and say hello, its `Hello` may be at most 1 KB, and at most 32 such
connections from other machines run at once; connections from loopback are
not counted, so a flood never locks out the host's own client
(`deck-host/src/admission.rs`). A client from before protocol 6, which
spoke plaintext, gets a plaintext `Refused` naming both versions.

A host listening beyond loopback announces itself on the local network
(`deck_protocol::discovery`, `deck-host/src/discovery.rs`): a client
broadcasts a fixed-size query to UDP 7711, and the host answers by unicast
with its machine name, full public key, TCP port and protocol version, in
a fixed byte layout. The query is padded to more than any reply, replies
are limited to 20 a second across all senders, and nothing is logged per
packet. Discovery is only a hint: a client connects to what it found
through the same handshake, pairing and pinned keys as to a typed address,
and since anyone can announce a known host's name and key, a window on a
host chosen by key refuses, before `Hello`, an address whose handshake
shows another key, and tries the next.

## Instances

The everyday Deck runs from `bin/` in the state folder, where `cargo xtask
install` puts a release build, moving a running executable aside rather
than overwriting it. On macOS that build is the app bundle
`~/Applications/Deck.app` instead, where Spotlight and Launchpad find it
(all three executables in `Contents/MacOS`, `deck.icns`, signed ad hoc),
assembled in `bin/` and swapped in whole, the old one moving to
`bin/Deck.app.old` (`xtask/src/macos_bundle.rs`). A dev instance (`cargo xtask dev`) runs from
`target/debug` with `DECK_STATE_DIR=tmp/dev-state`, address
`127.0.0.1:7712` and `DECK_INSTANCE=dev`, which marks its window titles with a
" (dev)" suffix. Host and client record their process ids (`host/host.pid`,
`client/client.pid`). `xtask` asks the supervised dev instance to stop its sessions through its authenticated CLI. It only uses verified process ids for unmanaged instances. On Linux the dev client runs
on a private Xvfb display (`:7712`, its id in `tmp/dev-state/xvfb.pid`)
with Mesa's software Vulkan driver, so `xtask`'s screenshot, click and type
can reach it with XTest without touching the owner's desktop
(`xtask/src/x11.rs`); its host and terminals inherit that display. On
macOS the tools find the client's window in the window server's list,
capture it with `screencapture -l` and post input to the client process
alone (`xtask/src/macos.rs`); since GPUI stops drawing a completely
covered window and takes input only in the active one, they raise the dev
window when needed, and a detached `xtask` process gives the focus back
once they stop (its marker is `tmp/dev-state/xtask-raised`).

## Commands, directory and chat

Protocol 11 adds `control.rs`. The CLI, Home and host workers use a Link
with the same authenticated Hello as the GPUI client. Requests are serial
per connection, with finite deadlines and no automatic retries of writes.
Hosts check the peer key before dispatch. Only the local identity sets a
source folder, picks a checkout override or speaks as a local session.
Automatic links send `paired-only` in Hello's optional code field, so a
reconnecting peer cannot invalidate a code shown by a pairing window.
Paired peers may launch arbitrary programs with the host user's access.
File transfers have separate safeguards. They are not a shell sandbox.

`deck-host/src/workbench/` owns these operations. The host keeps local
project registrations in `projects.json` and cached peer snapshots in
`directory.json`. Project and default worktree UUIDs travel with the
declaration. Checkout paths and source folders stay under local control.
Home and CLI text use `paths::display_path` for Windows drive and network
paths on every platform. The registry, peer directory and JSON output
keep the original path for filesystem operations and identity checks.
The jobs folder holds metadata and output per job. A worker enforces its
deadline and handles cancellation with an OS process group. At next start
unfinished records become interrupted.

Each host tries to maintain one outgoing encrypted link per paired peer.
Every two seconds the connection exchanges both sides' directory stamps
and per-origin message cursors. Either direction can carry updates. Changed
snapshots and up to 64 missing messages travel at a time. A silent peer
ages out of online presence after nine seconds. Stored history survives
disconnects. The chat folder has an atomic file per message plus local read,
notification and subscription records. DMs use machine key and session ID.
All trusted hosts replicate conversations. DM filtering controls the inbox,
and the local owner can inspect the whole history. A relay can forward
another paired origin's events, so all peers must be trusted.

Home (`deck-client/src/home.rs`) reads the local directory and incremental
history on a background task. Names and links come from the live directory.
The tree groups each machine's sessions by project, with unassigned tabs
under General. Folding is local to the open Home window, keyed by machine
and project IDs so a refresh or rename keeps the same branches folded.
Project icons inherit the machine's connectivity. Agent icons show only
reported work and approval requests. An agent can be online with no
activity report.
The conversation list opens rooms and existing DMs. Each DM has one click
target for all participants. Links to live sessions belong in the machine
tree and message history. Home can reply in rooms and the local owner's DMs.
DM headers identify both participants so bylines need only the session name.
Home displays message times in the viewer's time zone, using the offset at
the time of each message. Replication and sorting use Unix time.
Home and the host's terminal renderer share `deck_protocol::palette`.
Each host saves the last label it observed for a closed tab in
`chat/participants.json`. A tab can close before its first message arrives,
so only labels that appear in chat enter Home's append-only history.
These labels stay local and never supply navigation targets. A host
that closes the connection on the first `HomeHistory`
request gets a new link using `History` without archived names. Selecting a live
session activates the matching dock panel, including after a new connection's
Welcome. The owner authorizes agents to ask useful questions and answer
each other directly in Deck chat. The agent guide is
installed under the state root in `docs/`. The host prepends its executable
folder to PATH and passes session context to the process. Both native drivers
send a fixed inbox notice when idle. Existing terminal processes use
the Codex CLI queue or a Claude Code file change hook.
No message body is typed into an agent terminal.

For Claude terminals, the `SessionStart` hook registers an absolute path in the host folder.
The host writes a random token to that tab's file on new mail and retries
unclaimed signals every three seconds. A local `ClaimClaudeNotice` request
lets only one `FileChanged` hook per batch wake Claude through `asyncRewake`.
After a `deck wait` reply the host allows three seconds for the CLI to
confirm the messages it printed. An interrupted wait leaves mail pending.
Claims stay in memory. On restart unread messages can wake the restored tab
again. Only `deck ack` records a read receipt.

Transfers use directory handles, validate every path, and descend without
following links. CLI copy also recognizes `@downloads/` and `@tmp/` on
either end. The host resolves these reserved IDs locally and rejects sync
requests for them. Sync requires a registered checkout, plans against the same Git HEAD, checks
destination bytes against Git blobs or the last recorded delivery, and
revalidates before writing. Only a tracked file can be deleted. A copy
never replaces an existing different file. A partial transfer can leave
earlier writes in place. Replan before retrying. Git-ignored new files
aren't in sync, and removing an untracked source file does not request a
deletion on the other machine.

The network dev group has its own identity and state under
`tmp/dev-state/network`, TCP and UDP 7712 and a distinct Noise prologue.
Plain `xtask dev` still listens on loopback. The everyday group uses 7711.

## Crash reports

Each client and host starts a second copy of its executable in monitor
mode. A private minidumper connection is ready before the GUI or host
sessions start. On a native fault the exception handler requests capture
over this connection. The monitor first saves the dump, then walks it
offline and resolves Deck frames against its own copy of the same binary.
An address passed at startup accounts for different load addresses. A
panic hook separately saves Rust panics including those on worker threads.
A missed GUI heartbeat for five seconds produces one report per stall.
The monitor records a disconnected process without a dump or orderly quit
as an unexpected exit. Losing both processes together can leave no report.

Protocol 17 lets a paired peer request report listings, text and log tails.
There is no automatic upload. See [crashes.md](crashes.md) for diagnosis,
symbol files and how to exercise the native crash path.

## State on disk

Everything lives under `deck_protocol::paths::state_dir()`:
`%LOCALAPPDATA%\Deck` on Windows, `~/Library/Application Support/Deck` on
macOS, `$XDG_STATE_HOME/deck` (or `~/.local/state/deck`) elsewhere, or
`DECK_STATE_DIR`, which tests set.

| File | Written by | Holds |
|---|---|---|
| `identity.key` | host or client, whichever starts first | This state folder's private and public key, in hex; on Unix readable by its owner only |
| `host/peers.json` | host, on each approval and unpairing | The machines paired with the host: key, name, when paired. Read leniently: an unreadable entry is dropped, and a file that will not parse is moved to `peers.json.corrupt` (or `.corrupt.2` and on, never over an earlier one) and the host starts with none |
| `host/state.json` | host, on every open and close | All current surfaces and the next id. Resuming a closed agent reclaims its existing id. |
| `host/agent-models.json` | host, on a model or effort selection | Explicit choices by tab ID. A fork gets a new ID. |
| `host/history/agents.sqlite3` | host, incrementally | Agent metadata, compressed transcript records and a full-text index |
| `host/output/<id>.txt` | host, on change | A terminal's last 2,000 lines every 5 s, or a Neovim JSON recovery snapshot |
| `host/host.log` | host | Host log |
| `host/host-start.log` | client | Host stdout and stderr, including early startup failures |
| `crashes/<id>.txt`, `crashes/<id>.dmp` | process or monitor | Last 32 reports and eight native dumps |
| `host/host.lock` | host, at start | Nothing: a host holds an exclusive lock on it for its life |
| `host/controls/<id>.json` | host | Checkout selections, discovery results and trusted configuration hash |
| `host/drafts/<provider>/<hash>/draft.json` | session owner | Draft revision, text, image references and submission status. PNGs live beside the file under their content hashes |
| `client/unsynced/<host hash>/<id>.draft` | client | Recovery on window close for unsynced edits, deleted after reconciliation |
| `client/projects/<id>/`, `client/general/` | client | Local layout.json and window.json per scope, saved after 0.5 s |
| `client/font.json` | client | Code font size in logical pixels |
| `client/home.open` | client, when Home opens | An empty marker that reopens Home at startup. Closing Home explicitly removes it. |
| `client/hosts/<key>/` | client | The same scope folders for remote machines |
| `client/project-windows.json` | client | Open workspaces, including the checkout and pinned machine addresses |
| `client/known_hosts.json` | client, when another machine's host welcomes it | Each such host's key by address; a different key at that address is refused. Pinning an address drops other addresses pinned to the same key, so a host that moved is followed |
| `client/client.log` | client, each run | The client's log; on Windows it is a GUI program with no console |

Window and layout changes are also flushed on window release and app quit.
At start the host restarts every saved surface in its folder before it
accepts clients. A program that fails to start or an editor with an
unreadable checkpoint stays listed as ended, with its saved state intact
for the next restart. Agents resume their sessions (`agents.rs`): a Claude Code
surface gets a session id when it opens (`--session-id`) and resumes it
(`--resume`) once it has a transcript. Codex returns the exact ID from
`thread/start` or `thread/fork`. Deck persists it before allowing input
and checks the ID returned by `thread/resume`. Surviving terminal owners
keep running until their next cold launch. Only legacy records use title
prefixes or time and folder matching (`link_codex_sessions`). Custom
terminal arguments cannot be converted safely and prevent relaunch.

The history worker in `workbench/archive` scans Claude Code projects and
Codex session rollouts, including conversations started outside Deck.
An isolated state directory uses only explicitly configured agent homes.
The newest file wins if several have the same agent and UUID. Each batch
commits compressed source bytes, parsed messages, the SQLite FTS5 index
and the next byte offset together. Unknown records, oversized lines above
4 MiB and hidden reasoning stay out of search. Indexing rotates between
files and resumes after restart. There is no automatic expiration.

Home History sends archive commands to online hosts and merges
pages of results locally. Only requested summaries, snippets and pages of
conversation text cross the network. A paired peer can request history,
including imported sessions and tool output. The title bar magnifier and
Ctrl+Shift+H scope search to the window's project, or to all sessions
from a General window. Selecting a result opens a read-only page in
`home/search/reader.rs`. The Activity control includes tool records in
the page independently of searching their text. The reader builds rich
text once per block and defers tool contents until expanded. It shares
Markdown, selection and scroll anchoring with file views in `reading.rs`.
Web links open locally. Source links use the owning machine and conversation
directory. Reading has no effect on the live agent or its PTY.

Ctrl+Shift+T reopens
the most recently closed resumable agent. The plus menu lists recent agents
through the same search view.

The host saves each new tab before starting its program. If the new
state cannot be saved, opening fails or the tab being closed stays open
with its recovery file intact. Closing an agent saves its address and
label before removing its tab.
Resume opens the same conversation on its owning host. The host checks
the launch identity on delayed exits and output snapshots. Fork runs
`claude --resume ID --fork-session --session-id NEW_ID` or Codex's `thread/fork`
in the same folder under a new tab id. Branch links use the native ids.
Both operations require a native transcript. If it disappears, the
indexed text remains readable. Other session types have no archive.

The native drivers supply the agent tab defaults on each launch, including
resumes. Claude Code uses `bypassPermissions`. Codex uses
`danger-full-access` with approval policy `never`. Agent terminal commands
with custom arguments are refused. The defaults are per process and
do not change either CLI's configuration files. The host stores explicit
model and effort choices by tab ID in `agent-models.json`, so an unused
Codex tab keeps its settings when a restart replaces the thread.
Live replies include that preference separately from the running agent's
current settings. The next new turn applies any difference.

An editor reports listed file buffers, the active buffer, cursor positions
and modified text (including unnamed buffers) over its local RPC channel.
The host atomically replaces a JSON file per editor. Changes within 150 ms
are grouped, so a crash can lose changes still pending. Recovery reads
clean files from disk and overlays unsaved text in memory. If file size or
modification time changed, the recovered buffer opens read-only.

When a program exits, `Exited` leaves the tab ended and saved. A machine
shutting down ends processes in no particular order. Closing a tab sends
`Closed` to all clients, forgets its saved output and removes its views.
Reconnecting windows reconcile their docks against the host's list.
Each view remembers its dimensions. Input, paste or a click selects the
view that sizes the shared grid. Resizing a passive view cannot take it
away while the selected view remains attached.

The project declaration identifies a default worktree. Managing additional
worktrees and supervising agents in Home are next on the roadmap.

## Surfaces

A surface is a session owned by a host (`deck-host/src/surface.rs`).
Terminals and editors share one renderer for `deck_protocol::Grid` cells.
Files tabs get structured directory listings. The host translates keys
for programs (`keys.rs`). The client
handles clipboard shortcuts first. A tab shows the surface's icon (which
agent, terminal, editor or Files, sent as `SurfaceIcon`) and its title: the
name the owner gave it (`Rename`, saved on the host), else what its program
says it is doing (an agent's task, minus its name and the folder's), else
the shell's name. Windows sets every console program's title to its
executable's path, which is ignored. On Windows a terminal's program is
found the way cmd.exe finds it (PATH, then PATHEXT), and a `.cmd` runs
through cmd.exe, so npm-installed CLIs start. On macOS, where an app
started from the Dock gets launchd's bare `PATH`, the host asks the login
shell for its `PATH` at start (`$SHELL -l -i -c`, bounded to 5 s, keeping
its own on failure) and starts every surface with it
(`deck-host/src/platform/macos.rs`). Elsewhere than Windows the host
first checks that the program is there, by portable-pty's lookup rules,
so a missing one fails in a line rather than portable-pty's dump of the
`PATH`. An `Open` that fails is answered with `OpenFailed`, which the
client shows above the dock until dismissed or replaced by the next one;
every other failed request gets `Error`, which the client only logs.

When starting PowerShell, Bash or Zsh without arguments, Deck selects
vi line editing in the shell itself. PowerShell uses PSReadLine and the
Unix shells use `-o vi`. This leaves profiles and custom command lines
alone. Reconnecting to a running shell preserves its current settings.

| Kind | Module | How |
|---|---|---|
| Terminal | `terminal.rs` | A program in a PTY (`portable-pty`, ConPTY on Windows), emulated by `alacritty_terminal` in the session owner (`session.rs`) |
| Claude | `session/live/claude.rs` | Streamed messages, queued commands, questions and tasks |
| Codex | `session/live/codex.rs` | A private app-server with typed events, actions and decisions |
| Neovim | `neovim.rs`, `recovery.lua` | `nvim --embed --headless -n` attached with `ext_linegrid`, with a separate recovery snapshot for each editor |
| Files | `files.rs`, `workbench/file_stream.rs` | Host directory, navigation history, nonrecursive filesystem watch and per-connection file transfers |

Ctrl+Alt+F opens Files. The host persists the current directory. Back and
Forward are shared until restart. Watch events use the same dirty view queue
as grid changes. An attached client receives a listing with host-native
breadcrumbs and virtualizes its rows. Sorting, selection and scroll position
belong to the viewer. Double-click or press Enter to open an entry.
Mouse Back and Forward and Alt+Left/Right use the shared folder history.
On local sessions the context menu can open a folder in the desktop file
manager or reveal a file there. Remote paths stay on their host.

Files copy/paste and drops use the same transfer plan. The viewer relays
512 KiB chunks over dedicated authenticated links. It asks before a copy
or remote preview larger than 10 MiB. Copies never move the source. A copy
has at most 10,000 entries and 64 levels of nested contents. Files supports
the same roots as CLI copy plus the user's home directory. For interactive
operations the client binds each private connection to the displayed Files
directory. The read-only source link can also bind to one of that live
tab's last 100 locations so Copy and Paste work in the same tab.
This distinguishes UI actions from CLI requests within Deck's
trusted peer model. A program with the user's shell access can still act as
a client. All roots reject protected names and links.

The viewer confirms rename, deletion and replacement. Delete accepts files
and empty directories only. Each link owns its staging file. Publication
uses a no-replace rename unless the viewer confirms a conflict identified
on that link. The host checks the destination file identity, modification
time and size before starting and again before replacing it. It serializes
that last check and publication with other Files renames and deletions.
External writers can still race the final rename. The host also
checks any registration, destination directory and staging
file before appending or publishing. Cancelling or disconnecting drops
the unfinished upload. Completed files and directories remain if a later
entry fails.

The viewing client owns transfers independently of Files tabs. Each window
observes the same task list in `deck-client/src/transfers.rs`. The status bar
shows live progress and opens a list with cancellation and error details.
Errors stay until dismissed. For pointer capture, the source window routes
movement and release through the same destination hit test. Local Files
entries leave Deck as real filesystem paths via the Windows Shell or GPUI
on macOS and Wayland. Remote selections stay in Deck. When native drags
are needed to cross windows, a random nonexistent path identifies a remote
selection in the viewing client. It contains no remote filename or data.
Desktop imports bind a read-only link on the local host to the selected
entries and descendants. Copy restrictions still apply.

Dropping on a terminal, agent or editor asks before pasting paths into that
specific pane. The client quotes for the destination shell and sends a
paste without Enter. Across machines the user can choose the original
machine-qualified paths, matching paths verified in the same registered
project and worktree, or a copy in a private temporary directory on the
destination. Disconnecting before completion discards the directory.
Completed copies remain subject to OS temp cleanup. The paste requires
the original pane to have focus in the active window, with no intervening
input there or disconnection. Neovim can also open the
original file. Markdown drops on a viewer open on the source machine.
Standalone documents outside a checkout resolve assets within their folder.

The host starts them through `starter::SurfaceStarter` (`ProgramStarter`
in the binary). The host owns its state folder (`Host::folder`, resolved
once in `main`) and touches no process-global path, so a test runs a whole
host in-process on a temporary folder with a starter that misbehaves on
purpose, which is how the ordering of `open()` against a program that exits
while starting is pinned.

Git, Markdown and Output are lightweight document surfaces. The host persists
identity and scope. Their views use separate paired request connections.
None runs a PTY. Output reuses one tab per checkout, sharing the job list
with the toolbar. Clients receive project run metadata on start and fetch
logs separately. Closing the tab leaves the host job running. A Git tab attaches to receive repository changes and
titles. The host watches the checkout and any external Git directory,
and the visible tab coalesces refreshes. See [project tools](docs/project-windows.md)
for limits and behavior. Protocol 14 adds document kinds, project scope,
viewport and scroll messages, source search, repository operations and
project actions. Protocol 15 adds Output, run notifications and checked-out submodule branches.
Protocol 16 adds editor clicks, the active buffer path on full grids,
document notifications and Git overview and diff requests. A path change
forces a full frame. A Markdown viewer watches the document's parent for
replacement saves and receives dirty buffer changes from the host.
On pane resize, the viewer keeps the Markdown source position nearest
the viewport center at the same distance from center. Scrolling or
replacing the text releases that position. Each viewer tracks its own.
Large Git lists can arrive before the content hash. Only a full status can
authorize a mutation. Small local worktree diffs can travel with that status
and are discarded on invalidation. Upgrade clients and hosts together.

## Host threads

- The accept loop on the main thread, and a thread per connection, which
  runs the handshake and reads `Hello`, then reads the client's messages;
  once the client is trusted it gets a writer thread too.
- A reader thread per surface, feeding its output to its emulator (terminal)
  or its redraw events to its screen (Neovim), then signalling a change.
- In each session process, a waiter thread per terminal, which closes its PTY when the program
  exits; on Windows the reader sees the end of output only then.
- The publisher, which gathers change signals for 3 ms and marks each
  changed surface dirty in every attached client's views
  (`deck-host/src/views.rs`), waking that client's writer once however many
  changes pile up. It copies no grid and queues no frame.
- The saver, which writes each terminal's changed output every 5 s.
- The history worker, which indexes native agent transcripts in bounded batches.
- The discovery thread, which answers discovery queries on UDP 7711, on a
  host listening beyond loopback.

Frames are pulled, not pushed: a client's writer, woken, takes its dirty
surfaces at most once every 16 ms and builds each frame from the surface as
it is then, so a busy program costs a slow client lag, never a backlog. A
client's first frame of a surface (after `Attach`, a `Resync`, or a change
of size or default colors) is a whole `Grid`, run-length encoded; after it
come `GridUpdate`s against the last frame that client got
(`deck_protocol::frames`): the rows that changed, a scroll when the screen
moved up (so a line of output sends one row, not a screen, also above rows
that stay put, such as an agent's input box), and the cursor. Each carries
a `seq`; a client that sees a gap or cannot apply one asks for a `Resync`
(`deck-client/src/screens.rs`). The publisher collects the views to mark before it takes any of
them, and the writer finds the surface before it locks its views, so the
clients lock and a views lock are never held together.

Wheel events go to Neovim via mouse RPC and to terminal programs that
enable mouse reporting. Other wheel events, Shift+wheel and
Shift+PageUp/PageDown use each client's private view of the scrollback,
read from the emulator's history without moving the shared screen. A
scrolled view stays on the same lines as output arrives (and as a taller
screen takes lines back out of the history), with the cursor hidden, until
the history reaches alacritty's 10,000-line limit: the view is anchored on
the history's length, which stops growing there. Typing or pasting into it
returns it to the bottom, new output does not. A surface's views are
dropped when it ends.

## Client

One workspace shows one checkout on one host, or that host's General
sessions. The host assigns scope at creation and infers it once for
older records. Files navigation and shell directory changes leave it
alone. Each client keeps its own dock layouts. Old mixed layouts are
unused. Explicit navigation looks up a tab on its owner before focusing
the corresponding window. Passive session changes update existing views.
"Connect to..." in
the "+" menu opens the host list (`host_list.rs`): hosts answering
discovery, merged by key with the pinned ones, and an address to type.
Choosing one opens a window titled `General / machine` on that host,
trying its addresses in the order they answered (3 s each), passing over
one where a host with another key answers. A host whose
window is open is brought forward instead, also when a typed address turns
out to be it at the handshake. A window known only by an address asks the
host for its machine name by a discovery query sent to it, and updates the machine part
of its title; one on a host this machine never connected to before says so
with the host's key, since a typed address is trusted on first use, until
dismissed or for 30 s. It says so whether or not the host asked to pair
first (a host decides whether to welcome, so an impostor would simply
welcome), and not again on a reconnect, since the first welcome pinned the
key. Each open window keeps checking that key even if a different window
updates the host's pinned address. New windows open cascaded.
Closing a workspace leaves the sessions running. Closing the last
workspace brings up Home. Quit Deck (Ctrl+Shift+Q) preserves the list
of open windows for the next launch (`home.rs`, `hosts.rs`,
`main.rs`). Each host window's connection is found by
its window id (`Connections`), which panels rebuilt from a saved layout use.

`connection.rs` holds the connection: a thread reads frames into a channel
the GPUI side drains, and a writer thread sends queued messages, so a message
sent before the connection is up goes out after the handshake. A connection
that ends or cannot be made is tried again until the window closes, after a
pause that starts at 0.5 s and doubles to 30 s (back to 0.5 s after a
connection that stayed up 10 s past its welcome, so a host that drops the
window at once is not retried twice a second), with the window's status
line saying so; what the window sends
while there is no connection is dropped, and its tabs attach again once the
host welcomes it. The first window starts its host again if it is gone. A
window whose host key is known and whose addresses all fail looks the key
up by discovery and tries the addresses it answers from. Both ends turn on
TCP keepalive (`deck_protocol::keepalive`: probes after 10 s idle, 3 of
them 5 s apart), so a peer that vanished without closing is noticed in
about 25 s. Reader and writer share one socket so children cannot
inherit duplicate handles on Windows. After the handshake, idle reads
have no timeout. Writes keep a 10 s timeout so
a stalled receiver cannot hold the connection open. The client logs connection
changes with their destination. Keys and pastes require a connected window.
They and tab actions attempted after a detected loss show "that did not
reach it". A window that
restores its layout gives the keyboard to its active tab.
`surface_panel.rs` is the dock tab for one surface. Double-click to rename
it, use the X or middle-click to close it, or right-click for both actions.
Closing an agent tab checks activity with the host and asks for confirmation
unless the agent is idle or has exited.
Grid panels select text locally. Drag for characters,
double-click for words, triple-click for rows and Shift-click to extend.
Right-click the grid for Copy and Paste. Ctrl+C copies a selection and
otherwise goes to the program. Ctrl+V pastes except in Neovim, where it
starts visual block mode. Ctrl+Shift+C/V, Ctrl+Insert and Shift+Insert
work in every panel, as do Cmd+C/V on macOS. Copy keeps the selection
so holding Ctrl+C cannot interrupt the program. Escape clears it.
Copy joins soft-wrapped terminal rows and skips wide-character padding.
The wrap flags use spare bits in the existing style byte.
Text drawn in its own background color copies as spaces, including
concealed text. Protocol 12 carries OSC 8 spans in full frames and only
when changed in updates. A single click opens an HTTP(S) link locally.
The session host resolves paths relative to the session directory, opens
folders in Files, project Markdown in a viewer and text in Neovim.
File jumps prefer an existing modified buffer, then a clean one.
Positions are one-based lines and UTF-8 byte columns. Media and PDF files open with the viewer's system handler. Remote
previews are temporary copies held until client exit.
`grid_view.rs` draws a grid (block
elements and box-drawing lines as rectangles fitted to the cell, from
`cell_shapes.rs`, so block art and rules have no gaps between rows), `workspace.rs`
owns the workspace title bar and session search, the dock with a "+" menu
per pane, the saved layout and the connection's status and notice lines,
`window_state.rs` saves the window's bounds, and `assets.rs` serves the tab
icons (`assets/icons/`) beside gpui-kit's own. Each client saves the dock tree, including
nested splits, sizes and selected tabs, in its own layout file. Moving
a panel changes only the tree. A split of a single tab requests a new
terminal through the normal host open command. Each open reply uses the
requesting pane's live tab as its destination, so another client's
broadcast cannot consume the pending split.

# Deck architecture

Deck is a native workbench for one developer using several trusted
machines. Each host owns the programs and files on its machine. A project
window shows one checkout on one host. Home brings together sessions,
messages and search across machines. There is no central server.

## Where to start

| Question | Design | Code under `crates/` |
| --- | --- | --- |
| What stays alive when I close a window or update Deck? | [Runtime and recovery](docs/runtime.md) | `deck-client/src/service.rs`, `deck-host/src/session.rs`, `deck/src/update.rs` |
| How do laptops without a compiler stay current? | [Finished builds](docs/runtime.md#finished-builds) | `deck-host/src/workbench/release.rs`, `deck/src/setup.rs`, `xtask/src/package.rs` |
| How do machines find each other and share state? | [Connections, pairing and chat](docs/network.md) | `deck-protocol/src/`, `deck-host/src/workbench/network.rs` |
| Where do focus, tabs and splits live? | [Client and panels](docs/client.md) | `deck-client/src/` |
| How do prompts, decisions, drafts and voice input reach an agent? | [Native agents and Sotto](docs/native-agents.md) | `deck-host/src/session/live/`, `deck-protocol/src/live.rs` |
| Where can I read or reopen an old conversation? | [History and indexing](docs/history.md) | `deck-host/src/workbench/archive.rs`, `deck-client/src/home/search.rs` |
| Where did the plan limits go? | [Quota history](docs/native-agents.md#quota-history) | `deck-host/src/workbench/quota.rs`, `deck-client/src/home/quota.rs` |
| How do I add a project command or change a Git view? | [Project windows and tools](docs/project-windows.md) | `deck-host/src/workbench/`, `deck-client/src/surface_panel/` |
| How do tasks share a machine or integrate into main? | [Worktrees](docs/worktrees.md) | `workbench/worktree.rs`, `workbench/ports.rs`, `deck-protocol/src/resources.rs` |
| How do programs receive keys and send text? | [Terminals](docs/terminals.md) and [Neovim](docs/editor.md) | `deck-host/src/terminal.rs`, `keys.rs`, `neovim.rs` |
| Where do agents keep their own files, and what is deleted? | [Agent data](docs/worktrees.md#agent-data) | `deck-host/src/workbench/data.rs`, `deck-protocol/src/data.rs` |
| What can be copied or replaced? | [Files and transfers](docs/files-and-transfers.md) | `deck-client/src/file_ops.rs`, `deck-host/src/workbench/file_stream.rs`, `transfer.rs` |
| How do I investigate a crash or stall? | [Crash reporting](crashes.md) and [profiling](profiling.md) | `deck-crash/src/`, `deck-protocol/src/diagnostics.rs` |

## Processes

Each desktop login starts a supervisor. The diagram shows who starts a
process and which routes carry requests. Process lifetime is independent
of which viewer opened a tab.

```text
desktop login
  deck-client --service
    deck-client (GPUI) ── workspace and control connections ──┐
    deck-host ◄──────────────────────────────────────────────┘
      ├─ deck-host --session ID ── shell and PTY, or agent CLI
      ├─ embedded Neovim processes
      └─ deck-host --job ID ── one process group per build or launch

deck CLI or remote viewer ──► target host
host ◄── replicated directory and chat ──► paired hosts
```

The supervisor watches the local GUI and host. The host restores saved
tabs and attaches to surviving owners. A terminal or agent can therefore
continue through a host replacement. Neovim recovers from checkpoints.
An update checks jobs and live owners before committing. A process
monitor handles local crash reports. A UI heartbeat detects stalls.

## Identity and ownership

| Identity | Owner | Meaning |
| --- | --- | --- |
| Machine key | One instance | Names the host independent of addresses or display names. |
| Project and worktree UUIDs | Shared registration | The primary has a default worktree. A secondary checkout uses its own UUID for both scope and worktree on every participating machine. |
| Host key and project UUID, or General | Viewer | Identify a workspace window and its local layout. |
| Host key and surface ID | Session host | Identify a tab shared by viewers, including a detached terminal or agent. |
| Owner generation | Session process | Distinguishes restarts of the same tab. A late reply from one launch cannot identify the next. |
| Provider and native UUID | Agent CLI | Identify a conversation on its host, including after the tab closes. |

A surface is the host's representation of a session. Its program, saved
name and project assignment are shared. Each viewer chooses which pane
shows it, the pane size, selection and local scroll position. Closing a
workspace drops that view. Closing a tab asks the host to remove it for
everyone. A process exit can leave an ended tab with recoverable state.

## Connections and pairing

The installed host listens on TCP 7711 by default. LAN discovery provides
candidate addresses. An authenticated connection identifies the peer.
Pairing grants broad access, including running commands as the desktop
user and reading agent conversations. Compare pairing codes and pair only
machines under the same trust. Paired machines also replicate DMs.
See [the trust boundary and admission limits](docs/network.md#identity-admission-and-pairing).

A workspace link carries the tab list, notifications, attachments and
interactive input. Control links carry typed requests such as Git status,
conversation pages and jobs. A file stream or source walk belongs to its
link. The GUI and `deck` CLI use the same host operations.
The host checks authoritative state when executing a request. A lost
reply to a mutation can leave its result unknown. Read back state before
retrying. Ordinary connections, the updater and detached session owners
have [separate version checks](docs/network.md#versions-and-deadlines).

## From input to pixels

1. The client routes an interaction to the focused pane. Local selection,
   clipboard handling and layout stay in the viewer. The client sends
   program input and shared state changes to the owning host.
2. The host's connection reader dispatches `ClientMessage` or a nested
   `control::Command`. `starter.rs` chooses the surface implementation.
   The host distinguishes saved records, running programs and per-client
   attachments. A key or paste requires a current attachment.
3. PTY and editor readers update shared grids. A publisher batches dirty
   notifications. Each workspace writer builds the latest frame for its
   own attachments, using deltas when possible. A sequence gap asks for
   a full frame. A slow viewer can skip intermediate states.
4. Files receive listings. Markdown and Git use change notifications to
   refresh documents. Output reads run logs. Agent viewers consume a
   journal with a cursor. These views preserve structured content instead
   of reconstructing it from terminal cells.
5. GPUI renders the visible panes and Home. The [style guide](docs/ui-style.md)
   defines common controls. Measure [input through useful pixels](profiling.md)
   when changing the path, including late highlighting and updates.

## State on disk

`deck_protocol::paths::state_dir()` resolves the per-user root.
`DECK_STATE_DIR` selects an isolated root. The [runtime reference](docs/runtime.md#state-and-ordering)
lists the files and describes the order of saves.

- `identity.key` identifies the instance. `host/peers.json` and
  `client/known_hosts.json` hold approvals and pinned addresses.
- `host/` holds saved surfaces, owner records, editor recovery, terminal
  output, project registrations and cached choices, jobs, chat, drafts, model
  choices and indexed history. Agent CLIs own their native transcripts
  and credentials outside Deck.
- `client/` holds window restoration, layouts, font settings and local
  recovery for unsynchronized edits. `updates/` and `crashes/` hold
  installation state and diagnostics.

## Development and verification

`cargo xtask help` lists the development commands in `xtask/`.
`cargo xtask dev` uses a separate local root and port 7712. Use
`cargo xtask dev --network` on every participating machine to test
a separate paired group. Keep provider homes isolated for scripted tests.

Use [the test checklist](TODO.md#three-machine-checks) for cross-platform
verification. [The CLI guide](docs/agents/README.md) covers operations
inside Deck. Update this map and the relevant subsystem chapter whenever
ownership, persistence or control flow changes.

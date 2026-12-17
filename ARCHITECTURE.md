# Deck architecture

The map of the code as it is. What Deck is for, and why it is shaped this
way, is in [the design doc](https://claude.ai/artifact/XSsq1qv4Rs2WgLkzJYWhW5).
Update this file in the change that alters what it describes.

## Workspace

| Package | What it is |
|---|---|
| `deck-protocol` | The messages between client and host, the `Grid` type, and frame encoding |
| `deck-host` | The host binary: owns surfaces and serves them over TCP |
| `deck-client` | The GPUI client binary: shows one host's surfaces as dock tabs |
| `xtask` | The dev commands, run as `cargo xtask <command>` |

## Processes

Each machine runs one host (`deck-host [address]`, `127.0.0.1:7711` by
default). A client (`deck-client [address]`) is a window attached to a host.
The host owns every surface; a client draws grids and sends keys, pastes,
resizes and requests. Surfaces outlive clients: a client that restarts gets
the host's surface list in `Welcome` and reattaches. A client that finds no
host on a loopback address starts `deck-host` from beside itself, detached,
logging to the host's state folder.

## Instances

The everyday Deck runs from `bin/` in the state folder, where `cargo xtask
install` puts a release build, moving a running executable aside rather
than overwriting it. A dev instance (`cargo xtask dev`) runs from
`target/debug` with `DECK_STATE_DIR=tmp/dev-state`, address
`127.0.0.1:7712` and `DECK_INSTANCE=dev`, which titles its window "Deck
(dev)". Host and client record their process ids (`host/host.pid`,
`client/client.pid`), which is how `xtask` stops an instance; it checks
the id still belongs to that program first. On Linux the dev client runs
on a private Xvfb display (`:7712`, its id in `tmp/dev-state/xvfb.pid`)
with Mesa's software Vulkan driver, so `xtask`'s screenshot, click and type
can reach it with XTest without touching the owner's desktop
(`xtask/src/x11.rs`); its host and terminals inherit that display.

## State on disk

Everything lives under `deck_protocol::paths::state_dir()`:
`%LOCALAPPDATA%\Deck` on Windows, `~/Library/Application Support/Deck` on
macOS, `$XDG_STATE_HOME/deck` (or `~/.local/state/deck`) elsewhere, or
`DECK_STATE_DIR`, which tests set.

| File | Written by | Holds |
|---|---|---|
| `host/state.json` | host, on every open and close | Every surface not closed from a client, and the next surface id, never reused |
| `host/output/<id>.txt` | host, every 5 s when changed | A terminal's last 2,000 lines, replayed above its output after a restart |
| `host/host.log` | a host the client started | That host's log |
| `client/layout.json` | client, 0.5 s after the dock changes | The dock layout |
| `client/window.json` | client, 0.5 s after the window moves | The window's bounds and maximized state |
| `client/client.log` | client, each run | The client's log; on Windows it is a GUI program with no console |

At start the host restarts every saved surface in its folder before it
accepts clients. Agents resume their sessions (`agents.rs`): a Claude Code
surface gets a session id when it opens (`--session-id`) and resumes it
(`--resume`) once it has a transcript; a Codex surface's session is found in
Codex's session files, the first one started in its folder after it opened,
and resumed with `codex resume`. A surface whose program exits stays saved until a client closes
its tab, because a machine shutting down ends processes in no particular
order. Neovim restarts empty: its unsaved edits do not survive the host.

Not yet built from the design: several hosts per client, pairing, keys
pinned at pairing, worktrees, agent metadata, `Command`s and scripting.
Connections are plain TCP, so a host listens on loopback only.

## Surfaces

A surface is anything that draws a grid and takes keys
(`deck-host/src/surface.rs`). The host turns each kind into the same `deck_protocol::Grid` of
cells with resolved colors, so the client has one renderer for all of them,
and translates keys for the surface on the host (`keys.rs`), so the client
never needs to know what a tab is. A tab shows the surface's icon (which
agent, or a terminal or Neovim, sent as `SurfaceIcon`) and its title: the
name the owner gave it (`Rename`, saved on the host), else what its program
says it is doing (an agent's task, minus its name and the folder's), else
the shell's name. Windows sets every console program's title to its
executable's path, which is ignored. On Windows a terminal's program is
found the way cmd.exe finds it (PATH, then PATHEXT), and a `.cmd` runs
through cmd.exe, so npm-installed CLIs start.

| Kind | Module | How |
|---|---|---|
| Terminal | `terminal.rs` | A program in a PTY (`portable-pty`, ConPTY on Windows), emulated on the host by `alacritty_terminal` |
| Neovim | `neovim.rs` | `nvim --embed` attached as a UI with `ext_linegrid`; unsaved edits live in that process |

## Host threads

- The accept loop on the main thread, and a reader thread plus a writer
  thread per client.
- A reader thread per surface, feeding its output to its emulator (terminal)
  or its redraw events to its screen (Neovim), then signalling a change.
- A waiter thread per terminal, which closes its PTY when the program
  exits; on Windows the reader sees the end of output only then.
- The publisher, which gathers change signals for 3 ms, takes one grid per
  changed surface and sends it to every client attached to it.
- The saver, which writes each terminal's changed output every 5 s.

## Client

`connection.rs` holds the connection: a thread reads frames into a channel
the GPUI side drains, and a writer thread sends queued messages, so a message
sent before the connection is up goes out after the handshake.
`surface_panel.rs` is the dock tab for one surface, with renaming
(double-click or right-click), `grid_view.rs` draws a grid (block
elements and box-drawing lines as rectangles fitted to the cell, from
`cell_shapes.rs`, so block art and rules have no gaps between rows), `workspace.rs`
holds the dock, its "+" menu of surface kinds and the saved layout,
`window_state.rs` saves the window's bounds, and `assets.rs` serves the tab
icons (`assets/icons/`) beside gpui-kit's own. The layout lives on the client
for now; the design puts it on the host.

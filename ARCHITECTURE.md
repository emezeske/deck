# Deck architecture

The map of the code as it is. What Deck is for, and why it is shaped this
way, is in [the design doc](https://claude.ai/artifact/XSsq1qv4Rs2WgLkzJYWhW5).
Update this file in the change that alters what it describes.

## Workspace

| Package | What it is |
|---|---|
| `xtask` | The dev commands, run as `cargo xtask <command>` |

No product code exists yet. The first spike adds the host, the client and the
protocol between them.

## Processes

Each machine runs one host. A client is a window on any machine, attached to
one or more hosts over the LAN. The host owns every terminal, agent session,
Neovim instance and layout; a client draws what its hosts send and sends back
input and `Command`s.

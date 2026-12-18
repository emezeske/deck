# Deck

A native workbench for software development done mostly through AI agents:
agent sessions, terminals, diffs and files across several machines, in one
fast window.

**This is a bespoke personal project.** It is designed for exactly one
person's workflow and machines, and it changes whenever that workflow does.
It is not a product, and it is not meant for anyone else to use. You are
welcome to read or reuse the code under the MIT license, but please don't
open pull requests or issues: they won't be reviewed.

[AGENTS.md](AGENTS.md) describes how the repo works, and
[ARCHITECTURE.md](ARCHITECTURE.md) maps the code.

## Setting up a machine

1. Install Rust with [rustup](https://rustup.rs). The repo pins its toolchain
   in `rust-toolchain.toml`, and cargo installs that version on first use.
   Windows also needs the MSVC build tools; Linux needs GPUI's system
   libraries to build the client.
2. Install [Neovim](https://neovim.io) and put `nvim` on PATH (or point
   `DECK_NVIM` at it): Neovim tabs run it, and the tests open one.
3. Clone this repo, then from its root run `cargo xtask install-hooks`.
4. `cargo xtask install --restart` installs Deck, the CLI and agent docs.
   `cargo xtask help` lists the development commands.

## Working across machines

Open **Deck Home** from the + menu or press Ctrl+Alt+H. Connect each pair
in both directions, comparing the pairing code before approving. Only pair
machines you trust to run programs as your user and read all conversations.
The owner can inspect session DMs and write as the local owner.

In Home, choose Projects and save the source folder on each machine. Register
a project by name on one and list the other machines in the same form.
Each host uses its own source folder plus that name. A local path override
works for an existing checkout elsewhere. Choose **Clone missing checkouts**
only if you want to clone the given origin into the default locations.

### Split a window

Right-click a tab and choose **Split right** or **Split down**. The shortcuts
are **Ctrl+Alt+Right** and **Ctrl+Alt+Down**. The tab moves into the new pane.
If it is the last tab in its pane, the new pane opens a terminal instead.

Split any pane again, drag the dividers to resize, or drag tabs between
panes. Each **+** opens a tab in its own pane. Closing the last tab removes
that pane. Each client remembers its arrangement for the project.

### Work from a terminal

The [agent guide](docs/agents/README.md) covers the same workflow from a
Deck terminal. Start with `deck status` and `deck sessions`. For example,
from the registered Deck checkout on Windows,

```sh
deck sync mac --dry-run
deck sync mac
deck run mac -- cargo xtask test --all
deck send "#deck/main" "Mac tests finished"
```

Codex opens a [native conversation](docs/native-agents.md). Deck sends
an inbox notice when the conversation is idle. Deck starts
Claude Code tabs with a file watcher that wakes the session on new mail.
Open a Claude Code tab directly in Deck. No channel setup is required.
A notice asks the agent to check its inbox. It does not deliver the message
as an instruction or interact with the keyboard.

Use `cargo xtask dev --network` on each machine to exercise a separate
development network. Pair those instances with each other. Run
`cargo xtask dev --stop` before replacing a running debug executable on
Windows. The everyday group can stay open throughout.

## License

MIT; see [LICENSE](LICENSE).

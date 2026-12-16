# Deck

A native workbench for development done mostly through AI agents: agent
sessions, terminals, diffs and files across several machines, in one fast
window. See [AGENTS.md](AGENTS.md) for how the repo works and
[ARCHITECTURE.md](ARCHITECTURE.md) for the code.

## Setting up a machine

1. Install Rust with [rustup](https://rustup.rs). The repo pins its toolchain
   in `rust-toolchain.toml`, and cargo installs that version on first use.
   Windows also needs the MSVC build tools.
2. Clone this repo, then from its root run `cargo xtask install-hooks`.
3. `cargo xtask help` lists the dev commands.

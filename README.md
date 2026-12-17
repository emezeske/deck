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
4. `cargo xtask help` lists the dev commands. `cargo run -p deck-client`
   starts Deck, and the client starts its host.

## License

MIT; see [LICENSE](LICENSE).

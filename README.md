# Deck

A native workbench for working with agents, terminals, editors and files
across machines. Home connects the machines. Each project window belongs
to one checkout. See the [architecture map](ARCHITECTURE.md) for how the
parts fit together.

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
   libraries to build the client and, on a desktop, systemd 254 or later.
2. Install [Neovim](https://neovim.io) and put `nvim` on PATH (or point
   `DECK_NVIM` at it): Neovim tabs run it, and the tests open one.
3. Clone this repo, then from its root run `cargo xtask install-hooks`.
4. `cargo xtask install --restart` installs Deck, the CLI and agent docs.
   `cargo xtask help` lists the development commands.

### Laptops without a compiler

A slower Windows or Mac machine can run finished builds that the main
machines make and send. To set some up from a USB drive:

1. On a machine of each kind, commit and run
   `cargo xtask package NEW_FOLDER --target TRIPLE`. Windows builds
   `x86_64-pc-windows-msvc`. A Mac builds `x86_64-apple-darwin` and
   `aarch64-apple-darwin` for macOS 12 or later.
2. On a machine paired with the others, run
   `cargo xtask installer DRIVE PACKAGE...`. It adds two launchers and a
   `Deck` folder, and leaves the rest of the drive alone.
3. On the laptop, open **Install Deck** for its system and accept the
   permission prompt. It copies Deck, starts it at login, keeps the laptop
   awake while plugged in and shows a pairing code for each main machine.
   On Windows it also allows Deck through the firewall for the local
   network and excludes Deck's program folders from Defender.
4. On each main machine, compare the key and code in `deck-host pairing`
   with the laptop's window, then run `deck-host approve CODE`.
5. The first time, create an empty `testbench` folder in each main machine's
   source directory and run `deck register testbench` there. `deck copy`
   needs the project on both sides.

A new laptop can pair only if the drive's Deck speaks the main machines'
protocol. If the window says that a host speaks another protocol, make the
packages and the installer again.

Agents can then run jobs there with
`deck run LAPTOP --project testbench -- PROGRAM`. While Deck runs and the
laptop is plugged in, its screen stays on so that it does not lock, and
dims when idle. [Screen](docs/runtime.md#screen) covers the setting. A Mac
still sleeps when its lid closes. [Finished builds](docs/runtime.md#finished-builds) covers
updates.

### macOS signing

For stable Local Network permissions across builds, put the name of an
Apple Development signing identity on one line in
`~/Library/Application Support/Deck/macos-signing-identity`. Use
`Apple Development:` when there is only one matching identity. The key
stays in the login keychain. With no file, Deck signs ad hoc. With a file,
both installation and updates require successful development signing.

Run `cargo xtask install` once from a desktop terminal so macOS can request
Keychain access and the installer can register the login agent. An in-app
update replaces the bundle and leaves the login registration alone.
The Mac installer requires the default Deck state folder because every
instance shares the same application path.
Allow Deck in **System Settings → Privacy & Security → Local Network**.
The login service lives at
`~/Library/Application Support/Deck/Deck Supervisor.app`. If macOS asks
for desktop automation permissions, select that app for Accessibility
and Screen Recording. Use Command-Shift-G in the file picker to enter
the path. Updates leave the signed supervisor in place.
For the first install with this supervisor, log out and back in after
installation. A regular Deck restart keeps the existing supervisor.
To change signing identities, shut down Deck, move the supervisor bundle
aside and run `cargo xtask install` before logging in again.

## Working across machines

Open **home** with the house button in the title bar or press Ctrl+Alt+H.
Connect each pair in both directions, comparing the pairing code before
approving. Only pair
machines you trust to run programs as your user and read all conversations.
The Captain can inspect session DMs and send messages from each machine.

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
that pane. **Ctrl+Tab** and **Ctrl+Shift+Tab** cycle through the tabs of
the focused pane. Each client remembers its arrangement for the project.

If a pane has more tabs than fit, turn the wheel over them to scroll, or
click the menu button beside **+** to list them all. Type to filter the list.
The arrow keys and Enter choose a tab. The button's badge means a tab out of
view needs you, failed or finished.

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

Codex and Claude Code open [native conversations](docs/native-agents.md).
When a conversation is idle, Deck asks the agent to check its inbox.
The notice contains no message content and leaves the keyboard alone.
No channel setup is required.

Use `cargo xtask dev --network` on each machine to exercise a separate
development network. Pair those instances with each other. Run
`cargo xtask dev --stop` before replacing a running debug executable on
Windows. The everyday group can stay open throughout.

## Build cache

`cargo build` and `cargo xtask dev` build the workspace. Using the same
package set lets Cargo reuse the UI libraries. Scoped tests, Clippy and
the UI harness can need different features and their own compiled copies.
Development and test builds keep file and line information throughout
the stack. For local variables and parameters in a debugger, use
`cargo build --config 'profile.dev.debug=2'`.

By default, `cargo xtask install` and `deck update` compile the release
programs for the local CPU. Build on each destination machine. Copying the
binaries to a different CPU can cause illegal instruction errors. Plain
`cargo build --release` keeps the standard target CPU. Cargo gives
`CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS` and target-specific rustflags
precedence over the installer's CPU setting.

Run `cargo xtask prune --dry-run` to list redundant cache directories and
`cargo xtask prune` to remove them. The first `dev`, `test`, `test-ui`, `fuzz`
or `lint` invocation after 24 hours also checks each profile. A busy
profile waits until the next invocation. No background service runs.

Pruning covers selected Deck and GPUI crates under this checkout's
`target/debug` and `target/release`. It keeps the newest compiled copy per
crate, target, profile and feature set, the newest incremental directory
per crate, and everything modified within 48 hours. A cache hit may leave
timestamps unchanged, so a later build can recompile an older variant.
Installed binaries, the updater's build cache and Cargo's downloads are
outside this directory.

## License

MIT; see [LICENSE](LICENSE). The built-in code font, IBM Plex Mono, is under
the [SIL Open Font License](crates/deck-client/assets/fonts/OFL.txt).

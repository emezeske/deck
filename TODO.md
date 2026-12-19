# Deck roadmap

## Next, in order

1. Design worktrees as the unit of work.
2. Design agent supervision in Home. Show current tasks, working and idle
   agents, completions, requests for attention and changes since the last
   visit. Jump directly to a question or result.

## Ideas on ice

These are outside the roadmap and need a design discussion before work starts.

- Luau scripting if real workflows outgrow the CLI.
- Native drag-out of remote files if apps can accept them on demand.
  Today, copy to a local Files tab first.
- Claude Code Channels if generally available custom channels can start
  and resume unattended without repeated approval.
- Embedded browser with native rendering and Wayland support on Linux.
- Sleep management. If revisited, consider delaying automatic sleep during
  work or remote use. Allow display sleep, respect manual sleep and release
  any request when work ends, fails or is canceled. Leave Wake-on-LAN out.

## Three-machine checks

Run the checks on GLADOS, mac.lan and wintermute. Keep the installed
instances paired. Use isolated test state, directed input and a private
display for Linux development. Leave unrelated Mac applications alone.

- Run `cargo xtask test --all`, `cargo xtask test-ui` and
  `cargo test -p deck-host --features test-support --test end_to_end`.
  Install Neovim and both agent CLIs. Provider tests use isolated homes
  and local responses. The UI harness sends events inside its own windows.
  macOS window capture separately needs Screen Recording permission.
- Run `cargo xtask fuzz 40000 64`. Inspect frame round trips, two clients
  against a tab model, forced restarts during unsaved edits and native
  layout restoration. Replay a failure using its printed
  `cargo xtask fuzz <seed> 1`. Include seed 2 on Linux for a crash during
  editor startup. Capture both endpoints for any handshake failure.
  Check for surviving test processes.
- Check each direction with `cargo xtask check-peer <ip:port> <fingerprint>`.
  For a shared test tab, append `receive unix <token>` on one peer and
  `send unix <token>` on the other. Use `windows` for a Windows host.
  Use a fresh alphanumeric token of 8 to 32 characters. Reverse the roles
  and check the original sessions and layouts remain.
- Exercise reconnect, owner continuity, delayed input and editor recovery
  in isolated instances. Compare traffic at idle and during output. See
  [network](docs/network.md) for deadlines and [profiling](profiling.md)
  for measurements.
- Follow [the release probe procedure](crashes.md) when changing crash
  reporting or release symbols.

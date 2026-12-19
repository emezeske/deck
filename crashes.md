# Diagnosing Deck crashes

Run `deck crashes --all-machines`. Copy the machine/id from the first column
into `deck crash show MACHINE/ID`. Use `deck crash stack MACHINE/ID` for
frames alone, or `deck crashes --machine mac` for a single machine.
If a name is ambiguous, the listing uses the peer's key instead.
Add `--json` for scripts. A partial listing reports unavailable peers and
returns a nonzero status. If the local host is down, run `deck crashes`,
`deck crash show ID` and `deck logs` locally without a connection.

## Which process failed?

The GUI and the main host each start a private monitor by launching the
same executable with `--crash-monitor`. Each waits up to five seconds for
a connection before it opens windows or restores tabs. A monitor startup
failure can leave a `Crash monitor failed` report under the monitor's own
PID. A running process logs the unexpected loss of its monitor.

The [supervisor, installer and detached session owners](docs/runtime.md)
have separate lifetimes. They do not start these monitors. For a failed
launch check `service/service.log` and `host/host-start.log`. For an
individual terminal or agent owner check `host/sessions/ID/session.log`.
For an installer check `updates/OPERATION/worker.log` and `status.json`
in the same directory. These files are local to the affected machine.

Read the time, machine, process, build, revision and instance before
matching the report to logs. `deck logs` shows the last 128 KiB of the
client log. Add `--host` for the host, `--machine NAME` for a peer and
`--previous` for the previous log. The client, host and service logs rotate
at startup and at 4 MiB. The launcher rotates `host-start.log` before
starting the host if it exceeds 1 MiB. Save relevant text before repeated
restarts.

- A Rust panic includes the thread and its stack. A worker panic can
  leave the rest of Deck running.
- A native crash may take a few seconds to finish stack analysis. Check
  the first Deck frame. Optimized code and stack exhaustion can leave
  only a function name or a module offset. Preserve the matching symbols
  before installing again if the stack needs further investigation.
- A report saying `Waiting for stack analysis` already has a dump. The
  monitor publishes it before walking the crashing thread. Try the text
  report again. A 30-second watchdog can end the monitor before stack
  analysis completes. A dump failure can leave a text diagnostic alone.
- An unexpected exit records a lost process. A forced kill or Windows
  fast-fail can bypass native capture. If both processes die together,
  consult the operating system's crash records.
- A UI heartbeat stall means the event loop missed five seconds. Look
  for recovery in the client log. Use [profiling.md](profiling.md) to
  sample a reproducible stall. A stall report has no fault stack. The
  watchdog reports once per stall and resets its timer if the watchdog
  thread itself pauses for more than three seconds.

## Storage and symbols

The [state folder](docs/runtime.md#starting-an-instance) holds the newest
32 text reports and eight native minidumps under `crashes/`. Each text
report is limited to 128 KiB. A native report and its dump share an ID.
Publishing a report also prunes incomplete `.partial` files older than
an hour. Dumps may
contain secrets from process memory. Leave them on the machine. Deck
does no automatic uploading. The diagnostics commands on paired
machines read bounded text only. Review panic messages and paths before
sharing any text outside the group.

`cargo xtask install --restart` replaces the installed build and its
symbols. Windows uses adjacent PDB files, macOS uses dSYM bundles and
Linux keeps line information in the executables. Report text survives
that replacement. Builds made directly with Cargo can say `unversioned`.
The monitor translates Deck addresses using a shared function's address
in each process. It resolves up to 128 frames on the requesting thread.
`compat/minidump-writer` exposes the workspace's 0.15 writer through the
0.13 package interface required by the monitor dependency.

## Validation

After changing crash capture or release symbols, run
`cargo run --release -p deck-crash --example probe` on Windows, macOS and
Linux in a checkout.
It deliberately faults disposable processes with temporary state.
It checks clean exit, main and worker panics, invalid access, a trap,
stack exhaustion, abort and a stalled heartbeat. On macOS it also checks
that a direct abort signal terminates the process after capture. An OS crash dialog
or system crash record for the probe can be expected.

`cargo xtask test-ui` and `cargo xtask fuzz SEED ROUNDS` keep crash
evidence under `tmp/ui-state/crashes`. Fuzz reports include the replay
command. To read those with the CLI, set `DECK_STATE_DIR` to the absolute
path of `tmp/ui-state` for that invocation. The network dev group has its
own reports under `tmp/dev-state/network/crashes`.

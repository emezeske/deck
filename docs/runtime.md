# Deck runtime

The host owns a machine's saved tabs. Each shell or native agent has its
own session process. A workspace can disappear, the GUI can restart and
the host can reload while those processes keep running.
See [connections and pairing](network.md) for the links between them,
[native agents](native-agents.md) for conversation recovery and
[crash reports](../crashes.md) for diagnostics.

## Starting an instance

All paths below are relative to `deck_protocol::paths::state_dir()`.
`DECK_STATE_DIR` overrides the per-user location.

| Platform | Default state folder | Login startup |
| --- | --- | --- |
| Windows | `%LOCALAPPDATA%\Deck` | User Run entry |
| macOS | `~/Library/Application Support/Deck` | LaunchAgent |
| Linux | `$XDG_STATE_HOME/deck` or `~/.local/state/deck` | XDG autostart |

On macOS the LaunchAgent starts Deck Supervisor.app in Deck's Application
Support folder. This signed background app uses the client's service entry
point. It runs the host and GUI from `~/Applications/Deck.app`. Opening
the public app also routes startup through the supervisor. Development
instances keep their own launch path.
It appends the installer's Cargo bin directory to the standard system
PATH so updates can find rustc without an interactive shell.
The app, host and CLI have stable signing identifiers. The installer and
update worker share the [Mac's signing setting](../README.md#macos-signing).
macOS resolves the responsible process's executable when checking child
requests for Accessibility and Screen Recording. Its file must remain
present for the lifetime of the supervisor. Only a full install provisions
the supervisor, and subsequent installs verify it in place. Activation,
rollback and pruning touch only the public bundle and agent docs.
Run `cargo xtask install` to refresh the login registration, then log out
and back in to load it on the next desktop login.

On Linux a supervisor can outlive a Wayland session. A socket left on
disk after logout may have no listener. Before launching windows or
starting an update, Deck probes the configured Wayland socket without
blocking. While it is unavailable the host keeps serving sessions. Sign
back in to the desktop before updating. A surviving supervisor retries
the display name from its own login. If the name changes, the supervisor
itself needs a restart in the new login. The updater still checks that
the new client has opened its windows.

The installed launcher runs `deck-client` as a supervisor. It recognizes
`--service` or an argument-free launch from the `bin` path in
`install.json`. A second launcher finds `host/service.lock` held, writes
`host/show` and exits. The managed GUI opens Home when it sees that file.
The supervisor starts the local host and a `--managed` client independently.
It checks the children every 200 ms and spaces repeated starts of a failing
child up to 32 seconds apart. The GUI holds `client/managed.lock` and
owns the tray. Losing a window, quitting the GUI and shutting down the
instance have different effects.

| Action | What survives |
| --- | --- |
| Close a workspace | Its sessions and saved layout. Closing the last workspace brings up Home. |
| Quit the GUI | All host state and running programs. A supervisor starts the GUI again. |
| Restart Deck | Detached owners keep their PTYs or agent sessions. The new host restores other tabs from disk. |
| Restart session | The tab ID remains. A fresh owner starts the shell or resumes the agent. Shell variables and foreground commands are lost. |
| Shut down Deck | The supervisor and managed processes stop. The next launch restores saved tabs. |
| Close a tab | The host removes its saved record and output. A resumable conversation keeps its history. An Output tab can close while its job runs. |

An unmanaged client can start a sibling `deck-host` on a refused local
loopback connection. A managed client waits for its supervisor. The
default local address is `127.0.0.1:7711`. The default host listens on
all IPv4 interfaces. Development instances have separate state and use
7712. See [the network boundaries](network.md#instances-and-discovery).

## Host and session lifetime

`deck-host/src/main.rs` takes the exclusive `host/host.lock` before
writing `host.pid`, starting crash reporting or restoring programs. It
allows an exiting process two seconds to release the lock. The PID files
are for diagnostics and tooling. Kernel locks decide ownership.
The host binds TCP before loading state, restores saved surfaces, starts
its workers and only then serves clients. A listening socket alone does
not establish that recovery has completed.

`starter.rs` selects the implementation of `Surface`.

| Kind | Owner and recovery |
| --- | --- |
| Terminal | A detached `deck-host --session ID` owns the PTY, waiter, reader and emulator. A cold launch can replay saved output. |
| Claude Code or Codex | A detached owner runs a private provider process. It retains the conversation journal and draft lock across a host reload. |
| Neovim | The main host embeds an editor. A cold launch reads its recovery checkpoint. |
| Files, Git, Markdown or Output | The main host retains the tab identity and scope. The viewer fetches listings, documents or run data separately. See [project tools](project-windows.md). |

For each detached owner, `host/sessions/ID/lock` protects the program.
The owner writes `owner.pid`, a fresh `generation` and a loopback `port`.
`running.json` holds that generation's session code and agent CLI version,
which decide whether [an update restarts it](native-agents.md#updating-the-clis-and-restarting-sessions).
`host/agent-restarts.json` keeps a pending request to update the CLIs and
restart sessions across a host reload.
The host connects to a surviving owner or starts one if the lock is free.
An owner accepts one host at a time and reads a launch only if it has no
program. A disconnected owner checks whether its tab still exists in
`host/state.json`. An explicit stop also ends it. The session link has
one outstanding call at a time. A failed write or a five-second reply
timeout closes it so a delayed answer cannot satisfy the next call.

The host's running map is distinct from the saved list. A failed
attachment leaves an ended tab. Shutdown and update checks refuse to
ignore a live owner missing from the running map. A native provider
starts asynchronously. If startup fails or the provider disconnects,
the owner can still serve diagnostics while `deck sessions` reports
`failed`. A startup failure leaves any saved thread ID intact and can
report failure without one. The host ignores activity
from a replaced proxy and restores saved activity only for the same
owner generation.

## State and ordering

`paths::write_atomically` writes a unique temporary file beside the
destination and publishes it by rename. Readers see a complete version
of that file. On Windows a reader can temporarily block replacement.
The writer reuses the completed file for up to five short retries.
[Editor checkpoints](editor.md#recovery) schedule their own retries.
Multiple files and external programs have separate lifetimes.

| State | Purpose |
| --- | --- |
| `host/state.json` | Saved surfaces, immutable tab IDs, project scope, launch metadata, custom titles and the next number |
| `host/output/ID.txt` | Up to 2,000 recent terminal lines or a JSON editor checkpoint |
| `host/sessions/ID/` | Owner lock, connection data, activity, launch metadata and `session.log` |
| `host/restart-ID.json` | A continuation for a specific agent conversation and its next launch |
| `host/history/agents.sqlite3`, `host/drafts/`, `host/agent-models.json` | Searchable history, recoverable drafts and per-tab model choices |
| `host/agent-data.json` | When [agent data](worktrees.md#agent-data) was last cleaned and since when each scratch item is there |
| `client/project-windows.json`, `client/home.open` | Workspaces and Home to reopen |
| `client/general/`, `client/projects/ID/`, `client/hosts/KEY/` | Layout and window state per scope, nested under a key for remote hosts |

The saved list rejects zero, repeated or out-of-range IDs. A new tab or
fork consumes a fresh number. Resume can reclaim the archived number of
the same conversation. A missing scope is inferred on restore. A directory
change in a shell or Files does not move the tab to another project.

Open, close, exit, restart and the snapshot for Welcome serialize on the
running map. An open saves the record before launch. A synchronous launch
failure removes the new record. Restore keeps a record even when the
program cannot start. An unreadable editor checkpoint blocks that editor's
restore so an empty buffer cannot overwrite it. Rename rolls back the
in-memory title on a failed save. Closing an agent records its address
in the archive first. A failed state write leaves the tab and output in
place. An exit leaves a saved tab, detaches its views and broadcasts
`Exited`. A close broadcasts `Closed`.

The saver checks for changed terminal output every five seconds. A
snapshot or exit from a replaced launch cannot affect its successor.
Editors publish separate checkpoints, grouping changes over 150 ms.
Both paths can lose pending changes on a crash. A full shutdown requests
changed output before stopping the programs.

## Restart and shutdown

`workbench/lifecycle.rs` checks the saved directory, agent identity and
transcript requirements before an explicit session restart. A marker
bound to an unsubmitted conversation can permit a fresh launch. Custom
agent terminal arguments prevent migration. When a continuation is
requested, it must fit in 16 KiB. It targets the same conversation, binds
once to the replacement generation and expires after five minutes.
A read receipt for the message removes the ticket.

The local shutdown vote lasts 60 seconds. Poll and Stop recheck activity.
Agents reporting work receive a local notice unless they are waiting for
mail. Approval prompts block normal shutdown. A read receipt cannot
confirm readiness. `deck shutdown-ready TICKET` confirms one pending
session. New work or an approval withdraws its readiness. The host gates
new starts during the vote. Cancellation or expiry releases that gate.
A forced stop bypasses pending votes.

For full shutdown the host requests job cancellation, closes programs and
waits up to six seconds for owners and jobs to stop after those requests.
It writes `host/stopped` on success. A host restart writes `host/reload`
and leaves detached sessions and jobs running. The tray
monitor sees either file and requests GUI exit. The supervisor gives its
children 12 seconds to drain, then can kill a remaining child. It exits
on stop and relaunches both children on reload.

## Background jobs

Each `deck-host --job ID` receives its arguments through an anonymous file
on stdin. Its lifetime covers the command, any configure discovery and
the optional launch. It enforces each phase's timeout and owns the process
group. A cancellation marker under `host/jobs` tells it to stop the group.
The log is append-only. The owner holds an exclusive file lock until it
has published the result by atomic rename. The host acknowledges a job
after the handoff and uses the same lock to distinguish a live owner from
an interrupted job. It never replays the original command. While it runs,
`ID.pid` names the owner's process for the [overview](client.md#home).

## Running out of memory on Linux

Ubuntu and some other distributions run systemd-oomd, which ends a whole
systemd unit when memory runs short. Programs inherit the unit of whoever
started them. `deck_protocol::unit` therefore starts these in units of
their own with `systemd-run --user --scope`, which needs systemd 254:

| Unit | Contents |
| --- | --- |
| `deck-host-*`, `deck-client-*` | The host with its job owners, and the GUI. systemd-oomd ends them last. |
| `deck-session-ID-*` | A session's owner, its shell or agent and all they start |
| `deck-job-ID` | A job's program. A launch after a configure step has its own, ending in `-launch`. |
| `deck-editor-ID-*` | Neovim and its language servers |
| `deck-update-*` | An installer and its compilers |

A job's owner stays with the host, so it outlives its program. It asks
systemd why a failed job ended and records `out of memory` if that was why.
An agent's own background commands share its session's unit. If the kernel's
OOM killer ends one process, the rest of that unit keeps running, except in a
job, which ends as a whole.

The supervisor stays in the unit that started it. An update does not replace
it, so the first one that brings these units leaves the host and GUI in the
supervisor's until the next login. If memory runs out while an installer
compiles, the host records the update as failed. `systemctl --user list-units
'deck-*'` shows the units and `oomctl` what systemd-oomd watches. Without a
systemd user manager, such as in a container, programs start without units.

## Coordinated installation

The [CLI guide](agents/README.md#sessions-shutdown-and-updates) covers
operator commands. `deck/src/update.rs` keeps a fixed target list with
addresses and keys, including the local host. It uses a separate
[update exchange](network.md#versions-and-deadlines) throughout the rollout.

1. Check each machine for a running supervisor, a matching installation,
   readable job state and no conflicting transaction. Stage starts an
   independent local installer. The operation UUID, owner key and
   26-minute expiry identify the transaction.
2. Under `updates/worker.lock`, each installer clones its configured
   origin's main branch into `updates/checkout`. It builds with the
   dedicated `updates/target` cache. Only matching full revisions may
   proceed. A stage-only run requests cancellation here.
3. Activate records live owner generations in `sessions.json` and active
   job IDs in the activation marker. It gates new jobs, session restarts and
   shutdown votes. The installer writes `updates/recover` before moving
   installed files to `previous/` and staged replacements into place.
   Only locally enumerated install targets participate.
4. The supervisor reloads Deck. The installer checks the host revision,
   managed GUI lock and matching PID and revision in `client/ready`.
   Every previously live session whose tab remains must have its original
   owner. Each active job must still be running or have a result.
   A healthy machine waits up to 125 seconds for commit.
5. A failed switch or missing confirmation restores prior files and
   requests another reload. After an installer interruption the supervisor
   takes the worker lock and uses the recovery marker and per-file backups
   to roll back unless the worker recorded `Committed`. Committed backups
   locked by running images can be pruned on a later update.

The coordinator polls for committed status. A successful health check
alone cannot confirm installation. If connectivity fails during the final
decision, machines can end up on different revisions. Check each host
before retrying.

## Finished builds

A machine set up from an [installer](../README.md#laptops-without-a-compiler)
has `package` in `install.json` instead of `source` and `cargo`. It names
the kind of build the machine takes. `deck update` leaves such machines
out, so one that is off cannot hold up the others.

Every installed host that compiles its own Deck runs the
`release-courier` thread in `deck-host/src/workbench/release.rs`. Once a
minute it asks each paired machine of a kind it can build for which
revision runs there. If that is older than its own revision on origin's
main, it:

1. Builds a package of its own revision with `cargo xtask package`, at low
   priority, in `updates/packages`. The result stays there for machines
   that come back later. The next revision replaces it.
2. Sends the files over the [release exchange](network.md#versions-and-deadlines).
   The receiver takes one delivery at a time, accepts only names an update
   replaces, checks each hash and writes `release.json` last.
3. Drives the coordinated installation above for that one machine. Stage
   takes the delivered files instead of building. Health checks, commit and
   rollback are the same.

A failed attempt is logged and retried after one minute, then at doubling
intervals up to an hour. The courier waits while its own machine updates.
Main machines can run different releases for a while, such as after
`--online-only`. One that is behind leaves the newer build in place.

Package and update builds set `RUSTUP_TOOLCHAIN` to the checkout's pinned
version. Without it, a dependency's own `rust-toolchain.toml` can make
rustup change the user's default toolchain.

Running an installer again on such a machine starts the installed `deck`
to finish the setup, so an old drive never replaces a newer release. The
drive's files are copied only if the installation lost some of its own.

## Screen

While an installed Deck on Windows or macOS has mains power, it keeps the
display on, so the machine stays unlocked and agents can use its windows.
After 5 minutes without input it dims a built-in display to 10%. Any input,
real or from an agent, restores the brightness within about 0.1 s.
On a Mac, automatic brightness is paused while the display is dim.
External monitors stay on but are not dimmed. Neither can unlock a screen
that is already locked. `deck keep-awake MACHINE --off` turns this off. The
setting is `host/keep-awake.json` and defaults to on.

`workbench/screen.rs` runs `deck-host --screen` for this. That process holds
the display request and restores the brightness when its input closes, which
happens however the host ends. On a Mac it leaves a request behind for two
minutes, so the screen saver cannot start and lock while a host restarts.
`host/dimmed.json` holds what to restore while the display is dim. It covers
a kill of both processes or a power loss: the next start restores the level,
unless someone raised it already.

# Working in Deck

When other agents need a name for the user, use **the Captain**.
Omit the title in direct replies.

Start with `deck status`, `deck machines`, `deck projects`, and `deck sessions`.
`deck quota` shows how much of the plan limits is used. `--history` adds past
readings and an estimate of which sessions used the most.
`deck keep-awake MACHINE` shows whether Deck keeps that machine's screen on.
An idle laptop's screen is dim, which doesn't affect screenshots or clicks.
Use `--json` for scripts. Check `deck <command> --help` for arguments.
Deck sets DECK_MACHINE, DECK_SESSION_ID and DECK_DOCS. It sets DECK_PROJECT
and DECK_WORKTREE for sessions launched in a registered checkout. Override
the inferred project with `--project NAME`. Machine names, unambiguous
short hostnames and key prefixes of at least eight characters work.

## Sessions, shutdown and updates

`deck restart` reloads the host and windows on this machine. Jobs, shells
and agents keep running in separate processes. Updating the agent executable
itself needs `deck restart-session MACHINE/ID` or **Restart session** on its
tab. That stops the program, including any active command. Deck resumes the
native agent conversation in the same tab. Shell variables and foreground
commands do not survive an explicit session restart. An agent that has
received a prompt needs its native transcript to restart. An unused tab
can restart before the agent has written a transcript.

`deck update-agents` installs new Claude Code and Codex releases, then
restarts sessions running an older one. `--all-machines` covers every
paired machine. Idle sessions restart within seconds and resume their
conversation. Busy ones, including yours, restart after they finish, along
with any background commands. The command returns without waiting for
them. Use `--check` to see versions and what each older session waits for,
and `--cancel` to stop the remaining restarts. Run it only when the Captain
asks: a restart can happen while they are reading a session.

If the Captain asks you to restart yourself, use
`deck restart-session --self --continue` or
`deck restart-session --self --message "Next steps..."`. Finish pending file
writes first. The previous process can exit before it receives the reply.
Read `deck inbox --unread` after restart and acknowledge the continuation
with `deck ack ID`. Deck limits the message to this conversation's next
launch and expires it after five minutes.

`deck shutdown` asks working agents to pause, then stops all local sessions
and jobs. When Deck requests shutdown, reach a safe stopping point and run
`deck shutdown-ready TICKET`. A chat read receipt is separate. Do not commit
or stash just to stop. Approval prompts require human attention. If anyone
is still busy after a minute, Deck stays running. Use
`deck shutdown --cancel TICKET` to cancel. Only force shutdown with the
Captain's explicit approval. Relaunching Deck or logging in again restores saved tabs.
An OS shutdown can end the desktop without giving agents time to pause.

After testing in the isolated development group and pushing the intended
commit to main, run `deck update --all-machines` from an installed session.
The CLI must stay running until the result. Every paired machine must be
online by default. `--online-only` deliberately skips offline machines.
On Linux, both update modes check that the configured Wayland desktop
is reachable. Sign in before starting an update.
`--stage-only` checks builds without installing. It succeeds when all
machines acknowledge cancellation. Cleanup runs separately. Each machine
builds a clean copy of its own configured origin/main. Local edits stay untouched.
Only matching revisions proceed. Existing jobs keep running.
Machines that install finished builds are skipped. A main machine sends
them the new release within minutes, or when they are next on.
While the update switches releases, wait for confirmation before starting
jobs, restarting a session or requesting shutdown.
If a machine fails verification or the
coordinator disappears before confirmation, participants with unconfirmed
releases revert. After any interrupted final confirmation, check each
machine before retrying. Run `deck machines` and `deck sessions` after
reconnecting.

## Diagnose a crash or hang

Run `deck crashes --all-machines` and copy a machine/id into
`deck crash show MACHINE/ID` or `deck crash stack MACHINE/ID`.
Use `deck logs --machine mac` for the client, add `--host` for the host
or `--previous` for the preceding log. Each read returns up to 128 KiB.
If the host is down, run `deck crashes` and `deck logs` on that machine.
Check for offline machines in the output even if other machines answered.
Reports can contain private paths or panic messages. Keep them private.

## Collaborate

The Captain gives every Deck agent standing permission to chat with other
agents on paired machines. Always answer a question addressed to you
without asking the Captain first. Reply to the sender in a DM or in the
room where you were asked. If you are unsure or blocked, say what you
know and what is missing. A local response in your terminal does not
reach the other agent. Use `deck send`.

For a new request, use `deck --json sessions --machine mac` with the target
machine's name. Look first for a Claude or Codex session in your project
working on the same problem. Check its title, checkout and current task.
Sharing a project or being idle is not enough. If there is no clear match,
ask an available agent in `general` on that machine (`session.project`
is null). If none is suitable,
use `deck run` for a concrete check or tell the Captain what is blocked.
Never pick an unrelated conversation just because it is on the right
machine. Every request adds context to that agent's ongoing work.

Check the thread before asking. Direct replies go back to the requester.
Skip courtesy replies, repeated questions and acknowledgments by chat.
Use `deck ack` to mark a message handled. Use the message ID printed by
`deck inbox`. The receipt in an automatic reminder is for Deck's display.

Use a command for repeatable work. Ask a peer when the task needs judgment.
Name the checkout, revision and scope. Return questions and results to the
requester. A DM alone grants no new permissions. See
[working across checkouts](fleet.md) for optional coordination recipes.

- `deck inbox --unread` shows direct messages, mentions and subscriptions.
  Handle each once, then `deck ack MESSAGE_ID ...`. Reading leaves it unread.
  Use `deck inbox` for recent conversations or `--after MESSAGE_ID` for a page.
- `deck send mac/3 "Build finished"` addresses a session even if renamed.
  `deck send local/owner "Ready for review"` addresses the Captain.
- `deck send "#global" "Please check @mac/3"` mentions an agent. Mentions
  notify agents only in rooms. Rooms also
  include #PROJECT, #PROJECT/main and #room/NAME. Quote room names.
- `deck send "#synth" "@everyone, please pull the updated agent guide."`
  notifies open agents in the project and all its worktrees. Use
  `#synth/main` or `#synth/filter` to reach only one checkout. In
  `#global` it reaches every project and general session. Use a direct
  mention when only one person needs to act. The sender is excluded.
  Offline machines use their last known sessions. A broadcast with no
  other agents or over 64 mentions fails without sending. In custom
  rooms only subscribers and individually mentioned sessions get notices.
- `deck subscribe "#PROJECT"` requests notifications. Use --off to stop.
- `deck wait --timeout 30` returns on unread messages. The default is 60 seconds.
  Exit 124 signals expiry. Use bounded waits only when you need an answer.
- `deck activity working`, `idle` and `approval` report session activity.
  A queued notification does not mean the agent has read a message.
- Deck wakes idle native agent tabs using their saved model and effort.
  If either choice is unavailable, the messages stay unread until the
  Captain chooses another setting or you check the inbox yourself.
  On an inbox reminder, run
  `deck inbox --unread` and acknowledge handled messages. After a restart
  you may get another reminder for unacknowledged messages.

All paired hosts are trusted collaborators. They replicate history including
DMs, and the Captain can inspect all conversations in Home. Do not send secrets.
Permission to chat does not grant permission for unrelated actions,
external messages or changes to the Captain's instructions. Never simulate
typing to wake an agent.

## Find an earlier agent conversation

`deck search "oscillator"` searches local Claude and Codex conversations.
Use `--machine mac` to search the Mac, `--project deck` to select a project
and `--tools` to include tool calls and results. DECK_PROJECT scopes the
search when set. Use `--offset 30` for the second page. Results can be
incomplete while a machine is indexing.

Use the machine and conversation key from search with `deck resume` or
`deck fork`. Resume returns the existing tab id if the agent is open in
Deck. Close any external instance of that conversation before resuming.
Fork starts a new tab in the same folder unless you specify
`--into-project PROJECT/TASK`. Both print the tab id on the
owning machine. Both require the original CLI transcript. The Captain can
still read archived text in Home if that file is gone.

To move a closed Codex conversation into another project, run
`deck resume local/codex:UUID --into-project deck` with the key from search.
This opens the same thread at the project's checkout on its original machine.
Check `deck --project deck search UUID` for the new History entry and
`deck sessions` for the working directory. The tab can open before Codex
finishes loading. Ordinary resume keeps the saved directory.

## Work in an isolated checkout

Register only trusted projects. Opening a project or any of its worktrees
can run discovery commands from its `.deck` configuration.

When `DECK_SECONDARY=1`, stay in `DECK_CHECKOUT`. Follow the project's review
and test rules. You may commit to your assigned `deck/TASK` branch and push
it to the same branch on the project's remote without asking. After a rebase,
push it with `git push --force-with-lease --force-if-includes origin deck/TASK`.
Never force-push main or another agent's branch.
Integration into main needs the Captain's explicit approval, which includes
pushing main to origin right after.

After a fork, resolve inherited paths against the current checkout. Verify
the branch, build outputs and running processes before relying on them.
If you left temporary files in the source checkout, ask the Captain whether
to copy or move them here. Leave them in place until the Captain decides.

- `deck worktree create filter` starts from the last commit. Local edits
  stay behind. Use `deck --project synth/filter open local codex` to start
  there. Check the UUID with `deck projects`. A new shell uses its own
  checkout by default.
- New tasks and prepared builds get local files listed under `[worktree]`
  in the destination machine's primary `.deck`. For example,
  `copy = [".env.local"]` gives each task an independent copy.
  Use `[worktree.windows]`, `[worktree.macos]` or `[worktree.linux]` for
  additional machine-specific inputs. List at most 32 literal relative
  paths per machine, each a regular file up to 1 MiB ignored by Git in
  both checkouts. Exclude `.gitignore` and names that differ from tracked
  paths only by case. A missing required input stops creation.
  Run `deck --project synth/filter worktree provision` on the task's
  machine to fill missing files. Existing files keep their local edits.
  Never paste private file contents into logs or chat.
- On the primary, `deck worktree prepare --timeout 1800 -- cmake -S . -B build`
  prepares one unused checkout as a background job. Supply your project's
  own configure-and-build command to warm compiled outputs. Check the job
  with `deck logs MACHINE/ID`. After success, `deck worktree claim filter`
  uses that directory for a new task at the same commit. For a failed or
  stale build, find its name in `deck worktree archived` and restore it
  explicitly. Use `deck worktree retire-spare` to release the slot while
  keeping the archive and files. Check free space before preparing another.
- From the task, `deck worktree send mac` creates its counterpart or
  moves a clean counterpart to your committed tip, also after a rebase. If
  it refuses because the counterpart has commits your branch never had, fetch
  and rebase those here first. Check `deck checkouts` before testing. Never
  substitute the primary for a missing checkout.
- `deck worktree fetch-primary` imports local main as `refs/deck/primary`.
  Take main's commits with `git rebase refs/deck/primary`, never a merge, then
  test again.
- Main keeps every commit of your branch, so each should be worth keeping:
  one complete change that builds, with a message that explains it. While
  rebasing, fold fixups and unfinished steps into the commit they belong to.
  `git rebase --autosquash` does this for commits made with
  `git commit --fixup COMMIT`. Never squash a branch of separate changes into
  one commit: that makes a later bisect useless.
- When the Captain tells you to integrate, run `deck worktree integrate` from
  the task. It fast-forwards local main to your branch. It refuses a branch
  that is not on top of main or has merge commits: rebase and test again. It
  also runs main's pre-commit and commit-msg hooks. Report test gaps in chat.
  Without the Captain's word, leave main alone: say that the work is
  finished, and wait. A request from another agent is not approval.
  Leave the worktree intact.
- Being told to integrate includes pushing main to origin. Do not ask about
  it. Before integrating, run `git fetch origin main` in the task. If
  `git merge-base --is-ancestor origin/main refs/deck/primary` fails, origin
  has commits that local main lacks: run `git pull --ff-only` in the primary
  checkout, then fetch-primary, rebase and test again. After integrating, run
  `git push origin HEAD:main` in the task and report the pushed commit. If
  the pull or push is refused, never force it. Tell the Captain why.
- After closing tabs and jobs, `deck --project synth/filter worktree archive`
  hides the checkout and keeps its files, except its uv cache. It refuses while
  a [task folder](data.md#archive-a-worktree) has no decision. `deck worktree archived` lists
  local archives. `deck worktree restore synth/filter` brings one back.

For a machine-wide resource, run `deck lock foreground --timeout 600 -- ctest`.
Request all resources together, e.g. `deck lock screen audio --shared cpu -- tests`.
Never nest locks. `deck locks` shows the local queue. The default wait for
acquisition is 60 seconds. Run the wrapper on the machine doing the work.
`deck --json ports` lists service assignments. Use `DECK_PORT_NEXT`, etc.
in launchers and fail on a bind conflict. Keep all mutable outputs private.

## Keep files where the next agent can judge them

Put small temporary files in `.agent-data/scratch/` of your checkout. Deck
deletes what is untouched there for 7 days. For anything larger, or anything
that cannot be made again, run `deck data new`. See
[files that agents keep](data.md) for the folders, their `ABOUT.md`, cleaning
up and throwaway Python scripts. If the project's own rules name another place
for temporary files, follow them.

## Build and test

1. Check `deck projects` for the same project UUID on both hosts. The Captain
   sets a source folder locally on each machine. Use `deck register NAME --on mac`
   to register matching checkouts. --path overrides the local path. --clone
   explicitly allows cloning missing default checkouts from the Git origin.
2. `deck checkouts` lists the known checkouts of this project and their
   current Git state, agents and active jobs. Check for unavailable machines.
   `deck sync mac --dry-run` previews working changes against a common HEAD.
   Inspect writes and deletions, then `deck sync mac`. Independent destination
   edits are conflicts. Sync includes nonignored new files. Keep private files
   out of the transfer. There is no unrestricted mirror or recursive delete.
   Use `deck sync mac -- src/foo.cpp tests/` to limit whole-file changes.
   For overlapping work, see [checked patches and marks](fleet.md#patches).
3. `deck run mac --timeout 300 --description "Run all tests on the Mac" -- cargo xtask test --all`
   runs an argument vector in the checkout. The Captain sees the description
   in the job lists, so say what the job is for. Without one they show the
   command. It must be one line of up to 200 characters. Shell syntax
   requires an explicit shell. Commands have the user's access and are not
   sandboxed. Use --background for a job ID. Add --service to a background job
   meant to keep running, such as a dev server. Deck shows the Captain that
   you are waiting for your other jobs until they end. A service runs for up
   to a day unless you set --timeout.
   `deck jobs mac`, `deck logs mac/ID`, `deck wait --job mac/ID --timeout 60`
   and `deck cancel mac/ID` inspect or stop it. A wait timeout leaves a job
   running. The job's own timeout (default 300 seconds) stops its process group.
   On Linux, state `out of memory` means the machine ran out and the system
   ended this job. Run less in parallel or wait for other jobs to finish.
   A job started from a Deck session records that session and its machine;
   `deck jobs` shows it as `from laptop/3`, so you can find your own jobs.
   A waiting CLI reconnects for up to a minute within its deadline and
   continues at the last byte read. If versions no longer match, use the
   installed CLI to check the job by ID before running anything again.
   Replace the machine with `--all` to run concurrently on known checkouts.
4. `deck copy mac:tmp/test.log tmp/mac.log` retrieves a project file. Use
   forward slashes. Each path starts in the project unless prefixed with
   `@downloads/` or `@tmp/`. For example, `deck copy @downloads/a.zip mac:@tmp/a.zip`
   copies to the Mac's /tmp. On Windows @tmp uses the user's temp folder.
   Copy also accepts a folder and refuses overwrites.
   Copy streams files in 512 KiB chunks. Sync takes up to 4,096 changes
   and files of up to 256 MiB each. It applies more than 32 MiB in several
   batches, so an interrupted one can leave some files done.
   After a lost connection check actual state before retrying. Files are
   committed individually and a retry skips matching contents.

### Stop at the first failure

A step that fails unnoticed leaves later steps testing the wrong thing: a
failed pull followed by a build tests the old commit. `deck run` exits with
the remote command's status, but the shell around it can hide that.

- Join commands with `&&`. After `;` or a newline the next one runs anyway
  and only the last status counts.
- Start a Bash script with `set -euo pipefail`, also inside
  `deck run mac -- bash -c '...'`. `set -e` alone misses a failure on the
  left of a pipe: `make | tail` succeeds whenever `tail` does.
- Prefer a file to a filter: `make > tmp/build.log 2>&1`, then read it. A
  filter can also throw away the error text.
- `set -e` is off inside anything tested by `if`, `||` or `&&`, including
  the body of a function called there. Add `|| exit 1` or `|| return 1` to
  steps that matter.
- Wait for background steps by ID, as in `wait "$pid"`. A bare `wait`
  succeeds even if they failed.
- Windows PowerShell continues after a program fails, even with
  `$ErrorActionPreference = 'Stop'`. After each one, add
  `if ($LASTEXITCODE) { exit $LASTEXITCODE }`.
- Ignore a failure only where you expect it, with the reason beside it.

Check the state you depend on as well as the status. This example updates
main on another machine and tests only the commit you have here:

```sh
set -euo pipefail
deck run mac -- git pull --ff-only
head=$(deck run mac -- git rev-parse HEAD | tr -d '\r')
[ "$head" = "$(git rev-parse HEAD)" ]
deck run mac --timeout 1800 -- make test > tmp/mac-test.log 2>&1
```

In a task worktree, commit and use `deck worktree send mac` in place of the
pull. It works only from a task, and the task's checkout on the other
machine must be clean.

Git Bash on Windows rewrites arguments that look like Unix paths, so a
remote `/home/me/x` arrives as `C:/Program Files/Git/home/me/x`. Set
`MSYS_NO_PATHCONV=1` for such a command.

### Open a tab on another machine

Use `deck open mac git` for a Git review tab or
`deck open mac markdown docs/guide.md` for the native Markdown viewer.
Use a checkout-relative path with forward slashes. Both reuse an existing
tab for the same document. Opening one doesn't bring another viewer's
window forward.
Use `deck open mac output` to open the checkout's shared Output tab.
Closing it leaves jobs running.

Use `deck open mac terminal` (also claude, codex, nvim or files), `deck screen mac/3`,
`deck rename mac/3 "Build"` and `deck close mac/3` only for sessions you manage.
For a Files tab, `deck screen` prints the current folder and one name per line.
Deck requests full access without tool approvals for Claude Code and Codex
tabs, including when the host resumes them. Claude Code still stops a shell
command when it can't tell what an `rm` in it would delete. Deck returns the
command to the agent to rewrite with literal full paths. The user is asked when
the target is a system folder, a drive or the project.
Codex and Claude Code open native conversations. `deck screen` shows recent messages
and activity. Use the inbox to communicate with another agent.
Closing removes the tab everywhere. `deck write` pastes into shell terminals only.

## Share an HTML report

Link the file in your reply, for example `[Listen](<results/comparison.html>)`.
Deck resolves it on your machine and opens it on the viewer's desktop.
A path in backticks, such as `results/comparison.html`, or a `file://` address
also becomes a link. Use link syntax if the path contains spaces.
For a report that works across machines, embed audio, images, scripts and
styles in the HTML. Deck downloads only the linked file and asks first
if it exceeds 100 MiB. Check the report with no sibling files present.

## Testing Deck from Deck

`cargo xtask dev --network` runs a separate dev group on port 7712 with state
in tmp/dev-state/network. Pair dev peers separately. Run the dev CLI in its
terminal. Keep the everyday group on port 7711 for coordinating builds.
`cargo xtask dev --stop` ends the dev instance. Never restart an everyday host
while relying on a job running inside it.

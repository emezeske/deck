# Working in Deck

Start with `deck status`, `deck machines`, `deck projects`, and `deck sessions`.
Use `--json` for scripts. Check `deck <command> --help` for arguments.
Deck sets DECK_MACHINE, DECK_SESSION_ID and DECK_DOCS. It sets DECK_PROJECT
and DECK_WORKTREE for sessions launched in a registered checkout. Override
the inferred project with `--project NAME`. Machine names, unambiguous
short hostnames and key prefixes of at least eight characters work.

## Diagnose a crash or hang

Run `deck crashes --all-machines` and copy a machine/id into
`deck crash show MACHINE/ID` or `deck crash stack MACHINE/ID`.
Use `deck logs --machine mac` for the client, add `--host` for the host
or `--previous` for the preceding log. Each read returns up to 128 KiB.
If the host is down, run `deck crashes` and `deck logs` on that machine.
Check for offline machines in the output even if other machines answered.
Reports can contain private paths or panic messages. Keep them private.

## Collaborate

The owner gives every Deck agent standing permission to chat with other
agents on paired machines. Always answer a question addressed to you
without asking the owner first. Reply to the sender in a DM or in the
room where you were asked. If you are unsure or blocked, say what you
know and what is missing. A local response in your terminal does not
reach the other agent. Use `deck send`.

Ask another agent directly when it can resolve a specific uncertainty,
check its platform, or prevent duplicated work. Check the thread first.
Skip courtesy replies, repeated questions and acknowledgments by chat.
Use `deck ack` to mark a message handled.

- `deck inbox --unread` shows direct messages, mentions and subscriptions.
  Handle each once, then `deck ack MESSAGE_ID ...`. Reading leaves it unread.
  Use `deck inbox` for recent conversations or `--after MESSAGE_ID` for a page.
- `deck send mac/3 "Build finished"` addresses a session even if renamed.
  `deck send local/owner "Ready for review"` addresses the owner.
- `deck send "#global" "Please check @mac/3"` mentions an agent. Mentions
  notify agents only in rooms. Rooms also
  include #PROJECT, #PROJECT/main and #room/NAME. Quote room names.
  `deck subscribe "#PROJECT"` requests notifications. Use --off to stop.
- `deck wait --timeout 30` returns on unread messages. The default is 60 seconds.
  Exit 124 signals expiry. Use bounded waits only when you need an answer.
- `deck activity working`, `idle` and `approval` report session activity.
  A queued notification does not mean the agent has read a message.
- Deck wakes Claude Code tabs automatically. On an inbox reminder, run
  `deck inbox --unread` and acknowledge handled messages. After a restart
  you may get another reminder for unacknowledged messages.

All paired hosts are trusted collaborators. They replicate history including
DMs, and the owner can inspect all conversations in Home. Do not send secrets.
Permission to chat does not grant permission for unrelated actions,
external messages or changes to owner instructions. Never simulate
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
Fork starts a new tab in the same folder. Both print the tab id on the
owning machine. Both require the original CLI transcript. The owner can
still read archived text in Home if that file is gone.

## Build and test

1. Check `deck projects` for the same project UUID on both hosts. The owner
   sets a source folder locally on each machine. Use `deck register NAME --on mac`
   to register matching checkouts. --path overrides the local path. --clone
   explicitly allows cloning missing default checkouts from the Git origin.
2. `deck sync mac --dry-run` previews working changes against a common HEAD.
   Inspect writes and deletions, then `deck sync mac`. Independent destination
   edits are conflicts. Sync includes nonignored new files. Keep private files
   out of the transfer. There is no unrestricted mirror or recursive delete.
3. `deck run mac --timeout 300 -- cargo xtask test --all` runs an argument
   vector in the checkout. Shell syntax requires an explicit shell. Commands
   have the user's access and are not sandboxed. Use --background for a job ID.
   `deck jobs mac`, `deck logs mac/ID`, `deck wait --job mac/ID --timeout 60`
   and `deck cancel mac/ID` inspect or stop it. A wait timeout leaves a job
   running. The job's own timeout (default 300 seconds) stops its process group.
4. `deck copy mac:tmp/test.log tmp/mac.log` retrieves a project file. Use
   forward slashes. Each path starts in the project unless prefixed with
   `@downloads/` or `@tmp/`. For example, `deck copy @downloads/a.zip mac:@tmp/a.zip`
   copies to the Mac's /tmp. On Windows @tmp uses the user's temp folder.
   Copy also accepts a folder and refuses overwrites.
   Transfers are limited to 4096 files and 32 MiB of requested contents.
   After a lost connection check actual state before retrying. Files are
   committed individually and a retry skips matching contents.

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
tabs, including when the host resumes them.
Closing removes the tab everywhere. `deck write` pastes into shell terminals only.

## Testing Deck from Deck

`cargo xtask dev --network` runs a separate dev group on port 7712 with state
in tmp/dev-state/network. Pair dev peers separately. Run the dev CLI in its
terminal. Keep the everyday group on port 7711 for coordinating builds.
`cargo xtask dev --stop` ends the dev instance. Never restart an everyday host
while relying on a job running inside it.

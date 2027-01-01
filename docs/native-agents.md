# Native agent conversations

Open **Codex** with **Ctrl+Alt+X** or **Claude Code** with **Ctrl+Alt+C**.
Enter sends a message. Shift+Enter inserts a newline. Up on the first
visual line moves to the start of the draft. Down on the last visual line
moves to the end. The selectors below
the editor set the model and thinking effort for the next message. Deck
gets the options from the session's machine and saves your choice there
as soon as you select it, even before you send. The choice applies to
new messages and automatic inbox reminders. Reopening the window,
restarting the agent or resuming from History keeps the choice. A fork
starts with its own settings. If the agent no longer offers that model or
effort, choose another before sending. During a turn,
**Steer** sends additional instructions to Codex. **Queue** gives Claude a
follow-up message to process after its current turn. The square icon
requests an interruption. Use History to resume or fork a saved thread.

Deck opens Claude and Codex sessions in the native conversation view.
An existing terminal process survives a host update until you restart
the session. Deck refuses custom agent terminal arguments because
dropping them could change permissions. A shell where you manually type
`claude` or `codex` is still a shell.
If an agent rejects a resume, the tab retains its ID. Check the CLI and its
sign-in on the owning machine before restarting the session.

## Drafts and attachments

The draft follows the conversation on its machine. Switch tabs, reconnect,
or restart to pick it up again. A fork starts empty. When two viewers edit
the same revision, compare the other draft above the editor. **Keep both**
places the shared text before your version so you can edit them together.
**Keep mine** replaces the shared draft on the next save. **Use shared**
discards your local edits. None of these choices sends a message.

Paste a screenshot with Ctrl+V or Command+V, drop pictures, or use the
file button beside the model selector. Remove an image with its X.
Attach up to four still images, 5 MiB total as PNG. The viewer normalizes
the pixels locally and sends the bytes to the session machine. The agent
receives image input only when you send, queue or steer.

Drafts and sent messages share a filename and thumbnail card. Only a draft
has a remove button. The session machine keeps a small preview per unique
PNG in that conversation. The provider identifies the pixels, so reusing
identical pixels with a different name keeps the first posted name in
history. Older or imported images without a matching preview show an image
icon when the provider supplies an image record.

Drop other files to insert paths at the selection. A drop from another
machine offers a copy to a temporary folder, the original qualified path,
or a corresponding path in this checkout when available. Check that
the destination checkout has the contents you want. Referencing a path
does not embed its contents in the prompt. A mixed selection of images
and other files inserts paths for the entire selection.

## Dictating with Sotto on Windows

Run the Windows Sotto daemon on the machine with the microphone. Focus
a Claude or Codex composer, then hold Right Ctrl to dictate. Release to
insert. Tap for hands-free dictation. A second quick tap keeps listening
through pauses. Alternatively, click the microphone beside the attachment
button and click its square to finish. Cancel with the X beside the live
preview. Only a separate Send, Steer or Queue submits the draft.

Select text in an agent response, hold the right Windows key while you
speak, then release. Deck inserts the quote and your reply into that
conversation's draft. You can leave the response selected throughout.
If the draft also had text selected, Deck keeps it and appends the reply.
In the editor, Right Ctrl replaces selected text and Right Windows quotes it.
The microphone's context menu offers **Reply with selection** for a draft
or selected conversation text. A selection in a visible Neovim pane of the
same window has its own menu entry naming the file. It includes the path
and fenced text. Ordinary dictation never includes another pane's selection.

If you are still reading that conversation when the text arrives, Deck
focuses its composer so Enter works immediately. Moving to another pane or
field keeps focus there. Dictation alone never submits the message.

Keep talking while inspecting another tab or application. The original
tab shows a recording mark. Sotto takes over the preview when that pane
is hidden. Changing the selection or editing the draft during speech,
losing the host connection or restarting the session can invalidate the
target. Sotto offers Copy. If delivery is uncertain, check the original
draft before pasting. No failed request is redirected or retried.

Right Ctrl also works in the following places. The same live text and
Cancel button appear above the input, or beside the cursor in Neovim.
If the destination is hidden or there is too little room by the cursor,
Sotto shows its floating preview. The live text stays separate from the
field until dictation ends.

- In source and session history search or a Git commit message, the
  transcript replaces the selection or goes at the caret. Editing the
  field during recording can invalidate the insertion. Dictating a commit
  message never commits it.
- In a terminal, the command editor opens beneath that terminal as you
  speak. Release to fill it in.
  Edit it with the keyboard or dictate more into the field. Choose **Paste**
  to send a single line to the original terminal, or **X** to discard.
  Check which program is receiving input first. Deck sends no Enter key.
  If the session reconnects, copy any text you need from the draft.
- In Neovim, enter Insert mode in a writable file before recording. Stay
  in Insert mode with the same window, buffer, cursor and buffer revision.
  The editor checks them again before inserting literal text. If the target
  changed, recover the transcript from Sotto.

Optional agent project vocabulary lives in `.deck/dictionary.txt` in the
destination checkout, up to 16 KiB. A checkout that also defines
[project actions](project-windows.md#project-actions) keeps their TOML
in `.deck/actions.toml`. Put one spelling per dictionary line, optionally
followed by `<-` and comma-separated misrecognitions. Lines starting with
`#` are comments. Deck refreshes cached terms on focus after a minute.
For each dictation Deck picks at most 24 automatic hints from the current
selection or quote, draft, session label and six recent user or agent
messages. Spare slots can include names and filenames from up to three
visible panes in that window. These come from Markdown, Git diffs, build
output and the current Neovim filename. Deck skips terminal contents,
agent tool calls and hidden panes. It never indexes the checkout. If an agent mentions
`src/audio/Resampler.rs`, saying "Resampler dot rs" can produce
`Resampler.rs`. If Sotto hears `resampler.rs`, it can restore the same
capitalization. Saying the stem alone never asks Deck to insert the path.
Project entries can fill the remaining space up to 256 total. Personal
corrections take precedence. Ambiguous spoken forms stay literal.
Only the final edit is shared with the session host. The Windows integration
expects sibling Deck and Sotto checkouts and the installed Sotto executable
under `sotto/build`. Other platforms can host sessions without running Sotto.

## Reading a conversation

Open **home > History** or press **Ctrl+Shift+H** in a project window.
Select a row to read it. Hover for the full name, location, date and
matching text. Use the row icons to go to a live session, resume an archived
session or fork a conversation. When the reader fills the pane, its header
holds these actions. Your messages are right-aligned in shaded
bubbles. A text hit opens at the matching record.
Scroll in either direction to load more messages around a hit. The arrows
jump straight to the beginning or end of the conversation.
Check **Include tool output** to search tool calls and results too.
**Clear filters** resets the project, machine, agent, session state and
tool checkbox while keeping the search text. In the reader,
tool records start collapsed unless they contain the search hit. Expand one
to inspect the saved data. Work between chat messages shares one
collapsible row. Commands, file edits and interleaved output expand
directly in their original order. A mix of activities expands into
individual rows for inspecting tools, images, reasoning or subagents.
A row's label writes paths inside the session's directory relative to it
(`Edit src/lib.rs`); the expanded details keep them as recorded.
Successful Deck sends and incoming notifications have their own rows.
Expand one to see the sender, destination and message as selectable text.
Recorded patches highlight added and removed lines. Claude edits compare
the replaced spans. A write with no recorded baseline shows the supplied
contents with a label explaining that the previous version is unavailable.
The reader never compares historical events with today's working tree.
Errors and unsent messages stay visible. Codex image
views show a thumbnail and filename. Expand one for a larger preview and
click the path to open the original, or right-click to copy the path or
show its folder.
Previews read the current file on the session machine. They are available
for supported images in registered projects, Downloads and temporary
storage, up to 20 MiB and 32 megapixels.
Select text within a message or code block and use the usual copy shortcut.

The reader uses the same [paged index](history.md) for both agents. It displays saved
subagent requests and output where available. The index does not keep tool
call IDs or complete child transcripts. Activity reflects record order,
so concurrent results cannot reliably be attributed to a specific task.
Tool output stays literal. Long messages can span pages. The index lacks
continuation markers, so the reader rejoins likely fragments within a page
using the indexer's 8 KiB cutoff. The reader requests small Deck thumbnails
by conversation and image hash. Only Codex image-view records request
scoped file previews. Markdown and tool output cannot load external images.
During streaming it keeps the last layout visible while parsing longer replies.
A file named without link syntax still becomes a link: a bare `file://`
address, or a path with a folder and a file extension in prose or backticks.
Code blocks and tool output stay literal.
HTTP and HTTPS links open in the local browser. HTML files open with the
viewer's default browser on Windows and the HTML handler elsewhere. Pictures,
sound, video and PDF files open in the viewer's default app. Remote reports
use the [single-file download](files-and-transfers.md#browsing). Embed
assets in the report for offline playback on another machine.
A link to a program on the viewing machine runs it, as a double-click would:
`.exe` and `.msi` on Windows, `.app`, `.pkg` and `.dmg` on macOS. One on
another machine or a network share shows a message, as does any other file
that is not text. Scripts count as text. In terminals and documents Deck
shows the full path and asks before running a program. Folders open in Files.
Other source links open in Neovim on the session machine, relative to its
original working directory. A path only the viewing machine can have, such
as `C:/...` from a session on a Mac, opens on the viewing machine.
Right-click a link to copy or open it. A file link also offers **Show in
Files**, which opens its folder in a Files tab. For a file on the viewing
machine it offers **Show in Explorer** too (Finder on macOS, File Manager
on Linux).
An archived conversation can still be read after its native file disappears.
Resume and Fork require the original agent files.

## Session ownership

The machine running a tab starts one detached `deck-host --session` process.
Its OS lock reserves the tab number. A separate lock in the provider's
draft directory reserves the conversation. The owner runs the installed
CLI over private stdin and stdout. Only the CLI signs in, manages tokens,
talks to the provider and writes its native transcript. Keep credentials
and account setup in the installed tools. A provider request can consume
plan allowance. Deck cannot determine the bill from a reported token count.

The main host looks up the tab's native ID locally. It sends commands
over authenticated loopback to the owner. The owner keeps the child,
in-memory journal, pending decisions and drafts alive when a client or
main host disconnects. Another paired viewer reads the same state.
Restarting one tab stops its process group and gives it a new launch
generation. A write addressed to the previous generation fails.

Tab names follow Claude's transcript titles and Codex's thread names. The
history worker also reads the recent Codex session index for reattached
owners. Until a topic arrives, the tab shows up to 36 characters from the
first prompt. For a new Claude session or a fully loaded untitled transcript,
Deck requests a title through
`generate_session_title` with persistence enabled. This can use additional
plan allowance. The first ordinary prompt supplies text for the title, including
on resume when the full transcript is available and has no title.
Inbox notices, slash commands and image data are excluded. The title
request never holds up user controls. Rename sets a manual override.
Clear it to follow the topic again.
Codex sub-agents have no prompt of their own. History names them from
their rollout header, such as "Sub-agent cutover review (Pauli)".

Forking into another checkout copies the source tab's visible title as
an independent override. Clearing that name follows the fork's own topic.

Each native launch supplies the current machine and working directory
through Codex developer instructions or Claude's appended system prompt.
Registered projects include the checkout root and worktree. A task also
names its assigned branch. Forks warn about inherited paths and tell the
agent to ask before copying or moving temporary files from another checkout.
Codex can retain only the parent instructions when inheriting history.
For forks and History resumes, Deck also appends the current instructions
to the destination thread with `thread/inject_items` before accepting input.
The developer message is model-visible. It starts no turn and adds no
chat bubble. Reattaching to a running process leaves its history alone.

The spinner shows the current activity reported by the provider and the
elapsed time for the whole turn. Thinking uses event types only. Command
output, edits and background tasks expand in place. Claude task IDs keep
their reported type through progress and completion. A task with no type
is shown as a background task.

With no turn open the spinner stays while sub-agents run, as "Waiting for
agents", and while Claude continues on its own. The session reports
`working` for both. A background command alone does not count, because the
agent itself is idle.

An idle agent whose background work still runs is waiting for it. Its tab
and Home show a steady blue dot, and the conversation ends with "Waiting for:"
and the work, without a spinner. This covers the agent's own background
commands and the Deck jobs it started on any machine. A service, such as a
dev server, does not count. The launch prompt asks agents to mark one:
`Service:` at the start of a Claude command's description, a
`# Service: NAME` comment in a Codex command, or `deck run --service`.
`Work::awaited` and `Job::awaited` decide. An open port is no sign of a
service, since test suites open them too.

A host asks its idle agents for their commands (`workbench/commands.rs`)
when one goes idle and while one still runs, and shares the answer as
`Session::awaits` in its directory. `Machine::awaited_by` names the sessions
that wait for its jobs. A client combines both without asking each machine.
A job last seen on a machine that went offline still counts.

Even with `bypassPermissions`, Claude Code asks before a shell command its
safety check cannot follow, mostly an `rm` whose target it cannot work out.
Deck declines these itself and tells the agent why, so it rewrites the
command. Deck never allows one. The user is asked when an agent has a third
one stopped within five minutes, when the check knows the target and it is a
system folder, a drive or the project, and for any other kind of request. The
approval shows Claude's reason above the input.

| Operation | Codex app-server | Claude Code stream-json |
| --- | --- | --- |
| Start | Initialize and call `thread/start`. Persist the returned UUID before allowing input. | Assign a UUID and pass `--session-id`. |
| Resume | Call `thread/resume` with the saved ID. Bound the visible replay for large conversations. | Pass `--resume` and read recent messages from the native transcript. |
| Fork | Call `thread/fork` and check the new ID differs from the parent. | Pass `--resume`, `--fork-session` and a new `--session-id`. |
| Execution | Request `danger-full-access` and approval policy `never`. | Request `bypassPermissions` and use the stdio permission handler. |
| During a turn | Steer by expected turn ID or interrupt by turn ID. | Queue a prompt under its own UUID or interrupt the current command. |

Claude Code treats a run without a terminal as an unattended script. Deck
leaves out `-p`, which
[Anthropic plans](https://code.claude.com/docs/en/headless#start-faster-with-bare-mode)
to make start in bare mode, without the plan's sign-in, CLAUDE.md, hooks or MCP
servers. Piped stream-json works without it. For Claude, `wire.rs` turns
artifacts back on, keeps them from opening a browser on the host, lets
background commands ask for up to a week instead of two hours, and drops API
keys from the environment, which Claude would bill without asking.

These settings apply to the child process. Deck leaves the CLI's
configuration files alone. Each adapter maps provider requests to Deck
tickets. Only a matching decision for an outstanding ticket can answer it.
A request that Deck cannot represent gets an error. Cancellation and
provider disconnect retire outstanding tickets. After losing a reply,
check the conversation before trying again.

## Model, effort and inbox delivery

The client reads available models and effort levels from Codex
`model/list` or the Claude initialization reply. The host validates a
selection against that launch and atomically saves it by tab number in
`host/agent-models.json`. Every live read includes the saved preference
separately from the driver's last known settings. A new message carries
the displayed preference, even if the driver last acknowledged the same
pair. Claude commands such as `/model` can change the process independently.
The pickers always name a model and effort, never "default". Codex
reports both when its thread starts. Claude's list leaves out its
`default` entry, and the owner asks `get_settings` at startup and after
every turn for the `applied` model and effort. A Claude too old to
answer shows an error asking for an update. Models are offered and saved by
full name, the entry's `resolvedModel`: its `value` is `fable` in one
session and `claude-fable-5-2` in another that already runs that model. A
short name saved by an older Deck still selects the current model of that
family. The model picker lists the latest version of each model first, then
a line, then the older versions. While an older one is chosen, the closed
picker turns amber with a warning icon, and its tooltip names the newer
model. `newer_version` in `deck-protocol` compares the versions in the names.
The host supplies a saved preference if a viewer omits it. Queue and Steer
use the active turn's settings. The model and effort pickers stay visible
during a turn. Changing them updates the preference for the next Send.

Codex gets `model` and `effort` in `turn/start`. The driver records a
change after a successful response. Claude first acknowledges `set_model`,
then `apply_flag_settings`. The latter sets `effortLevel`, using null for
the default, and clears the child's `CLAUDE_CODE_EFFORT_LEVEL` override.
That override would otherwise win even after a successful control reply.
If Claude refuses the effort, the driver records the successful model
change, preserves the draft and withholds the message.

### Plan usage

The session machine asks the signed-in CLI for plan limits with Codex
`account/rateLimits/read` or Claude Code `get_usage`. These short-lived
processes run outside the project, without a prompt or conversation.
Only percentages, window labels and reset times reach the viewer. The host
shares a reading across tabs for ten minutes or until the next reset.
Failed queries are cached for a minute. Each available window has a pie
showing the fraction used, including Claude's separate Fable allowance
when reported. Hover for local reset time or click to open the provider's
usage page. An unavailable reading leaves a link with the error on hover.
`deck quota` prints the same readings for agents. Nothing tells them to check
it: the Captain asks when it matters.

### Quota history

Home's Quota tab and `deck quota --history` show each limit over the last
7 or 28 days and which sessions used the most. No vendor offers either, so
`deck-host/src/workbench/quota.rs` collects them on every machine in
`host/history/quota.sqlite3`, for 35 days:

- **Readings.** The host asks for the plan limits every 12 minutes, through
  the cache above. Codex also writes a percentage after each reply's tools
  finish, which fills in the time before Deck kept readings. Claude's past
  ones are gone.
- **Replies.** The tokens of each reply in the transcripts, by its ID, so a
  repeated line or a rewritten file counts once. Claude's sub-agents write
  files below their session's folder and count toward that session. A Codex
  fork starts with copies of its parent's records, which keep the parent's
  thread ID and are skipped. A Claude fork's copies carry the fork's own
  session ID, so files are read in the order they were created, which counts
  the copies toward the parent.

This is apart from the history index, which can be gigabytes and leaves
Claude's sub-agents out. Only counts, IDs and model names are stored. The
first pass over 35 days of transcripts can take minutes. It takes turns
with the readings, and the views say it is still running.

Vendors don't say how tokens count toward a plan. A session's share weighs
its tokens by the API prices in `quota/price.rs`, whose ratios follow the
kind of token and the model. Update the table when prices or models change.
An unknown model counts as its vendor's main one. Use outside the paired
machines, such as the Claude app, raises the lines but belongs to no row.

The viewer asks every machine at once and merges their readings into one
line, assuming they are signed in to the same accounts.

### Sub-agents, background jobs and context

Left of the plan pies, the composer shows what the conversation runs
beside its turn. The owner publishes it as one status snapshot (live
schema 9). Older viewers receive an `AgentChanged` in its place, so
sequences stay contiguous. The driver re-publishes the latest snapshot
before journal eviction could drop it.

- A numbered circle counts running sub-agents and turns green while any
  run. Its popup lists running sub-agents first, then finished ones, with
  how long each worked. Claude Code reports them through Agent tool calls
  and `task_*` events, and lists a workflow's agents in the
  `workflow_progress` of its `task_progress` events; Codex through
  `subAgentActivity` items and the agent states of its collaboration calls.
  Those say nothing when a sub-agent's turn fails, so its own
  `thread/status/changed` decides whether it is working.
  A resumed Codex conversation lists earlier sub-agents from replayed
  history, without durations, and none of them as running: the process that
  ran them has exited.
  Commands that a tool call still waits for are left out of the background
  jobs until they move there.
  Clicking a row opens a read-only Sub-agent tab beside the conversation.
  The tab reads the transcript's last 4 MiB through
  `archive::Request::Subagent` every 2 s while the sub-agent works, backing
  off to 10 s. The host adds how long it has been running, from the parent
  session's status, and the tab shows the spinner.
  Its icon is not an agent's, so chat, forking, restarting and closing do
  not treat it as a live session.
- A terminal icon turns green while background work runs. Its popup lists
  the agent's own background work and the Deck jobs the session started
  with `deck run`, on any machine. Each job records the session and
  machine that started it. One shared client poll (`session_jobs.rs`)
  asks every online paired host for all attributed jobs with
  `Command::AttributedJobs` every 5 s, while any view that shows them is
  visible; each conversation filters that list. Jobs
  on a machine other than the session's show its name with a network
  icon; a machine that cannot answer is named with its error. A job shows
  its description from `deck run`, with its command in the tooltip. For Claude
  Code the agent's own work is its background tasks, including monitors
  and workflows, a pending `ScheduleWakeup` and a turn it started without
  a message. For Codex it is a command still unfinished when its turn
  ends, including an interrupted turn: Codex leaves the process running
  and reports its exit later.
- A violet pie shows the share of the context window in use: Claude
  Code's `get_context_usage` after startup and each turn, or the last
  turn's tokens against Codex's `modelContextWindow`. Codex reports usage
  only during a turn, so a resumed Codex thread starts from the last count
  its rollout recorded.

### Questions

Claude Code's `AskUserQuestion` and Codex's `item/tool/requestUserInput`
reach the viewer as one `Question::Questions` request holding every
question, its header, its options and whether several may be chosen. The
composer gives way to a form showing all of them, scrolling when they
outgrow 420 px or 45% of the window. Each option is a numbered row to
click; a field under the options takes a typed answer, which replaces a
single choice and joins multiple ones. Enter keeps the typed answer and
scrolls down to the next question, or from the last one back to the first
unanswered. Answers stay editable in any order until **Submit answers**,
which is enabled once every question has one. A lone single-choice
question is sent on the click, and a lone question on Enter. **Cancel**
declines the whole set: Claude receives a deny and Codex an error reply,
so neither reads it as an empty answer. The answers travel as
`Decision::Answers`. Claude receives them keyed by question text, a
multiple choice joined with ", "; Codex receives each question ID's list.
A secret question, or a repeated Claude question text, is declined to the
agent as unsupported.

### Updating the CLIs and restarting sessions

The host's `agent-upgrades` thread (`workbench/upgrade.rs`) compares each
installed CLI with its release feed 15 s after start and then hourly:
Anthropic's channel file for a native Claude Code (honoring the
`autoUpdatesChannel` setting), npm for Codex, and Homebrew's API for
either when it is a cask. `Command::Upgrade` starts an update, reports
progress or stops the restarts. The title bar button, its window and
`deck update-agents` all use it. No step prompts a model.

An update runs `claude update` or `codex update`, then reads the installed
version. That decides success, because an updater can install a release and
still exit with an error. Sessions older than the installed CLI, or whose
owner was built from different session code than this Deck, then restart
one at a time. Each owner records its CLI version and session code in
`running.json`.

A restart loses whatever the process alone holds, so a session waits while
it has a turn, a submission, a question, an unread continuation, a running
sub-agent or background work, and until its draft and journal have been
unchanged for 10 s. The host repeats the check under the lock that stops
the program, and holds back messages to that session until it has stopped.
Claude Code also starts turns by itself, when a background command finishes
or a scheduled task fires. They have no message and so no turn in Deck.
The owner lists them as background work named "Continuing on its own".

Each session is tried once per request: a second try could repeat forever
if the new process still looked outdated. The next session waits until the
last one's agent has connected, and an agent that fails to start ends the
restarts, so a broken release costs one session, not all of them.

`host/agent-restarts.json` keeps an unfinished request, so a host reload
continues it. While Deck updates or shuts down, no CLI update starts.

Two kinds of session need a restart from their tab. One has a failed agent.
The other started before Deck recorded versions, so its owner cannot
report everything that still runs in the background.

### Inbox delivery

Every four seconds the host checks for unread messages needing a notice.
A waiting agent, pending question, active turn or submission defers the
wake. Only the host can request an inbox turn. The owner reloads the
saved preference and applies it to the same fixed reminder for both
providers. Message bodies stay in the Deck inbox. An unavailable saved
combination blocks delivery until a valid choice is saved.

The reminder carries an opaque receipt derived from the batch digest.
Before dispatch the host saves the sender caption and ordered message IDs
with the chat receipts.
Live and History replies resolve the caption for the viewer only. Neither
agent receives a peer's title in its instructions. The reader presents a
separate expandable **Received chat** row. On expansion the host resolves
the receipt from its immutable message log without marking mail as read.
For older owners the reader uses recorded CLI results within the same
turn. Missing evidence leaves the message unavailable. The reader never
substitutes the latest inbox contents.

The digest of the pending message IDs identifies the batch. The driver
records it when Codex accepts the turn or Claude reports the command
queued or started. The host reconciles this acknowledgement on its next
check, including after host replacement. The separate `deck ack` command
marks the messages read. A reminder can recur after an owner restart.

## Live protocol and recovery

`Command::Live` uses the authenticated control link. The host negotiates
session protocol 2 with the detached owner. A session protocol 1 owner
can continue serving a terminal. A cursorless read checks conversation
schema 5 before the host forwards unfamiliar actions. The host uses
version 6 specifically for inbox requests that require a saved preference.
The digest has the same encoding, so older owners refuse those requests
without losing ordinary controls. Wait until the agent is idle and
choose **Restart session** on its tab to enable those wakes.

Read and Older request schema 10 for question forms. On explicit version
refusal the viewer tries schema 9 for status snapshots, schema 8 for image
records, schema 7 for typed activity, then schema 5 for that launch.
Mutations are never retried. Owners send viewers below schema 10 a
questions request as one text prompt and its answers as one reply; such a
viewer's single reply answers every question. They send a state
notification in place of a status snapshot to viewers below schema 9, and
an attachment label to viewers below schema 8. They
preserve event numbers when serving schema 5, replacing
phase events with state notifications and sending legacy tool and task
records. Detailed activity begins when the detached owner is updated.

Each launch retains 512 numbered events. A read returns up to 32. A
viewer detecting a gap discards its stale window and retrieves preceding
pages by sequence. A reset includes pending requests and a draft.
The live reader keeps recent dialogue separately from this event window.
When attaching to a truncated journal it reads up to 64 earlier dialogue
records within 96 KiB, plus a summary of each intervening tool run.
Scrolling near the top loads another page automatically. The message
you were reading stays in place as older records and new replies arrive.
The reader can release extra pages once you follow the tail again. Summaries
do not count against the dialogue budget. Live and indexed IDs differ,
so the reader aligns overlapping replies by speaker and text. A run
that ages out while the tab is open leaves a marker between its replies.
Expanding that marker locates the run by those replies. The reader
reports missing or ambiguous matches rather than guessing. See
[History](history.md) for paging and indexing limits.

The live reader checks the previous frame's bottom position immediately
before each layout, including delayed Markdown and composer height changes.
Scrolling up suspends following until the reader reaches the bottom again.
Opening a tool disclosure keeps it in view while the details load.
An edit carries its base draft revision,
launch and new image bytes. A submission also carries the control revision.
The owner persists a recovery draft before dispatch and clears it on
acknowledgement. An interrupted submission restores the draft without
automatic resending. An unused Codex tab can receive a new thread ID on
restart. The owner copies the draft and images before replacing the
unused thread marker, and History releases the tab number from the
previous placeholder.

The archive indexer reads Claude and Codex JSONL in chunks of up to
4 MiB. It commits compressed source bytes, parsed text and progress
together in `host/history/agents.sqlite3`. Rewritten transcripts retain
earlier revisions. Oversize lines can be backed up without parsing.
Search returns up to 30 conversations per host and reading returns up
to 24 records per page. A paired machine can read archived content,
including imported sessions and tool output.

## Checking an upgrade

Run `cargo xtask agent-compatibility` before and after changing a CLI.
Compare the available methods and capabilities. Matching names do not
establish that the fields or behavior are unchanged.

Run the host integration tests with the installed CLIs and disposable
homes. The Codex and Claude fixtures inspect actual requests at loopback
model endpoints. They cover explicit selections, images, session restarts,
forks, History and automatic inbox turns. The approval fixture exercises
two viewers across host replacement. These checks leave account access,
billing and production latency unverified.

```sh
cargo test -p deck-host --features test-support --test end_to_end -- codex_turn_survives claude_queue_restart live_approval
```

Check real-window typing, streaming, scrolling and reconnects on each
supported platform following [the profiling guide](../profiling.md).

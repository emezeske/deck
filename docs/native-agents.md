# Native agent conversations

Open **Codex** with **Ctrl+Alt+X** or **Claude Code** with **Ctrl+Alt+C**.
Enter sends a message. Shift+Enter inserts a newline. The selectors below
the editor set the model and thinking effort for the next message. Deck
gets the options from the session's machine and saves your choice there
as soon as you select it, even before you send. Reopening the window,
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
destination checkout, up to 16 KiB. Put one spelling per line, optionally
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

Open **Home > History** or press **Ctrl+Shift+H** in a project window.
Select a result to read it. Your messages are right-aligned in shaded
bubbles. A text hit opens at the matching record.
The arrows step through the conversation or jump to its beginning and end.
Use **Search tools** to find text in tool calls and results. In the reader,
**Activity** controls whether to include tool records. Expand a disclosure
to inspect the saved data. Select text within a message or code block and use the usual copy shortcut.

The reader uses the same paged index for both agents. It displays saved
subagent requests and output where available. The index does not keep tool
call IDs or complete child transcripts. Activity reflects record order,
so concurrent results cannot reliably be attributed to a specific task.
Tool output stays literal. Long messages can span pages. The index lacks
continuation markers, so the reader rejoins likely fragments within a page
using the indexer's 8 KiB cutoff. Transcript images never load automatically.
An HTTP or HTTPS link opens in the local browser. A source link opens in
Neovim on the session machine, relative to its original working directory.
An archived conversation can still be read after its native file disappears.
Resume and Fork require the original agent files.

## What worked

Tested December 18, 2026 on GLADOS (Windows, Codex 0.179.0), mac.lan
(macOS, Codex 0.178.0) and wintermute (Linux, Codex 0.178.0). Claude Code
was 2.1.353 everywhere.

The experimental clients ran the installed, unmodified agents with fresh
homes and disposable projects. A loopback server supplied scripted model
responses, including tool calls. The agents handled streaming, tool
execution, permission checks, transcript storage and resume. These checks
exercise real runtimes. They cannot establish model quality, account
entitlements, production latency or what a live turn would cost.

| Check | Codex app-server | Claude Code stream-json |
| --- | --- | --- |
| Stream a reply | Received text deltas, completed items and turn completion | Received partial events, assistant messages and a result |
| Approve and deny | Answered command approval both ways for an echo command and saw the tool results | Allowed a write and verified its contents. Denied another and verified no file existed |
| Answer a question | Returned a choice to `item/tool/requestUserInput` in Plan mode | Answered `AskUserQuestion` via `can_use_tool`. Both agents included the answer in the next model request |
| Input while busy | `turn/steer` accepted the active turn ID and rejected a stale one | A second user message queued. The second model request included the first answer |
| Interrupt | Turn ended with status `interrupted` | Control acknowledged, then an error result arrived before the delayed response. Retain the local stop intent to explain this outcome |
| Resume and fork | Reopened a saved thread with its original ID. Fork had a new ID and the earlier reply | `--resume` and `--fork-session` showed the same identity and content behavior |
| Subagents | A completed collaboration tool call referenced a child thread | Task start, update and completion notifications plus messages linked by parent tool ID |
| Skills and plugins | Listed a local project skill and a plugin in a test marketplace | Discovered a project skill, a plugin command and a plugin agent |
| Discovery | Listed models and queried MCP server status | Listed commands, agents, models and output styles. Accepted model and permission changes and an MCP status query |
| Terminal recovery | After shutdown, `codex resume ID` displayed the earlier reply | After shutdown, `claude --resume ID` displayed the earlier reply |

### What carries over from the terminal

| Workflow | Codex | Claude Code |
| --- | --- | --- |
| Continue a turn | Steer the active turn by ID | Queue the next prompt |
| Model and effort | Choices from the app-server | Choices from the CLI handshake |
| Work in progress | Stream text, patches, commands, child work and plan updates | Stream text, tool activity and nested tasks |
| Input requests | Command approvals and text answers | Tool approvals and text answers |
| Restore work | Resume or fork the native thread | Resume or fork the native session |

The composer sends text and images. It does not emulate terminal key
bindings, interactive slash menus or plugin configuration screens.
Discovery does not prove that a particular extension can authenticate
or run. Keep vendor setup in the installed tools. A child-task fixture
checks routing, not the behavior of a long-running autonomous task.

### Sign-in and billing

The rollout check used six fresh sessions on the three hosts above.
Each installed agent received one real turn with a solid blue PNG and
a request to name the color and the UI framework from project instructions,
without tools. All six answered blue and GPUI. A second viewer reattached
after submission and saw exactly one user message and one reply. Reopening
the links after a Windows host restart showed the same conversations.

Codex reported ChatGPT sign-in. All three turns recorded the Pro plan,
full access, and usage matching the app-server count. Claude reported
Claude.ai Max sign-in on all three machines. Its native transcripts showed
standard service and nonzero token usage. Neither provider's usage records
establish an invoice amount or an exact change to the subscription balance.
Keep login, credentials, model traffic and account selection inside the
official tools on the machine running them.

[Codex authentication](https://developers.openai.com/codex/auth/) distinguishes
ChatGPT plan access from API billing. [Anthropic's plan guidance](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan)
currently includes personal plan use of the SDK and `claude -p` under
subscription limits. API keys have separate billing rules. Follow
[Claude Code's integration terms](https://code.claude.com/docs/en/legal-and-compliance).
Never add a Deck login flow for either vendor or extract a session token.
Before repeating a signed-in check, run `codex login status` and
`claude auth status` on the owner. Use fresh sessions and a generated
fixture with no private content. Confirm account and usage locally. A
real turn can consume plan allowance. Never switch to an API key on failure.

## Integration boundaries

Use the [Codex app-server](https://developers.openai.com/codex/app-server/)
over local stdio. Initialize once, announce readiness, then start or resume
a thread. Distinguish request IDs from thread, turn and item IDs. Pass the selected
model and effort directly in the standard turn request.

Deck starts the installed Claude Code CLI with its stream-json interface.
The Rust adapter uses the same private pipes and process supervision as
Codex. It does not require an additional Python or Node runtime. The
control messages are version-sensitive. Test the installed CLI when
updating, particularly model selection, effort levels and permission
requests. The stdio permission handler answers tool and question requests.
The CLI loads project settings and hooks normally. Test this with the owner's usual full-access setting
as well as a restrictive policy.

The Claude probe used `-p`, stream-json input and output, verbose partial
messages, `--permission-prompts host` and `--permission-prompt-tool stdio`.
A successful initialize response listed commands. A separate
`supported_commands` control request was rejected. Discover supported
commands per session. Some [interactive commands](https://code.claude.com/docs/en/agent-sdk/skills)
only make sense in the terminal. Never infer that a newly advertised name
is safe to execute or that all its arguments are supported.

### What Deck owns

- **One writer per conversation.** Extend the existing detached
  `deck-host --session` owner. Keep the provider process and its open
  requests alive across GUI and main host restarts. Fence writes by native
  conversation ID and launch generation. A fork gets a new identity.
  Preserve the existing working directory, Deck identity, permissions,
  startup instructions, archive mapping and inbox delivery.
- **Many viewers.** Send a bounded snapshot and numbered updates over the
  existing authenticated Deck connection. Paginate older turns. Coalesce
  text fragments without dropping tool transitions. On a gap, refresh from
  the session owner. Restore a pending question after reconnect. Never
  replay a tool decision, user message or inbox wake on an ambiguous
  acknowledgment. Let the user reconcile an unknown outcome.
- **Explicit actions.** The host validates every Deck command against
  session, launch, request and current state. Only one client can answer
  a question. The first accepted response retires the action everywhere.
  A second response must fail visibly. Expire stale controls on cancellation,
  exit or restart. Bound transport waits separately from time spent thinking
  or waiting for a human.
- **Provider-specific events and controls.** Share ordering, identity,
  selection, scrolling and presentation primitives. Carry separate typed
  Codex and Claude payloads. Codex can render plan updates,
  file patches and child threads. Claude can render nested tool use, tasks,
  skill commands and its own permission choices. Each adapter supplies
  its own actions, labels, arguments and availability. A common action
  requires the same semantics. Never silently approximate steering by queueing.
- **Unknown events.** Retain a bounded, safe description and indicate the
  unsupported feature. Unknown requests must get an explicit protocol error
  or refusal. Never auto-approve, hang, expose raw payloads in logs or let
  an older viewer answer a question it cannot represent. Negotiate support
  between session, host and viewer before offering interactive control.

### Live session protocol

Deck protocol 28 carries `Command::Live`, `Command::SelectAgentModel` and `Command::EditorDictation`
over an authenticated control link.
Use `Viewer::refresh` with a local or paired link and a surface ID. Recreate
the link on disconnect and keep the viewer for the same machine and tab.
A reconnect is a read. An unanswered write needs reconciliation by reading
the current draft or the decision outcome. Never resend it automatically.

The detached process negotiates session protocol 2 with the host. Version 1
owners keep serving terminals through an update. A version 1 host can
reattach to a terminal but refuses a native launch. Live commands require
version 2 and conversation schema 5. The host looks up the provider's ID
from its session record. A terminal reports no interactive controls.
The host first checks an unfamiliar owner's schema with a cursorless
read. A schema 4 owner refuses a schema 5 viewer before decoding a newer
action. Wait for that agent to become idle, then right-click its tab and
choose **Restart session**. A normal host update keeps the owner alive.
A draft edit uses `Action::Compose`. It carries the launch, the revision
being replaced and any new picture bytes. A submission also carries the
agent control revision. The owner checks both before dispatching. Until
the agent acknowledges delivery, it retains a recovery copy on disk.
Check the conversation before resending after a broken connection.

Each launch has an in-memory journal of at most 512 entries. Reads transfer
up to 32 entries. A gap returns a fresh window with outstanding questions
and the draft. Older pages are fetched by sequence. Once the oldest entry
has been evicted, use History for preceding turns. The journal survives a
host replacement and is discarded on a session restart. The draft survives
both and follows a resumed conversation. A fork has its own draft.
An edit supplies the revision it replaced. On conflict, keep the local
edit and read the remote draft for a merge.

Run `cargo test -p deck-host --features test-support --test end_to_end live_approval`
to exercise a scripted native provider with a local viewer and a paired
viewer across host replacement and session restart. It runs in temporary
state and makes no vendor calls.

### Terminal feasibility findings

The Codex terminal launched a managed app-server daemon that outlived the
test terminal on each platform. A closed PTY alone cannot prove the thread
is free. Check actual thread ownership before reattaching and leave shared
vendor daemons alone. In isolated tests, stop the fixture's daemon before
removing its temporary home so the control socket is still available.

On Mac and Linux a Codex terminal attached with `resume --remote` over a
private Unix socket, displayed the in-flight user message and let the
original client observe completion. Interrupting from the terminal also
interrupted the shared turn in a Linux trial. Windows refused the test
socket directory's privacy settings. This experiment does not establish
exclusive control, reliable recovery or a portable live switch. Keep
stdio as the baseline. Do not expose an agent server to the LAN.
Claude's saved-session resume is sufficient for the idle path. Live
takeover of an SDK turn remains unverified.

## Delivery order and acceptance

1. **Feasibility.** The probes above establish the initial boundaries.
   Review them before implementing native views.
2. **Reader (implemented).** Use synthetic, redacted conversations for both agents and
   the existing history index. Compare against supported history APIs such
   as [Claude session messages](https://code.claude.com/docs/en/agent-sdk/sessions).
   Render proportional prose, tables, code, diffs, links, collapsible
   activity and nested agent work. Preserve selection and the reading
   position on resize. Test long conversations and inspect screenshots on
   all three platforms.
3. **Live ownership (implemented).** Add a session driver alongside the PTY path, with
   local and remote attachment, replay, version negotiation and persistent
   drafts. Rehearse host updates and reconnect during approval.
4. **Codex (implemented).** Use app-server for all Codex launches. Exercise
   a local synthetic turn, restart, archive and fork with
   `cargo test -p deck-host --features test-support --test end_to_end codex`.
   Exercise provider-specific controls and events in the adapter tests.
5. **Claude (implemented).** Match the tested stream with the supported SDK, including
   loaded project settings, hooks, background tasks, questions and queued
   prompts. Verify that Deck messages arrive once, including when busy.
   Reuse the existing inbox until replacement delivery is proven.
6. **Composer (implemented).** Make drafts host-owned and revisioned. Support multiline
   edits, undo, paste, files, selections, commands and per-agent controls.
   Concurrent edits must preserve both users' text. Expose Send, Queue,
   Steer and Stop only when their behavior is available and unambiguous.
7. **Sotto (implemented).** Follow the companion repository's `DECK.md`. Bind a local
   utterance at key-down to the original pane, session generation, draft
   revision and selection. A window change never redirects it. Insert the
   final text once without submitting. Recover a stale target explicitly.
   Keep audio, partial text and dictionary context on the microphone machine.
8. **Rollout (validated for the versions above).** Validate with real signed-in use, failure injection, two
   viewers, mixed versions, remote work, updates and large histories.
   Measure keystroke and stream-to-pixel delay, scrolling and reconnect
   per [profiling.md](../profiling.md). Review screenshots and compare
   features separately against each current terminal. Both agents use
   native conversations exclusively.

## Checking an upgrade

Run `cargo xtask agent-compatibility` before and after upgrading either
CLI. Save stdout and diff the two reports. The command uses temporary
homes, sends initialize only and lists names from the default Codex
schema and Claude handshake. On the versions above all hosts showed 110
Codex client methods, 10 server requests, 88 notifications, 44 Claude
commands and 18 Claude capabilities. These are observations, not fixed
counts. Installed extensions and settings can change the live lists.

The check rejects missing core names and malformed lists. It cannot detect
a changed field or behavior under an existing name. Before upgrading a
live adapter, diff the generated schemas and SDK types, replay recorded
fixtures and repeat the interaction checks above. Exercise stale IDs,
partial writes, duplicate responses, disconnects during tool calls,
unknown requests and an older peer. Keep a tested version range per agent
and identify unsupported features before starting a session.

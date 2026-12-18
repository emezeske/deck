# Native agent conversations

Home History has a native reader. Deck still runs both agents in terminals.
The goal for live sessions is
a readable, selectable conversation with an editable prompt, full access to
each agent's own features and the ability to keep working across machines.

**Recommendation.** Start with a reader for existing conversations from
both agents. Then let a detached Deck session run the official agent locally
and forward typed events to its viewers. Keep terminal sessions available.
Switch a conversation between front ends only at a verified idle boundary.

## Reading a conversation

Open **Home > History** or press **Ctrl+Shift+H** in a project window.
Select a result to read it. Your messages are right-aligned in shaded
bubbles. A text hit opens at the matching record.
The arrows step through the conversation or jump to its beginning and end.
Use **Search tools** to find text in tool calls and results. In the reader,
**Activity** controls whether to include tool records. Expand a disclosure
to inspect the saved data. The copy controls on messages and code blocks
copy their contents. You can also select text within a message.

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

Discovery alone says nothing about installing plugins, remote MCP
authentication, executing every command or switching to a particular paid
model. A synthetic subagent task proves event routing only. Verify real
project settings, hooks, instruction loading, attachments, usage reporting,
full-access behavior and long-running child tasks before daily use.

### Sign-in and billing

The installed CLIs reported ChatGPT and Claude.ai Max sign-ins on all three
hosts. These were separate status checks. The experiments sent no paid
prompts. Deck must keep login, credentials, model traffic and account
selection entirely inside the official tools on the machine running them.

[Codex authentication](https://developers.openai.com/codex/auth/) distinguishes
ChatGPT plan access from API billing. [Anthropic's plan guidance](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan)
currently includes personal plan use of the SDK and `claude -p` under
subscription limits. API keys have separate billing rules. Follow
[Claude Code's integration terms](https://code.claude.com/docs/en/legal-and-compliance).
Never add a Deck login flow for either vendor or extract a session token.
Confirm the effective account and usage with a small real turn in each
production launch mode before rollout. Never switch to an API key on failure.

## Integration boundaries

Use the [Codex app-server](https://developers.openai.com/codex/app-server/)
over local stdio. Initialize once, announce readiness, then start or resume
a thread. Distinguish request IDs from thread, turn and item IDs. Stable
schema discovery alone misses experimental fields. In the Windows probe
`turn/start.collaborationMode` failed without experimental opt-in. Enabling
it let the Plan question flow work on all three machines. Gate that field
independently and handle an explicit refusal.

For Claude, prefer the supported [Agent SDK](https://code.claude.com/docs/en/agent-sdk/streaming-output)
with the installed CLI. Compare a small SDK adapter against the tested
direct stream before choosing the shipping dependency. The raw control
messages are a compatibility risk. Use the SDK's
[permission callback](https://code.claude.com/docs/en/agent-sdk/user-input)
for both permissions and questions. On Windows, host prompts alone denied
the test write and disabled questions. Adding the stdio permission handler
made both interactive. Test this with the owner's usual full-access setting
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
  Codex and Claude payloads. Codex can render plan updates, review actions,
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

Deck protocol 21 exposes `Command::Live` over an authenticated control link.
Use `Viewer::refresh` with a local or paired link and a surface ID. Recreate
the link on disconnect and keep the viewer for the same machine and tab.
A reconnect is a read. An unanswered write needs reconciliation by reading
the current draft or the decision outcome. Never resend it automatically.

The detached process negotiates session protocol 2 with the host. Version 1
owners keep serving terminals through an update. A version 1 host can
reattach to a terminal but refuses a native launch. Live commands require
version 2 and conversation schema 1. The host looks up the provider's ID
from its session record. A new Codex terminal needs its first native ID
before drafts are available. A terminal reports no interactive controls.
Real provider adapters and the draft editor come in later phases.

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

### Terminal handoff

Keep **Open in terminal** available. If the session has a running turn,
background task, unresolved permission or unanswered question, explain
what is blocking the switch. Wait for idle or let the user explicitly stop
the work. Preserve the draft, verify the transcript, close the original
driver, then launch the official terminal in the same project with the
exact conversation ID. If resume fails, keep the original ID and offer
retry. Never silently start a fresh conversation. Test return to the native
view and recovery after a failed switch before exposing the action.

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
4. **Codex.** Start with one complete turn through app-server. Test tools,
   plans, review, steering, permissions, usage, skills, subagents, restart,
   archive, fork and terminal handoff before expanding the default.
5. **Claude.** Match the tested stream with the supported SDK, including
   loaded project settings, hooks, background tasks, questions and queued
   prompts. Verify that Deck messages arrive once, including when busy.
   Reuse the existing inbox until replacement delivery is proven.
6. **Composer.** Make drafts host-owned and revisioned. Support multiline
   edits, undo, paste, files, selections, commands and per-agent controls.
   Concurrent edits must preserve both users' text. Expose Send, Queue,
   Steer and Stop only when their behavior is available and unambiguous.
7. **Sotto.** Follow the companion repository's `DECK.md`. Bind a local
   utterance at key-down to the original pane, session generation, draft
   revision and selection. A window change never redirects it. Insert the
   final text once without submitting. Recover a stale target explicitly.
   Keep audio, partial text and dictionary context on the microphone machine.
8. **Rollout.** Validate with real signed-in use, failure injection, two
   viewers, mixed versions, remote work, updates and large histories.
   Measure keystroke and stream-to-pixel delay, scrolling and reconnect
   per [profiling.md](../profiling.md). Review screenshots and compare
   features separately against each current terminal. Change defaults per
   agent only when normal workflows work end to end.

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

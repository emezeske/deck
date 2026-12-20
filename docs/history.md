# Conversation history

Each machine owns an independent archive. A history result identifies a
machine and a conversation key. A live tab number, a provider UUID and
an indexed message ID serve different purposes. A tab can close and
reopen. A fork gets its own provider UUID. A message ID positions the
reader inside one machine's index.

## Ingestion

`deck-host/src/workbench/archive/index.rs` scans the local Claude projects
and Codex sessions directories for regular JSONL files. A host with an
explicit state directory scans only providers with an explicit provider
home. For duplicate copies of a provider UUID the newest modification
time wins, with the path as a tie breaker. Import needs no running tab.

One background worker gives each file up to two 4 MiB chunks per pass.
It rotates among unfinished files and rescans after five seconds of work.
It sleeps five seconds after draining the queue or encountering errors.
A partial final JSON record can wait for the next append. Oversize records
are backed up in chunks without building an unbounded JSON value.

`host/history/agents.sqlite3` uses SQLite WAL. One transaction commits
the compressed source bytes, the import offset, session metadata and
parsed messages. An insert trigger updates FTS5. The importer detects
a shorter file or a changed tail at its last offset and starts a new
revision while keeping previous records. It checks up to 256 bytes at
that boundary. This assumes an append-oriented provider log. An edit
earlier in a file that leaves this tail intact can go undetected.

`archive/transcript.rs` extracts readable roles and splits long text at
UTF-8 boundaries within 8 KiB. Unknown records and malformed complete
lines can remain in the raw archive without appearing in search. The
raw backup can contain more sensitive data than the visible messages.
It stays on the owning machine. There is no scheduled expiration.

An inline user PNG contributes an image reference to newly indexed messages.
The image hash is excluded from text search. The reader asks the owning
machine for up to four small thumbnails at a time. The detached owner
generates them during upload validation and retains accepted previews in
the conversation's draft folder under `thumbnails/`. A thumbnail carries
the filename and a PNG up to 80 pixels on its longest side.

## Search and reading

The client sends `Command::Archive` to the selected online machines.
Each host reconciles active tabs and matches titles, names, first prompts
and keys, as well as word prefixes in the full-text index. The tools
option includes tool text in full-text matches. Project membership follows
the most specific registered checkout containing the conversation directory.
The General scope matches conversations outside every registered checkout.
Hosts apply this filter before pagination, just like a project UUID.

A host returns up to 30 summaries. `deck-client/src/home/search.rs`
merges them by timestamp. Home and the project window's recent sessions
picker share the query, merge and row rendering code. The picker uses
the project ID across online machines. Both fetch the next page as the
last few rows come into view. Each subsequent request skips the number of
rows already shown from that particular host. A failed machine can
report an error alongside successful results from others. The reader
requests up to 24 records relative to a message ID, including tool
records independently of the search filter. Approaching either end
loads the adjacent page, excluding the boundary record. When a full
page contains only tools, the host sends a collapsible summary and the
nearest dialogue record in that direction, if any. See the
[reader controls](native-agents.md#reading-a-conversation).

For each live scrollback page the host reads one SQLite snapshot. Once
the reader aligns the live replay with indexed dialogue, it requests
records strictly before the earliest loaded ID. The host sends dialogue
and a short summary for each run of tools. Short runs that mention Deck
chat retain their CLI records so the viewer can recover sent and received
messages. These share a separate budget of 64 records and 96 KiB.
The first and last eight record
prefixes provide label hints. A label may omit an operation deep inside
a run. Expanding a summary reads the original indexed records on demand,
12 at a time with one lookahead record. Navigation stops at the adjacent
non-tool record. Collapsing the row releases the page. Live-only events
such as status changes are not in the index.

## Closing, resuming and forking

Only agent tabs have a conversation history. A close records the tab,
title and time. Imported sessions can exist without a Deck tab. An
unsubmitted Codex tab can receive a different thread ID on restart.
The archive releases its old tab association and preserves any imported
transcript. A pending entry without a transcript can be discarded.

Resume selects an existing open conversation or reclaims its saved tab
number after the retiring owner stops. Fork always allocates a separate
tab and records the parent key. The host checks the provider UUID,
working directory and native file before launching. A missing transcript
leaves the indexed conversation readable. Deck never replays archived
prompts as a substitute for the provider's resume operation.

`deck resume MACHINE/codex:UUID --into-project NAME` supplies the owning
machine's registered checkout as the launch directory. The saved tab sets
the archive directory, which takes precedence over the original transcript
metadata on subsequent imports. An open tab keeps its directory.

While the native agent starts, the client reads recent messages from the
host's history index on a separate connection. A new fork can show its
parent's history before its own transcript exists. The spinner shows
the indexed transcript size when available and the time this view has
spent waiting. Live messages take over when the owner answers. Cached
messages never authorize input or start a turn.

For Codex transcripts over 8 MiB or of unknown size, resume and fork use
`excludeTurns` to keep tool output out of the launch reply. Deck requests
the latest 20 turn summaries with `thread/turns/list` for the live view.
Codex still loads the native conversation. History retains the indexed
messages and tool output. Very large rollouts can take minutes to open.
Codex subagent transcripts are searchable separately. Resume the parent
conversation to continue that work.

See [native agents](native-agents.md#session-ownership) for writer
ownership and [runtime](runtime.md) for process shutdown.

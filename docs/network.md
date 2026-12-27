# Deck connections

The host accepts workspace, control and update connections on the same
TCP listener. A detached session has its own loopback listener. The
host's identity and pairing list determine who can use a connection.
See [runtime](runtime.md) for process ownership, recovery and installation.

## Instances and discovery

| Instance | State | TCP listener | UDP discovery |
| --- | --- | --- | --- |
| Installed defaults | Per-user state | All IPv4 interfaces on 7711 | 7711 |
| `cargo xtask dev` | `tmp/dev-state` | Loopback on 7712 | No announcements |
| `cargo xtask dev --network` | `tmp/dev-state/network` | All IPv4 interfaces on 7712 | 7712 |

The network development group also uses a distinct Noise prologue. Typing
an address cannot bridge that boundary. A custom host TCP address can
change the advertised port. The UDP query port remains the instance's
discovery port.

`deck-protocol/src/discovery.rs` defines the fixed discovery format. A
512-byte IPv4 query carries a magic value, discovery version and kind.
A host listening beyond loopback replies by unicast with its machine
name, public key, TCP port and workspace protocol version. The reply
fits within the query size. `deck-host/src/discovery.rs` budgets 20
replies per one-second window across all senders.

The host picker collects up to 256 answers, merges addresses by key and
prefers replies on the default route. It also tries the default route's
estimated /24 broadcast because a virtual network adapter can receive
the general broadcast. Announcements suggest addresses only. A window
opened by key checks that key on the actual connection before sending
`Hello`. A typed address can also request a matching machine name by
unicast.

## Identity, admission and pairing

The first process to publish `identity.key` creates the state folder's
identity. A concurrent creator reads the winner's file. Unix checks
owner-only permissions. Windows relies on the user's profile permissions.
The host, local client and local command line share the identity.

1. A non-loopback connection occupies one of 32 admission slots until
   trusted or closed. Loopback skips the slot count but still needs the
   handshake. The host gives the handshake and initial message a common
   10-second deadline. The first frame is limited to 1 KiB.
2. Both sides run Noise XX through `deck-protocol/src/secure.rs`. A client
   checks the expected key and address pin before sending its machine
   name or an existing pairing code. The host recognizes its own public
   key as local. A remote workspace requires a key in `host/peers.json`.
3. A new interactive connection receives `PairingRequired` with a
   six-digit code. The client checks it against the handshake or the
   already verified code it is showing. It reconnects every three seconds
   with that code and the same expected host key. A matching retry refreshes
   the request's ten-minute lifetime. The host holds up to 16 requests
   and issues at most ten new codes in a rolling minute.
4. On the host machine, `deck-host pairing` lists pending requests and
   authorized machines. `deck-host approve CODE` saves the matching peer.
   If two requests share a code, both must ask again. Pair each direction
   to use automatic links. Those links send `paired-only` to avoid
   replacing a code shown in a window.
5. A compatible `Welcome` pins a remote key in `client/known_hosts.json`.
   Each key keeps one current address. A typed address with no pin is
   trusted on first use. An unseen host's fingerprint is shown for 30
   seconds or until dismissed. Each open window retains its own expected
   key even if another window moves the address pin.

`deck-host unpair NAME` also accepts an unambiguous key prefix of four or
more hexadecimal digits. It saves the removal before closing that peer's
registered connections. Admission rechecks pairing under the clients
lock before queuing Welcome. Approval and removal require the local
identity. A damaged peer list moves aside under a free `.corrupt` name
when it cannot be parsed as a list. Unreadable individual entries are
skipped. Address pins, pairing permissions and cached peer directories
are separate files.

Pair only trusted machines. A paired user can launch programs with the
host user's access and request private data including agent history.
File operation restrictions apply to those commands. They do not
restrict the programs a peer can run.

## Versions and deadlines

After the handshake, a frame carries an encrypted four-byte length and
postcard data split into Noise messages. The ordinary frame limit is
320 MiB, or 64 MiB on older hosts. Each direction has one reader or writer. Sharing the TCP socket
lets a failure close both halves without giving child processes duplicate
handles.

| Exchange | Version and behavior |
| --- | --- |
| Workspace, CLI, peer replication | The host compares `PROTOCOL_VERSION` from `deck-protocol/src/lib.rs` in Hello and refuses a mismatch with both versions. Keep the initial Hello and refusal readable across versions. |
| Discovery | Version 1 has a fixed byte layout. Unknown discovery versions are ignored. |
| Update | A reserved Hello with version zero and machine `deck-update/1` selects a single request and reply. Each call checks the pinned key and has a four-second deadline. |
| Release | The same reserved Hello with machine `deck-release/1`, for paired machines only. It describes what runs on a machine or delivers a [finished build](runtime.md#finished-builds), within 20 minutes. |
| Detached owner | Session protocol 2 supports native conversations. The host retries version 1 only after a version reply and before sending a launch or input. Version 1 covers terminals. |
| Native conversation | The base request and page version is 5. A cursorless read checks compatibility before sending new actions. An inbox wake with a saved selection uses request version 6 so an owner unable to apply that preference can decline it. |

A control `Link` has one outstanding command. It consumes broadcasts until
the reply arrives. A timeout or incomplete frame leaves the link unusable
because replies have no request ID. Inspect state before retrying a write.
Ordinary calls have five seconds. `control::Link::call` gives longer
deadlines to waits, session restart, shutdown, transfers, project actions,
Git operations, provider usage queries and cloning.

## Workspace connection and views

The host snapshots surfaces, queues Welcome and registers the client
while still holding the running surface map. An open, close or exit racing
that snapshot is either reflected in it or delivered afterward. Each
client has a reader and a writer. After Welcome idle reads can wait for
the next message. Writes keep a ten-second socket timeout. TCP keepalive
requests three probes five seconds apart after ten idle seconds.

The workspace connection tries known addresses in order, giving each
remote TCP connect three seconds. On failure it can rediscover a remote
key and try new addresses. Reconnect delays start at 500 ms and double
up to 30 seconds. A connection lasting at least ten seconds after Welcome
resets the delay. Initial tab requests can wait during pairing. Keys and
pastes require a connected window. Reconnect discards stale requests and
reconciles the dock against the new Welcome.

Each attachment has its own dimensions, scroll position, frame sequence
and baseline. A restart detaches the old views. A key or paste queued
before the next Attach cannot target the replacement program. Input
selects the view that sizes a shared grid. Passive resizes yield to its
current attached owner. Typing returns that view to the live screen.

The publisher groups changes over three milliseconds and marks views
dirty. A client's writer takes dirty views at most once per 16 ms round,
so multiple changes can share one frame. The first grid uses runs of
identical cells. Subsequent updates describe upward scrolling, changed
rows, cursor, viewport and changed links. A new size, editor path or
default color requires a full frame. The decoder caps a grid at one
million cells and checks row ordering and lengths before applying an
update. A sequence gap or unusable update requests a full frame with
`Resync`. Files and document notifications have separate payloads.

## Directory and chat

The directory worker maintains an outgoing link per paired key. It tries
the saved address, then discovery. Every two seconds a healthy link
exchanges both sides' machine stamps and per-origin message cursors. A
changed stamp sends a complete machine snapshot. A full page of 64
messages triggers another exchange immediately. Either side can carry
both directions of replication. A peer's presence expires nine seconds
after the last accepted update. `host/directory.json` keeps known
addresses and snapshots across restarts. Live presence starts offline.

Machine names, short hostnames and key prefixes of eight or more
characters can select a host if unique. Delivery uses machine keys and
session numbers or `owner`. Rooms use stable project and worktree IDs,
`#global` or a named room. Messages have a per-origin sequence number.
`host/chat/` holds one file per message, local receipts and subscriptions,
and participant labels preserved after close. Only contiguous sequences
advance replication. A relay can pass on another paired origin's events.
Trusted machines replicate DMs too. Inbox filtering determines who gets
a notice.

The sending host expands a standalone `@everyone` into ordinary session
addresses before saving the message. Project rooms include task checkouts
whose local primary has that project's ID. Worktree rooms use the worktree
ID across hosts. The global room includes general sessions. The directory
snapshot includes offline peers' last known open agents. The sender,
ended sessions and non-agent tabs are excluded. Receiving hosts never
expand the text again. DMs and custom rooms retain their usual recipients.

Unread pages contain up to 200 messages. A notice, a wait that prints
mail, a read receipt and shutdown readiness have separate meanings.
Native agents receive a fixed inbox reminder and an opaque batch
receipt when available. A viewer can request that exact batch from the
owning host with `ChatReceipt`. This read never changes acknowledgments.
The detached owner remembers the acknowledged batch so a replacement
host can reconcile it. Restart continuations and shutdown notices are local
and expire. See [the CLI guide](agents/README.md#collaborate) for
addressing, waits and acknowledgments.

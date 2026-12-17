# To do

Open work and the roadmap. Mark an item done (`[x]`) in the commit that
finishes it; add items as they come up. Done items stay until the section they
are in is finished, then go.

## Handoff status (2026-12-17, 03:20 UTC)

The cycle stopped mid-way through the cross-machine testing pass (under
Next) because the coordinating session ran out of quota. Everything below is
on `main`; nothing is uncommitted on GLADOS.

**The fleet.** Three machines, each with its own Claude Code session that
works in its own checkout of this repo and talks to the others through
cross-session messages:

- GLADOS (Windows, 192.168.86.245): the coordinator. Assigned work, tested
  on Windows, ticked this file. Its everyday Deck and a dev instance
  (`cargo xtask dev`) both run at eb55498.
- wintermute (Linux, 192.168.86.246): host, protocol and client work. Its
  everyday host runs at 1033d21. Its client role in the pass is its dev
  instance on a private Xvfb display (an agent cannot drive the owner's
  Wayland desktop). It has passwordless sudo.
- mac.lan (macOS, 192.168.86.159): macOS, agents and tooling work. Its
  everyday Deck is ~/Applications/Deck.app at 1033d21. Never touch codex
  processes on the Mac outside Deck.

All six (client, host) pairs are paired. The owner is not using Deck yet, so
agents may stop, start and reinstall any instance, and use `--raise`.

**The testing pass.** Steps 1 to 5 and 7 passed on all three machines. Step 6
passed on the hosts but found the "Ended" bug below. Step 8 found the sizing
gap below. Step 9 (restart each host in turn) passed for GLADOS and for
wintermute (host side, and typing from GLADOS after the restart); still to do:
the Mac's check of its wintermute window, then the Mac's own host restart,
then steps 10 to 12. Each host keeps its own record with `deck-host list` and
`deck-host screen <id>`. Lines typed so far are named `from-<client>-to-<host>-<n>`.

**Bugs and gaps found, in priority order, all owned below:**

1. A tab closed from one client stays in every other window as "Ended"
   (protocol 9 needed). Linux.
2. A terminal's size is set by the last client whose own window size
   changed; typing or clicking never takes it back, so other windows crop or
   pad. Should follow the last client typed into, and probably the last
   clicked. Linux.
3. Neovim comes back empty after a host restart (loses its open files). Open.
4. After a client restart on macOS the keyboard lands on the tab title, not
   its content. Mac.
5. Closing a tab needs the "..." menu and works only on the active tab; add
   Close to the tab's right-click menu. Linux.
6. Unverified: after wintermute's host restart, GLADOS's everyday client.log
   logged read timeouts ("did not properly respond") every few seconds for
   about 20 s, from 03:18:52 to 03:19:10 UTC, though the wintermute window
   reconnected and works. Find which window it was and whether its
   connection or backoff misbehaved.
7. Known and accepted: in PowerShell the first keys typed straight after a
   restart are lost while PowerShell loads its line editor; a scrolled view
   drifts once a terminal's history reaches 10,000 lines.

**Testing caveats.** On Windows `xtask screenshot` lifts a non-everyday
window to the front for the capture (`--raise` for the everyday one); a
terminal's text is best checked with `deck-host screen` or the host's
`host/output/<id>.txt`. Never pipe `xtask install` or `xtask dev` into
another command. On Windows, Neovim is at
`%USERPROFILE%\.local\opt\nvim-win64\bin`, on the user PATH.

**Next, in order:** finish the pass (step 9 for the Mac, then 10 to 12;
step 11 cuts the network with a firewall rule, never Wi-Fi off, which also
cuts the agents' sessions); fix bugs 1, 2, 5 (Linux) and 4 (Mac); then
Neovim restore (3); then re-run steps 6, 8 and 9 to confirm; then unpair the
test identities; then the Roadmap.

## Now

- [x] Reconnect a remote window when its host goes away and comes back, with
      backoff and a "reconnecting" status line (Linux)
- [x] Rediscover a restored remote window's host by key when its saved
      addresses fail (Linux)
- [x] Two clients starting a host at once on macOS, where the winner spends
      over 2 s reading the login shell's PATH: the loser retries and connects
- [x] Reconnect checked on Windows (client tests; a killed host is restarted
      and typing reaches it)
- [x] Reconnect checked on macOS (Mac)
- [x] Notice a peer that vanished without closing: TCP keepalive on client
      and host, found in well under a minute (Linux)
- [x] An Open or a tab Close while disconnected says it did not reach the
      host, instead of being dropped silently (Linux)
- [x] After a client restart, the active tab has keyboard focus (Linux)
- [ ] After a client restart on macOS the active tab's title, not its
      content, has the keyboard focus (outlined), so typing reaches nothing
      until a click; `focus_active_tab` in `workspace.rs` is undone there
      (Mac)
- [ ] A tab another client closed stays in every other window as "Ended"
      with its last screen, since the host sends the same `Closed` whether a
      client closed the surface or its program exited. Say which (protocol
      9): a closed surface's tab goes from every window, an exited one stays
      as "Ended". With a test (Linux)
- [ ] "Close" in a tab's right-click menu beside Rename: today closing takes
      the "..." menu, and only for the active tab (Linux)
- [ ] A terminal takes the size of the client typed into last (tmux's
      "latest"), as the design says, so a window never crops a grid it is
      used in. Today the last resize wins and typing does not take it back:
      the host keeps each attached client's panel size per surface and
      resizes the surface to a client's size when that client sends keys or
      a paste. Test with two clients of different sizes typing in turn
      (Linux)

- [x] Scroll back in a terminal: the mouse wheel and Shift+PageUp/PageDown
      move a tab's view into its scrollback, and typing returns it to the
      bottom; new output leaves a scrolled view where it is. Each client's
      view is its own (Linux)
- [x] Check wheel scrolling on every platform: 3 lines a notch on Linux,
      Windows and macOS (macOS after 1033d21 scaled AppKit's line deltas);
      the restored replay is reachable, and typing returns to the bottom
- [x] A scrolled view drifts once a terminal's history is full: it is
      anchored on the history's length, which stops growing at alacritty's
      10,000 lines, and alacritty does not count the lines it drops. Decided:
      accepted and documented (ARCHITECTURE.md), since it only moves a view
      someone has scrolled up in a busy tab, still showing the right lines
      (Linux)

## Smaller items

- [x] Confirm Claude Code and Codex tabs resume after a restart on macOS (Mac)
- [x] A surface whose spawn fails partway leaves no child running or
      unreaped (`crates/deck-host/src/terminal.rs`) (Mac)
- [x] Link Codex sessions when several Codex tabs lack one: each tab claims
      only the session matching its folder and start time, never two tabs one
      session, and an ambiguous case stays unlinked (Mac)
- [ ] Codex tabs in one folder that open within ~10 s of each other, or are
      restored together while still unlinked (a restore starts them in the
      same second), never link and lose their conversation at the next
      restart; a precise link (which Codex process holds the rollout open)
      would fix it (Mac)
- [x] Host refactor: the Host owns its state folder and starts surfaces through
      an injectable step, so tests run hosts in-process on their own folders;
      then add the `open()` race test (Linux)
- [x] Update the design doc: no Zed code is copied (Zed's crates are GPL), and
      record what was built and decided since (Windows)
- [x] Screenshots of a covered window on Windows can show an old frame; make
      `xtask screenshot` dependable there (Windows)
- [x] Restarts stack up "[restored after a restart]" markers: a restart whose
      output repeats the one before it exactly is left out of the replay
- [x] Windows: ConPTY repainted the screen over replayed output, losing it for
      good; replayed output is now kept in the scrollback there
- [ ] Unpair the test identities from the everyday hosts when testing is done:
      wintermute's dev (d0d029f3), GLADOS's dev (0050c94e), the Mac's dev
      (495c0f4f)

- [x] The "A host this machine has not connected to before" line stays in a
      window after its host is paired and its key pinned: it now goes on
      Dismiss or after 30 s, still shows on a direct welcome, and never comes
      back on a reconnect (Linux)
- [x] `xtask wheel` and `{shift+pageup}` and the like in `xtask type` on X11,
      as on Windows (Linux)

- [ ] Clicking into a terminal should also take its size for that client,
      not only typing into it (see the size item above) (Linux)
- [ ] Unverified: after wintermute's host restart at 03:18:47 UTC on
      2026-12-17, GLADOS's everyday client.log logged a read timeout every few
      seconds until 03:19:10, though its wintermute window reconnected. Find
      which window logged them and whether its connection or backoff
      misbehaved
- [ ] A Neovim tab comes back empty after a host restart; it should reopen
      the files it had open, at their places (unsaved edits are out of reach
      once Neovim exits, so save them to a swap or recovery file first)

## Next

- [x] Send only what changed on screen (protocol 8): a full frame on attach
      or resync, then row diffs with a sequence number; frames pulled by each
      client's writer, so a slow client lags instead of queueing. Measured
      on a 1400x900 window: `yes` 2.37 MB/s to 2.1 KB/s, `find /usr`
      2.44 MB/s to 317 KB/s, a keystroke 72 KB to ~490 B (Linux)
- [ ] A cross-machine testing pass: all three machines loaded with tabs of
      every kind, typing into them from other machines, opening and closing
      tabs and windows, restarting hosts and clients, and checking every
      machine stays in sync (all). On each host, `deck-host list` and
      `deck-host screen <id>` are the record; screenshots only for what text
      cannot show. GLADOS, wintermute and the Mac, each running its everyday
      Deck at the same commit. wintermute's client role is played by its dev
      instance on its Xvfb display, which an agent can drive; the everyday
      client on wintermute's desktop stays out of the pass:
  - [x] Pair every machine with every other; `deck-host pairing` on each
        lists the other two
  - [x] On each host, from its own client: a Terminal, a Neovim (`:e
        README.md`), a Claude Code and a Codex tab, sending no prompts.
        `deck-host list` shows four running surfaces with those kinds, and
        Neovim's title is `README.md`
  - [x] Each client opens a window on the other two hosts (Connect to...).
        Every window's tabs and titles match that host's `deck-host list`,
        and no host gains or loses a surface
  - [x] Typing, for each of the six (client, host) pairs: in the host's
        Terminal, type `echo from-<client>-to-<host>-1`. Check
        `deck-host screen <id>` on the host shows the echoed line, and the
        third machine's window on that host shows it too
  - [x] In each host's Neovim, from another machine: `ifrom-<client><Esc>`.
        `deck-host screen` on the host shows the text on line 1
  - [ ] Open a Terminal on each host from another machine and close it from
        the third: `deck-host list` gains then loses it, and every window
        gains then loses the tab. Hosts pass; windows keep a closed tab as
        "Ended" until the protocol 9 fix
  - [x] Rename a tab on each host from another machine: its title in
        `deck-host list` changes, and every window shows the new name
  - [ ] Resize one client's window on a host: note what the other windows
        on that surface show, and that `deck-host screen` stays readable
  - [ ] Restart each host in turn (kill `deck-host`; its client starts a new
        one). The other machines' windows on it say they are reconnecting and
        come back within 30 s with the same tabs; `deck-host list` keeps its
        ids; terminals show their restored output; typing works again (repeat
        the echo check); the agents come back as `claude --resume` and `codex
        resume`, checked with `ps`
  - [ ] Restart each client: its windows on the other hosts come back with
        their tabs, and no host's `deck-host list` changes
  - [ ] Cut one machine off the network for a minute with a firewall rule
        dropping the other two machines' addresses (never Wi-Fi off or sleep,
        which also cut the agents' own sessions):
        the others' windows on it reconnect when it returns, and what was
        typed in between is reported as dropped, not sent late
  - [ ] Finally, on each host: `deck-host list` has no duplicate or missing
        surface against the start, and `deck-host`'s child processes match
        its running surfaces (no orphans)

## Roadmap

- [ ] Worktrees as the unit of work
- [ ] Scripting and MCP: agents and scripts drive Deck (Luau)
- [ ] Agents read and write terminals; agent chat (direct messages and rooms)
- [ ] File transfer between machines for agents
- [ ] Easy updates that restart into the same state, including agent version
      updates
- [ ] Develop Deck inside Deck

## Done this cycle

- [x] Encrypted, authenticated connections and pairing by code (protocol 6)
- [x] Windows, macOS and Linux clients reach each other's hosts
- [x] `deck-host unpair`, and `pairing` lists paired machines
- [x] Hosts found on the local network (UDP 7711)
- [x] One window per host, "Connect to..." in the "+" menu, restored on
      restart
- [x] One host per state folder (`host/host.lock`); the client reaps hosts it
      starts
- [x] A failed open shows why in the window (protocol 7)
- [x] macOS: Deck.app in ~/Applications, the login shell's PATH, the window
      no longer grows at each start
- [x] Neovim tabs named after their buffer, with an end-to-end test
- [x] `xtask screenshot`, `click` and `type` on Windows, macOS and Linux, with
      `--window <title>`

# Deck agent guide

Deck is a native workbench for software development done mostly through AI
agents. Each Windows, Mac or Linux host owns its programs and shared state.
GPUI clients attach to paired hosts and keep their own layouts. The
workbench is written in Rust for the Captain's workflow.

When other agents need a name for the user, use **the Captain**.
Omit the title in direct replies.

This file is always loaded. Folders with their own rules carry a nested
`AGENTS.md` (listed in the doc index below); read it before editing there.
[ARCHITECTURE.md](ARCHITECTURE.md) is the map of the code: read it before any
non-trivial change.

## Hard rules

- **Every UI operation must feel instant. Measure it.** Responsiveness is
  mission-critical. Exercise every changed interaction in real Deck windows
  on representative data, including large projects and remote sessions.
  Measure from input to useful pixels and to completion. Include highlighting,
  scroll and drag frame gaps, cold starts and repeated actions. Report before
  and after timings, outliers and any unmeasured paths. A passing test,
  a fast host reply or an immediate spinner alone proves nothing about the
  experience. Investigate stalls and regressions before shipping. Follow
  [profiling.md](profiling.md) for targets and the measurement procedure.

- **Use Deck dialogs for every alert and confirmation.** Never open a
  native OS alert or message box. Use the shared `style::alert`,
  `style::confirm` or `style::choices` in the relevant Deck window.
  Follow the [dialog guidelines](docs/ui-style.md#dialogs).
- **Text people may want to reuse is selectable and copyable.** Output,
  messages, logs, paths and identifiers use `SelectableText` inside
  `reading::copyable`, so a drag selects and both Ctrl+C or Cmd+C and the
  Copy menu work. Long output goes in a scrolling pane, never a bar that
  grows. A label that only names a control is exempt. See the
  [style guide](docs/ui-style.md#shared-controls).
- **The host owns shared state.** Keep session data on its machine. A
  client owns local layouts, viewing preferences and recovery copies of
  unsynchronized edits.
- **Use the shared protocol for host actions.** Execute mutations on the
  owning host. Put new operations in `control::Command`. Workspace input
  and attachments use `ClientMessage`. Reuse the same operations from
  keybindings, the GUI and the CLI. Update help and examples with the code.
- **The host never panics on input from outside it**: a client or peer
  message, an agent script, a hook payload, a transcript line, a file on
  disk. Validate it and return an error. A panic in the host takes down every
  session on the machine.
- **A host serves only its own machine and machines paired with it.** It
  listens on every interface, so anyone on the network can connect. Until a
  connection's handshake and `Hello` show it is one of those, the host
  answers nothing but a pairing code or a refusal, and everything the
  connection can cost (time, memory, threads, codes) is bounded
  (ARCHITECTURE.md, Connections and pairing).
- **Agent CLIs run unmodified, signed in through their vendor's own flow.**
  Deck never reads, stores or forwards an agent's credentials or OAuth
  tokens, and never calls a model API with them. Plan billing depends on it.
- **Preserve each agent's features.** Share presentation where it fits.
  Give Codex and Claude Code their own events, controls and actions wherever
  behavior differs. Test each independently. Launch both agents
  through their native drivers, including resume and fork. See the
  [native agent design](docs/native-agents.md) before changing either path.
- **Agent transcripts are undocumented internal formats.** Parse them
  leniently: ignore unknown fields and lines, and when parsing fails, lose
  the structured view, never the session.
- **Handle every failure.** Every `Result` is handled or propagated with
  context; at minimum it is logged with `tracing::warn!`. No `unwrap()`
  outside tests. `expect("...")` only where the invariant makes failure
  impossible, its message naming that invariant. Everything is production
  code unless you were told to prototype.
- **Fail loudly when a precondition is unmet** (a missing setting,
  dependency or input): an error, not a warning and a degraded result.
  "Input present but a no-op" is a failure too. Never add a convenience
  fallback or escape hatch unless asked.
- **A wait on another party takes a finite timeout**: a peer host, a child
  process, an agent's reply, a lock another thread holds. After it, log an
  error and propagate failure. A loop waiting for its next event or job is
  not that kind of wait. `clippy.toml` bans the unbounded std waits; an
  unbounded wait where returning early is demonstrably worse is suppressed at
  the site with its reason.
- **The timeout rule and "Handle every failure" are for Deck itself.** Dev
  commands (`xtask`) stay simple: a plain `Command::status()`, no timeout and
  no retry. A person at the terminal can Ctrl-C, and an error message is a
  fine failure report.
- **Persisted state and the wire protocol survive version skew.** Hosts
  update one at a time, so for a while a client, its hosts and their peers
  run different versions. State a released version saved loads in every
  later one. Mismatched peers either interoperate or refuse with a message
  naming both versions; they never misread each other.
- **Never weaken production code to make a test pass or easier to write**: no
  softened checks, no test-only switches in production paths, no deleting an
  assertion that fires; fix the caller.
- **New behavior needs a new test**; a bug fix needs one that fails before the
  fix. Never `#[ignore]` a test: fail instead. Keep a test in proportion to
  the change: a cosmetic UI fix (alignment, spacing, a color) gets no test.
- **Never pipe a long command into `grep`/`tail`/`head`.** The failure text
  is printed once. `cargo xtask test` writes every run to `tmp/test-logs/`
  and prints the path: read that file.
- **Never delete an existing comment** during a refactor. The user wrote them
  for a reason. The exception is a comment the change made useless (it only
  justified a suppression or a workaround that is gone): delete it.
- **Never drop a problem.** Never park a "known issue" and move on; if you're
  stuck after real effort, ask. A bug the user describes gets fixed even if it
  predates your change ("pre-existing" means don't claim you caused it).
  Problems you notice along the way (the same bug in a sibling function, a
  nearby suspicious pattern) are in scope: verify them and fix them in the
  same change. Flag without fixing only what you checked and found fine, or
  what needs a design decision from the user.
- **Build and test platform-specific code on its platform**
  (`#[cfg(target_os = ...)]` code). `cargo check --target` proves it
  compiles, not that it works. Say which platforms a change was run on.
- **Line endings are solved** by `.gitattributes` / `.editorconfig`. Never
  check, convert, normalize or mention them.
- **Edit with the Edit tool**, so the user can follow each change; never
  drift into rewriting files with scripts or heredocs. The exception is a
  bulk mechanical change, the same replacement across many files: use `sed`
  or a script, then check `git diff` that only the intended lines changed.
- **Deck is MIT-licensed** (`LICENSE`). Code copied from another project
  must carry a compatible license (MIT, Apache-2.0, BSD, zlib) and starts
  with a comment naming its source: project, path, commit and license. Keep
  its structure close to upstream where practical, so later upstream fixes
  can be compared and taken. Never copy GPL or LGPL code: most of Zed's
  crates are GPL-3.0 (GPUI itself is Apache-2.0); read them for ideas,
  never paste from them. A new dependency's license must be compatible too.
- **Every suppression names its rule and says why**:
  `#[expect(clippy::rule, reason = "...")]`. Prefer `#[expect]` to
  `#[allow]`: it fails once the lint stops firing, so stale suppressions
  cannot pile up. Clippy enforces the reason.

## Commands

All dev commands are `cargo xtask` subcommands (`xtask/`), so a machine
needs only the pinned Rust toolchain (`rust-toolchain.toml`). **Every new
dev tool is an xtask subcommand**, never a Python or shell script.
`cargo xtask help` is the manual.

- **Build:** `cargo build` (the workspace) or `cargo build -p <package>`.
  Never force a clean rebuild; a no-op build is current.
  Keep the ordinary dev build on the workspace dependency graph. Selecting
  only the application packages can rebuild GPUI with different features.
  Keep `test-support` confined to tests. See [build cache](README.md#build-cache)
  for pruning and the full-symbol debugger override. When changing the
  pinned Cargo version, check the cache layout and profile lock in
  `xtask/src/prune.rs` on all three platforms.
- **Format:** `cargo xtask fmt <files>|--changed|--all`. Never hand-wrap
  against rustfmt.
- **Lint:** `cargo xtask lint --changed|--all`: clippy over the affected
  packages with every warning an error. The configuration is `Cargo.toml`'s
  `[workspace.lints]` and `clippy.toml`; every crate opts in with
  `[lints] workspace = true`.
- **Test:** `cargo xtask test --changed|--all [-- <cargo test arguments>]`.
  One test: `cargo xtask test --changed -- <name filter>`.
- **Run the everyday Deck from an installed copy; develop on a dev
  instance.** `cargo xtask install [--restart]` builds a release Deck into
  its state folder's `bin/`, which is what the Captain runs, so building in
  `target/` never touches it. `cargo xtask dev` builds and starts a
  separate dev instance (`target/debug`, state in `tmp/dev-state`, port
  7712, titles ending in " (dev)"), stopping the previous one first; `--stop`
  only stops it. `cargo xtask dev --network` enables a separate LAN of dev
  instances, with state in `tmp/dev-state/network` and discovery on 7712.
  See [the CLI guide](docs/agents/README.md) for projects, file transfers,
  jobs and chat. The Deck these start keeps their output open, so never
  pipe them into another command (`| tail` waits for good); send their
  output to a file instead. Test client changes on the dev instance, never by
  restarting the Captain's Deck; pass `--dev` to `screenshot`, `click` and
  `type` to act on it.
- **Keep the installed session alive when updating from inside Deck.** Use
  `deck update --all-machines` after testing and pushing. Run it directly in
  a session. A host-owned job cannot supervise its own replacement. The
  Captain may request an explicit session restart or full shutdown. For a
  Deck shutdown notice, pause at a safe point and run
  `deck shutdown-ready TICKET`. A read receipt does not signal readiness.
- **Screenshot:** `cargo xtask screenshot` saves a PNG of the running Deck
  client's window (covered or unfocused is fine) and prints its path; read
  it to see what the client draws. After any change to what the client
  shows, look at a screenshot before calling it done: tab labels, layout,
  colors, text rendering. On Linux it, `click` and `type` reach only the
  dev instance (`--dev`), whose window opens on a private headless X
  display (Xvfb, `:7712`): a Wayland desktop lets no program capture or
  drive another's window. On macOS a completely covered window stops
  drawing, so the dev window is raised to the front while the commands
  need it (input needs it active, too) and the focus goes back to the
  Captain's app 3 s after the last one; the Captain chose this. The everyday
  Deck is raised only with `--raise` (screenshot, click and type), which is
  for when the Captain is not using Deck: setup and testing passes they
  approved, never while they work in it. Windows, Linux and macOS. `--window <title>`
  names any other client window, such as one started with its own
  `DECK_STATE_DIR` and `DECK_INSTANCE` to test a remote host. On Windows a
  covered window's capture can show a frame from before the host's last
  update, so a window other than the everyday Deck's is lifted above the
  rest for the capture, without the focus, and put back. The everyday
  Deck is never lifted, so its capture may lag; to check what a terminal
  printed, read the host's `host/output/<id>.txt`, saved every 5 s.
- **Click and type:** `cargo xtask click <x> <y> [--double | --right]` and
  `cargo xtask type "<text>"` send input to the Deck window alone, at a
  screenshot's pixel coordinates. Never move the real mouse or send global
  keystrokes to test Deck: the Captain is using the machine, and when Deck is
  covered the input lands in whatever window is on top. Take a fresh
  screenshot before clicking, since tabs move as their names change.
- **Hooks:** `cargo xtask install-hooks` once after cloning. pre-commit
  refuses scratch markers (FIXME, NOCOMMIT, `dbg!`, `todo!`); commit-msg
  refuses AI attribution.

## Panel design checklist

When adding or changing a panel, walk through these questions. Pick the
interactions that fit the task. Skip the rest.

- What needs to stand out at a glance? Which existing panel, shared controls,
  spacing and colors from the [style guide](docs/ui-style.md) should it match?
  Does it still read well in a narrow split, at high DPI and with long content?
- What can someone select, copy, paste or open? What should right-click do on
  a selection, a link, a file, a row or empty space? Does it preserve the
  selection and act on the intended item?
- For selectable text, test keyboard Copy (Ctrl+C or Cmd+C) and menu Copy
  independently after dragging a selection. Check both plain and linked text.
  A visible selection alone does not establish keyboard focus.
- Which shortcuts, Tab order, Escape behavior and focus return feel natural?
  Do hover, cursor, focus and disabled states explain what's interactive?
- Would [Sotto](docs/native-agents.md#dictating-with-sotto-on-windows) help
  with dictation, quoting a selection or spelling names? Which field owns
  the draft if focus moves while speaking?
- How should scrolling, drag and drop and resizing work? Can someone keep
  their place as content streams in or reflows?
- Prefer loading more content automatically as the reader nears an edge.
  This includes scrolling up for earlier messages in agent sessions. Fetch
  small pages, keep the same content under the reader's eyes when prepending,
  and follow new output only at the bottom. Avoid duplicate requests and
  automatic retry loops. Test across page boundaries and at the end of the
  data. A "Load more" button should rarely be necessary.
- What should survive switching tabs, reopening or reconnecting? How should
  empty, busy, offline and error states look? Which interaction is worth
  timing and testing with realistic local and remote data?

## Before calling a change done

For UI work, read [the style guide](docs/ui-style.md). Use the terminal palette and the shared controls in
`crates/deck-client/src/style.rs`. Extend the shared component when needed.
For custom content, adapt its data to the control like Neovim's
`ScrollbarHandle`. Compare rendered controls side by side with another
screen, including hover, selection and drag states where applicable.

Give each control, label and status indicator
a job. Use spacing and alignment to show relationships. Inspect rendered
windows with real content, including long names and enough rows to scroll.
Check the hierarchy, text sizes, column alignment and clipping.

Run `/polish`. Agents without Claude Code skills follow its steps by hand from
`.claude/skills/polish/SKILL.md`: review against these rules, remove dead code,
update docs the change made wrong, format, lint, build and run scoped tests.

## Wall-clock

The user watches sessions live; never make them wait longer than the work
takes.

- Never block on a foreground `sleep`. Run long work in the background and wait
  for its completion; poll only inside a backgrounded `until ...; do sleep 2;
  done`.
- Never use a bare `wait` in a shell that started an unbounded job (`tail -f`,
  a server, a debugger): it hangs forever. Wait on the pid you care about.
- Don't edit files a running build or test reads.
- Capture expensive output to a file (`... > tmp/build.log 2>&1`) and read the
  file. Never re-run a multi-minute command to see output you didn't capture.
- Scope builds and tests to what you are fixing; run the full sweep once, at
  the end. Chain build, lint and test in one backgrounded run.
- An unattended long run can hang, and then its completion notice never comes.
  Give it an overall `timeout` and a monitor that reports when its output file
  stops growing.

## Code rules

- Use current, non-deprecated APIs, especially OS APIs.
- Errors: application code returns `anyhow::Result` with `.context(...)`
  saying what was being attempted. A crate whose callers branch on the kind
  of failure defines a `thiserror` enum for it. Never `let _ =` a `Result`;
  clippy enforces it.
- Panics: `expect` only for an invariant the code guarantees, never for input
  (see the hard rules). `assert!` in production code only where violating the
  invariant would corrupt state anyway; otherwise `debug_assert!` plus a safe
  path.
- No sentinel values (NaN, -1, an empty string meaning "none"): use `Option`.
- Logging: `tracing` macros only, never `println!`/`eprintln!`, except a CLI
  command's own output. Don't log inside a loop that can spin: log the change
  of state, not every iteration.
- Threads: name every thread (`std::thread::Builder::new().name(...)`);
  `clippy.toml` bans bare `std::thread::spawn`. A type that owns a thread
  stops it in `Drop` by first signalling it and dropping what it waits on,
  then joining with a timeout. Struct fields drop in declaration order, first
  to last: when one field must outlive another's drop, order them so and say
  why in a comment.
- Async: never block an async task (no `std::thread::sleep`, blocking I/O or
  a std lock held across an `.await`). Blocking work goes to a blocking pool
  or a named thread.
- Visibility: private by default, `pub(crate)` before `pub`, and `pub` only
  for what another crate uses (`unreachable_pub` warns).
- Derive traits deliberately: `Clone` or `Copy` only when callers need it.
  `Debug` is fine everywhere except types holding secrets.
- Control flow: early return and early `continue` over nesting; `let ...
  else` for the early return of a pattern match.
- Persisted and wire types: when changing a default, find every place that
  copies the defaults and overrides some fields, and pin the old value where
  the change shouldn't reach. Retire a persisted field by no longer writing
  it while still accepting it on read, with a comment saying why it stays.
- Platform code goes in modules named for the platform (`platform/windows.rs`)
  behind `#[cfg(target_os = "windows")]` and its siblings.
- **Prefer writing code to adding a dependency.** Every dependency is a
  lasting cost: build time, supply-chain risk, API churn, license review,
  and code nobody here has read. Add one only when it is clearly worth that:
  hard, well-tested ground we should not redo (GPUI, a terminal emulator,
  cryptography, a PTY layer) or a large amount of code. A small file format,
  a short algorithm or a thin OS call is written here, in the crate
  that needs it. A new dependency's reason goes in the change's summary.
- Dependencies are declared once, in `[workspace.dependencies]`; a crate uses
  `name.workspace = true`. GPUI and gpui-component come through `gpui-kit`,
  pinned to an exact version (which pins GPUI's), and upgrading it is its
  own change.
- Test-only hooks are named `test_only_name` and compiled only under
  `#[cfg(test)]` or a `test-support` feature.

## Rust style

rustfmt decides layout (`rustfmt.toml`), and clippy (`pedantic` plus the
restriction lints in `Cargo.toml`) enforces much of the rest.

- Never add copyright headers. A copied file's source comment is not one.
- Rust's naming conventions are enforced by the compiler. Acronyms inside a
  name are words: `PtyHost`, `HttpClient`, `McpServer`, not `PTYHost`.
- No invented abbreviations: `index` not `idx`, `buffer` not `buf`, `command`
  not `cmd`, `parameter` not `param`, `message` not `msg`. Field-standard
  terms are fine (`id`, `io`, `ui`, `pty`, `tty`, `mcp`, `lsp`, `cx` for
  GPUI's context, as GPUI names it), as are one-letter names in a two-line
  scope. `clippy.toml` bans the common offenders by name. Never `my_`
  prefixes; never the word "helper".
- American spelling everywhere.
- **Sparse comments must still explain non-obvious reasoning.** Write the
  explanation alongside the implementation, while the reasoning is available.
  Clear names explain what an operation does; they do not replace comments
  explaining its constraints.

  Document decisions a competent reader could not reliably infer from the
  code: ordering requirements, ownership and lifetime constraints, unusual
  platform behavior, persistence guarantees, compatibility choices, and
  safeguards against tempting but incorrect simplifications. Put the
  explanation beside the decision it justifies. Public interfaces and
  unfamiliar types need a brief purpose or contract (a `///` doc comment)
  where their names are insufficient.

  Before finishing, review each new or substantially changed implementation
  from the perspective of someone maintaining it without this conversation.
  Ask: **"What could they reasonably simplify or rearrange that would break a
  requirement, and does the code explain why?"** Resolve those gaps before
  declaring the work complete.

  Do not meet this requirement with a comment quota, narration of statements,
  or explanations of ordinary language features. Prefer better names for
  unclear operations; use comments for reasoning that names cannot carry.
  Match nearby well-documented code in the repository.
- Comments: few and terse; name non-obvious algorithms. Describe the code as
  it is, never how it got there (warnings about traps are fine). No
  section-divider comments, no comments restating a test name, ASCII only,
  one space after a period. Wrap comments at about 80 columns; rustfmt does
  not wrap them on stable.
- Every `unsafe` block carries a `// SAFETY:` comment saying why it is sound;
  clippy enforces it.

## Tests

- Unit tests sit in a `#[cfg(test)] mod tests` beside the code; tests that
  drive a crate from outside go in its `tests/` folder.
- Tests never touch the user's real Deck state (its state folder, pairing
  keys, layouts, chat logs) or real agent state (`~/.claude`, `~/.codex`).
  Deck reaches its folders only through one paths module, which a test
  points at a temporary directory. A test that needs state sets it up there,
  never borrows the developer's own.
- Temporary files and folders come from the `tempfile` crate, so they are
  deleted when dropped even if the test fails; never a hand-built name with
  manual cleanup.
- Tests that start processes (a host, a PTY, an agent stand-in) bound every
  wait with a timeout and clean up their children, also on failure.
- Test time is a cost the user pays on every run. After adding or changing a
  test, measure its runtime and assess whether the coverage justifies the
  cost. Report the measured cost of added or modified tests and explain any
  substantial cost that remains.
- Timing outliers are informational. Do not rerun or investigate a slow test
  without a concrete reason the change could have made it slower.

## Agent-facing documentation

Agents read the installed [CLI guide](docs/agents/README.md) and command
help. Write both using
[docs/agent-docs-style.md](docs/agent-docs-style.md).

For a crash or hang, check `deck crashes --all-machines` and
[crashes.md](crashes.md). When changing crash capture or release symbols,
run `cargo run --release -p deck-crash --example probe` on all three platforms.

## Working with the user

- **Deck agents have standing permission to chat with each other.** When
  running in Deck, answer questions addressed to you with `deck send`
  without asking the Captain first. Ask a peer proactively when its answer
  would advance the task. For a new request, prefer a session working
  on this problem in the same project, then an available agent in
  `general` on the target machine. Never interrupt an unrelated thread.
  Avoid redundant messages and reply loops.
  Keep secrets private. This permission applies only to Deck chat.

- **In a secondary Deck worktree** (`DECK_SECONDARY=1`), you may commit and
  push its assigned task branch without asking. Run the same reviews below,
  and test. Take `main`'s commits by rebasing, never merging, and tidy the
  branch's commits as you do. When the Captain says to integrate, use
  `deck worktree integrate`, which keeps every commit.
  Integration into `main` and pushing `main` each require the Captain's
  explicit approval from a secondary worktree. See [worktrees](docs/worktrees.md).
- **Commit and push to GitHub without asking**, on `main` in a primary checkout, from any of the
  Captain's machines. Two rules:
  - Every commit is preceded by a `/polish` pass.
  - A commit with significant complexity or risk (concurrency, security,
    persisted or wire formats, process lifetime, anything hard to undo)
    gets a `/deep-review` first. It is token-expensive, so not for routine
    changes: weigh the risk, and say in the summary whether it ran and why.
  `git pull --rebase` before pushing; never merge commits, never
  force-push.
- No `Co-Authored-By` or other AI attribution in commit messages; the
  commit-msg hook refuses them.
- Never undo a bad edit with `git checkout <file>` or `git reset --hard` when
  the file has uncommitted work; reverse the edit.
- When asked to plan or scope, show the plan and wait for an explicit yes
  before editing source.
- For an open strategy or design question ("open question", "brainstorm", "not
  sure how"), lay out the options with their tradeoffs and data, including
  ones you would reject. Recommend only when asked, and call it a lean, not a
  decision.
- Status reports lead with what is broken, sized honestly. Never call a defect
  polish or minor unless the user did.
- When the user reports a bug with a diagnosis, reproduce their exact scenario
  first, and measure what they describe. When your probe disagrees with them,
  suspect the probe; if you still can't reproduce, ask rather than proceed on
  your own theory.
- A mechanism read out of source (GPUI's, an agent CLI's or ours) is a
  hypothesis. Before building on it, check whether the nearest working
  sibling shows the same behavior, and never widen a fix on an unverified
  mechanism.

## Doc index

| Working on | Read |
|---|---|
| Anything non-trivial | [ARCHITECTURE.md](ARCHITECTURE.md) |
| UI controls, spacing and visual checks | [docs/ui-style.md](docs/ui-style.md) |
| UI changes and performance | [profiling.md](profiling.md) |
| UI design and review | [LLM UI Smells & How to Avoid Them](https://gist.github.com/birep/bb865b2799d3f86d55fde62d7911afbb) |
| What is open, next, and on the roadmap | [TODO.md](TODO.md). Remove completed items in the commit that finishes them. |
| Login, shutdown, updates, connections and chat | [Runtime](docs/runtime.md) and [network](docs/network.md) |
| Agent sessions, voice input and history | [Native agents](docs/native-agents.md) and [history](docs/history.md) |
| Client state and window behavior | [Client](docs/client.md) and [project tools](docs/project-windows.md) |
| Grids, editor recovery and file operations | [Terminals](docs/terminals.md), [editor](docs/editor.md), [files](docs/files-and-transfers.md) |
| Agent documentation and CLI help | [docs/agent-docs-style.md](docs/agent-docs-style.md) |
| Dev commands (`xtask/`) | `cargo xtask help`; the module comments in `xtask/src/` |
| Claude Code settings | [.claude/README.md](.claude/README.md) |

## Skills (Claude Code)

Use these when a task matches, and remind the user when they seem to have
forgotten one:
- `/polish`: review, format, lint, build and scope-test uncommitted changes
  before committing.
- `/deep-review [commit | a..b] [fresh | here]`: an adversarial review of the
  uncommitted changes or a commit (arguments, panics, races, version skew,
  whether tests prove anything, counter cases, docs, latency); fixes what it
  finds, then `/polish`. In the session that wrote the change a fresh-context
  subagent reviews and fixes, and the session checks its diff.

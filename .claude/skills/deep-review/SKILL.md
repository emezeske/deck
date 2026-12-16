---
name: deep-review
description: Extremely deep code review of the uncommitted changes or of a given commit or range - read the change and the code around it, check every argument, hunt for panics, races, version skew and tests that prove less than they claim, run counter cases, fix what is found, then /polish. In a session that wrote the change it hands the review and fixes to a fresh-context subagent, then checks its diff.
argument-hint: "[commit | a..b] [fresh | here]"
disable-model-invocation: true
---

# Deck Deep Review

A slow, adversarial review that picks a change apart. It is the step before
`/polish`, not a replacement for it: polish checks the diff against the rules,
this checks whether the change is right. The invocation is the permission to
fix; stop only for a genuine design decision.

## Arguments

- **Target.** Nothing: the uncommitted changes (staged, unstaged and
  untracked). A commit (`abc123`, `HEAD~2`): that commit. A range (`a..b`):
  every commit in it.
- **Mode.** `fresh` hands the review to a subagent that has none of this
  session's context. `here` reviews in this session. Without either: `fresh`
  if this session wrote or discussed the change (its reasoning would anchor
  the review), `here` if the session is new.

## Scope the target

```bash
git status
git diff HEAD --stat        # uncommitted target; plus untracked files
git show --stat <commit>    # commit target
git log --oneline <a>..<b>  # range target
```

For a commit or range, also check `git log <commit>..HEAD -- <files>`: if a
later commit touched the same code, review the code as it is now, and say
which findings already got fixed downstream. Fixes land as uncommitted
changes on top of HEAD; never amend or commit (AGENTS.md, Working with the
user). If the tree already holds unrelated uncommitted work, name it to the
user before editing, so the fixes stay tellable apart from it.

## The review

This is the brief, whether this session follows it or hands it to a
subagent. Read AGENTS.md, ARCHITECTURE.md, the nested `AGENTS.md` of every
folder the change touches and the docs the doc index names for that area.

1. **Read everything the change touches, and its surroundings.** Every
   changed file in full, not the hunks; the callers and callees of every
   changed function; the design doc the change implements, if any; sibling
   code that does the same job. Understand the code well enough to have
   written the change yourself.
2. **Check every argument.** Each comment, commit message, design note and
   doc claim the change makes: is it true? Is the reasoning sound, are the
   numbers measured, does the code do what its comment says?
3. **Check the code makes sense.**
   - Panics: `unwrap`, `expect`, indexing, slicing, integer overflow and
     division, `RefCell` borrows. Can input from outside the host (a client,
     a peer, a script, a hook, a transcript, a file) reach any of them?
   - `unsafe`: is each `SAFETY` comment true, and does the block stay sound
     under every caller?
   - Concurrency: data races through interior mutability, lock ordering and
     deadlocks, a lock or blocking call held across an `.await`, cancellation
     (a future dropped mid-way leaving state half-updated), a lost wake-up.
   - Lifetimes of processes and threads: who stops and joins each one, drop
     order, children left running when the host or a test exits.
   - Error paths: unhandled, swallowed, or untested.
   - Edge inputs: empty, zero, maximum, Unicode and wide characters in
     terminal text, paths with spaces or non-ASCII bytes, a host that
     disconnects mid-operation, a session that ends while a script acts on
     it.
4. **Check version skew.** Hosts update one at a time. For every persisted or
   wire type the change touches: does state saved by the previous release
   still load? Does an older client, host or peer still read the new
   messages correctly, or refuse with a clear message? Could a field be
   silently misread?
5. **Check the tests prove what we think they prove.** For each new or
   changed test: would it fail if the code were wrong? Mentally (or actually)
   break the code under test and see whether the test notices. Look for
   assertions that cannot fail, fixtures that skip the interesting path,
   timeouts long enough to hide a hang, and behavior the change added that no
   test reaches.
6. **Run counter cases.** Write probes that try to break the change: the
   input the author did not think of, the interleaving that races, the
   message from a peer one version behind. Throwaway probes go in `tmp/`; a
   counter case that exposes a bug becomes the regression test for its fix
   (AGENTS.md: a bug fix needs a test that fails before the fix).
7. **Look for excess.** Anything overly complex for the job, dead code,
   leftover scaffolding, duplication of something that already exists in the
   tree, abstractions with one caller, a new dependency that a few lines
   would replace.
8. **Docs.** Every doc the change made wrong, and every doc it should have
   updated but did not (ARCHITECTURE.md, AGENTS.md files, the agent-facing
   script docs and MCP descriptions). Name anything the design doc now
   describes wrongly; it lives outside the repo.
9. **Latency and cost.** Deck exists to feel instant. Anything on the input or
   drawing path: work per frame or per keystroke, allocation in a hot loop,
   a round trip to the host where none was needed, a full redraw where a
   partial one would do, a `git` or other process started per event. Agents
   bill against a quota, so also anything that wakes agents or sends them
   text more than needed. When a regression is plausible, measure it rather
   than guess, and give the number.
10. **Obvious errors.** Typos in names and strings, copy-paste slips, wrong
    units, an off-by-one, a swapped argument, a stale comment.

Size every finding honestly (AGENTS.md: status reports lead with what is
broken). A mechanism read from source is a hypothesis until a probe or test
shows it.

## Mode `here`

Follow the review above, fixing each problem as it is found (root cause, with
a test that fails before the fix). Then go to "Finish".

## Mode `fresh`

First snapshot the working tree, untracked files included, so the
reviewer's edits can be told apart from the change under review:

```bash
# A scratch index seeded from the real one, so only changed files rehash;
# the real index and the stash are untouched.
mkdir -p tmp
cp "$(git rev-parse --git-path index)" tmp/deep-review.index
GIT_INDEX_FILE=tmp/deep-review.index git add -A
GIT_INDEX_FILE=tmp/deep-review.index git write-tree
```

Before the first commit there is no index to copy; skip the `cp`.

Keep the printed tree id. Then spawn one `general-purpose` subagent. Its
prompt is the whole "The review" section above, plus:

- the target and the exact git commands that show it;
- one or two sentences on what the change is meant to do (the user's goal,
  the commit message), and nothing about why it is correct, which approaches
  were rejected or what this session already checked: the point is a read
  that is not anchored on ours;
- these rules for the reviewer: fix each problem as it is found, at the
  root cause and with a test that fails before the fix, editing whatever
  the fix needs; probes go in `tmp/`; never commit, amend or touch git
  history; stop and report rather than guess when a fix needs a design
  decision or the change's intent is unclear;
- the report format: a list ranked most severe first, each with
  `file:line`, what was wrong, the concrete scenario that triggers it, the
  evidence (probe output, test name, the code path read), what it changed
  and the test that proves the fix; then what it found but did not fix, and
  why; then what it checked and found fine; then what it could not check.

While it runs, edit nothing and do not review the same change in parallel.

When the report arrives, snapshot again the same way and read the
reviewer's whole diff, `git diff <before> <after>`, not just its report.
This session has the context the reviewer lacked, and the reviewer's
mistakes read as confidently as its fixes:

- **Verify** each fix against the code and the change's intent, with a
  probe or test where the claim is behavioral. Keep it, adjust it, or
  reverse it (by editing, not `git checkout`) and say why, with the
  evidence.
- **Finish** what the reviewer left unfixed, or put it to the user as a
  design question.
- If this session changed the reviewer's work substantially, send that back
  to the same reviewer (`SendMessage`, so it keeps its context) and check
  again. One round is usually enough; stop when a round finds nothing real.

## Finish

Run `/polish`. For a commit or range target, polish's `--changed` sees only
the fixes, so also run `cargo xtask fmt`, `cargo xtask lint` and the tests
on the packages the target itself changed.

Then the summary:

```
## Deep Review: <target>

### Broken (fixed)
- [file:line] the defect, its trigger, the fix and the test that proves it

### Broken (not fixed)
- [file:line] the defect, and the design decision it waits on

### Improved
- [file:line] complexity, dead code, docs, latency

### Reversed or adjusted     (fresh mode only)
- [file:line] the reviewer's fix, what this session changed about it, and
  the evidence

### Checked and fine
- the arguments, invariants, edge cases and tests that held up, briefly

### Not checked
- what this review could not cover, and why (another platform, a second
  machine, a real agent session)

### Validation
- the polish validation block, plus any probes and measurements
```

Lead with what is broken. If the change held up, say so plainly: that is a
useful outcome.

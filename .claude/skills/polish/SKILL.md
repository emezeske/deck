---
name: polish
description: Review and polish uncommitted changes against the repo's AGENTS.md files; fix issues, format, lint, build, run scoped tests, and report a summary.
---

# Deck Polish

Autonomous review of the current uncommitted changes. Fix problems in place
without asking permission at each step: the `/polish` invocation IS the
permission. The user wants a finished, polished diff at the end, not a list of
questions.

Only stop to ask when a fix requires a genuine design decision, a change looks
intentionally incomplete, or a test failure reveals a real bug whose fix is out
of scope for a review pass.

## Source of truth

The rules for "what is a problem" live in these files; read them fresh every
run:

1. **[AGENTS.md](../../../AGENTS.md)**: hard rules, commands, style, testing
   rules
2. **The nested `AGENTS.md`** in every folder the diff touches, and its
   parents: folder-specific rules
3. **[ARCHITECTURE.md](../../../ARCHITECTURE.md)**: which process and thread
   runs what, crate layout

Do not encode rules from those files into this skill. If a rule is missing from
AGENTS.md and you think it should be there, flag it to the user in the summary
rather than silently enforcing it here.

## Order of operations

Chosen for efficiency: cheap checks before expensive ones, fixes before
validation.

### 1. Scope

```bash
git status
git diff
git diff --staged
git log -5 --oneline
```

Classify each changed file: production code / tests / docs / build and config.
Untracked files that look like scratch output (`*.tmp`, notes): ask before
deleting, they may be the user's work in progress.

### 2. Review against the AGENTS.md files and ARCHITECTURE.md

Read them fresh. For every changed `.rs` file, walk through every rule in those
files and check compliance. Do this thoroughly: this is the core of the review,
not a speed-read.

Pay special attention to:
- **Where the code runs**: host, client, CLI or xtask; which thread or task;
  and whether it obeys that place's rules (the host never panics on outside
  input, no blocking in async tasks, the client holds no state that matters).
- **Simplicity**: is each change written in the simplest form that does the
  job?
- **Error handling**: every `Result` handled or propagated with context, every
  wait on another party bounded, every `expect` naming a real invariant.
- **Version skew**: does the change alter a persisted or wire type, and does an
  older or newer peer still read it correctly or refuse it clearly?
- **Forbidden patterns**: the mechanical ones are greppable (`unwrap()`,
  `println!`, `std::thread::spawn`, `let _ =`, `#[allow(`, `#[ignore]`,
  invented abbreviations).

### 3. Dead code

For every item removed, renamed, or made unreachable by the diff, grep the tree
for lingering references. Remove:
- Functions and methods with no remaining callers
- `use` lines and dependencies the change orphaned (`[dependencies]` entries a
  crate no longer uses)
- Branches made unreachable by the change
- Enum variants, struct fields and trait methods nothing uses any more
- Wrappers that forward to nothing

Don't leave zombie compatibility shims: no `_name` renames for removed
parameters, no `// removed X` comments, no empty forwarders. The exception is a
persisted or wire field kept for version skew, as AGENTS.md describes.

### 4. Fix

Apply fixes directly with the Edit tool. Understand each root cause; don't
paper over symptoms. If a fix reveals a deeper issue outside the review's
scope, flag it in the summary rather than silently expanding scope.

### 5. Update related docs

Check whether any `*.md` file has become stale because of the diff:
`ARCHITECTURE.md`, any `AGENTS.md` whose rules the diff changed,
`docs/agent-docs-style.md`, and agent-facing docs generated from or written
beside the code. If the diff changes something the design doc describes
(linked from AGENTS.md), say so in the summary; it lives outside the repo.

Only update docs that exist and have genuinely become wrong. Do not invent new
docs.

### 6. Format, lint, build

```bash
cargo xtask fmt --changed
cargo xtask lint --changed
cargo build
```

Fix every clippy and compiler diagnostic. Suppress only with a rule-specific
`#[expect(clippy::rule, reason = "...")]`, and only when the fix is genuinely
infeasible.

**Fix pre-existing diagnostics in touched packages too.** If lint surfaces
warnings on lines you didn't modify, fix them anyway: the polish pass is a
"leave this package cleaner than you found it" pass, not an "only touch lines
in my diff" pass. Do not ask permission. Exception: if the fix is non-trivial
(requires design thought, is outside the domain of the current change, or has
ambiguous correctness), flag it in the summary instead of forcing it.

### 7. Scoped tests

```bash
cargo xtask test --changed
```

It runs the tests of the packages the diff touches. Narrow it further with a
name filter after `--` while iterating; run `--all` only when the change
reaches across crates (the `Command` type, the wire protocol, a workspace-wide
setting).

The output is in the file `cargo xtask test` names; read it rather than
rerunning. Apply the timing policy in AGENTS.md, Tests: measure and assess
added or modified tests, and treat other timing outliers as informational.

If a test fails, fix the underlying code. Don't loosen assertions to "fix" a
failure: investigate the regression.

### 8. Look at it

If the diff changes anything the client draws, rebuild, run the client, and
read a `cargo xtask screenshot` of it. Fix what looks wrong before the
summary; a change to pixels is not verified by tests alone.

### 9. Other platforms

If the diff touches `#[cfg(target_os = ...)]` code or behavior that differs by
OS (paths, PTYs, processes, sockets, the shell's folder reporting), say in the
summary which platforms it was built and run on, and which still need it.

### 10. Summary

End with a clearly formatted summary the user can skim:

```
## Polish Summary

### Fixes applied
- [file:line] what was fixed and why

### Dead code removed
- [file:line] what was removed

### Docs updated
- [file] what was updated

### Validation
- fmt: N files reformatted
- clippy: N diagnostics fixed, M suppressed (with reasons)
- Build: PASSED / FAILED
- Tests: <scope and filters> - N passed, M failed (log: <path>)
- Test durations: measured cost of added or modified tests
- Platforms: built and run on <OS>; still needs <OS> (reason), or not
  platform-specific

### Flagged for your attention
- anything noticed but deliberately not fixed, with reasoning
- anything that looks intentionally incomplete
- any test failure that suggests a real bug outside this review's scope
- any rule missing from AGENTS.md that arguably belongs there
- anything the design doc now describes wrongly

### Suggested commit message
A single-line commit summary the user can paste or edit. Match the tone and
style of recent `git log --oneline` entries: imperative voice, concise, no
trailing period. Describe the user's change, not the polish pass; polish-only
fixes (formatting, lint) are part of the broader change and don't warrant their
own mention.
```

If nothing was changed (the diff was already clean), say so explicitly: that is
a valid and useful outcome.

## Anti-patterns

- Running the whole workspace's tests "to be safe" for a narrow change.
- Running `cargo xtask fmt --all` or `lint --all` for a narrow change.
- Adding comments explaining what a fix did: the diff shows that.
- Creating new `.md` files to document the review: the review goes in the
  summary, not the repo.
- Reformatting or renaming files that aren't in the user's diff.
- Deleting existing comments during refactors (AGENTS.md is explicit on this).
- Asking permission before each fix. The `/polish` invocation is the
  permission.

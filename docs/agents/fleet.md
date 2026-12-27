# Working across checkouts

## Parallel commands

Start with `deck checkouts` in the project. Compare HEAD, dirty paths and
submodule problems. Check agents and jobs before writing to a shared
directory. Checkouts are independent, even when they have the same HEAD.
The directory supplies the known registrations. After registering a new
machine, check that it appears before starting a run.

```sh
deck checkouts --json
deck run --all --timeout 300 --description "Compare checkouts" -- git status --short
deck run --all --background --timeout 900 --description "Run all tests" -- cargo xtask test --all
```

The last command is an example for Deck itself. Choose the project's
own command. Arguments after `--` are literal. Each host starts one
independent job. Deck never pulls, cleans a checkout or stops siblings
when one command fails. A foreground run returns a combined result with
each job ID, exit status and the last 64 KiB of output. An unavailable
target or failed command makes the aggregate exit nonzero.
With `--background`, success covers submission only. Use `deck jobs mac`
after an uncertain submission. Check a known job with
`deck wait --job mac/ID --timeout 60` or `deck logs mac/ID`.

## Files

Use `deck copy mac:tmp/trace.bin tmp/from-mac.bin --dry-run` to check a
copy. Remove `--dry-run` to send it. For a directory the target names the
new root of the copied contents. Copy checks up to 100,000 files and a
16 MiB source name budget. A retry skips identical files. A conflicting
target needs a new name. An interrupted transfer can leave completed files.

Use `deck sync mac --dry-run -- src/foo.cpp tests/` for whole files with a
shared HEAD. Repeat without `--dry-run` to apply. The scope includes
restores of earlier deliveries. Paths are literal and relative to the
checkout. Omitting the list selects the whole project.

## Patches

A patch carries selected changes from HEAD, including staged, unstaged
and nonignored new files. An optional mark on the sending machine changes
the comparison to its saved working snapshot. Name the mark **before**
making the next round of edits. For example, after the Mac has round one:

```sh
deck mark round-1
```

After editing the files for round two:

```sh
deck patch mac --since round-1 --dry-run -- src/foo.cpp tests/
```

Use the printed ID in place of `ID`. This sends the exact reviewed change
even if the source has changed in the meantime. To prepare it before the
other host is available, use `deck patch --save --since round-1 -- src/foo.cpp tests/` instead.

```sh
deck patch --show ID
deck patch mac --id ID
deck patch mac --id ID --reverse --dry-run
```

Remove `--dry-run` from the reverse command only to undo that change.
Use `local` as the reverse target to undo the originating change.
If a connection breaks, check the target and retry the same ID. A changed
file may require reconciling edits first.

The destination must contain the base commit. Neither real index changes.
A conflicting edit, missing prerequisite or unsupported submodule change
blocks the patch. A mark captures a checkout, not authorship. If two agents
must edit the same file after the mark, give them separate worktrees.
Independent edits in a shared file require Git with
`merge-file --object-id`. If the merge and the patch disagree, Deck
stops before publishing. Limit a patch to 4,096 paths and 128 MiB each
for the diff and the resulting files combined. Git applies one
large binary file slowly, so send a file over about 20 MiB with `deck copy`.

## When a task needs another agent

Use `deck --json sessions --machine mac` to find an agent working on the same
problem in the same project. Otherwise look for an available agent in
`general`. Keep unrelated sessions out of the conversation. Follow the
[routing guidelines](README.md#collaborate) before sending a new request.

```sh
deck send mac/3 "Please investigate the Mac test failure at HEAD abc1234 in tests/audio. Read only. Send me the failing assertion and your diagnosis."
```

The requester gathers results for that task. Other agents can still
speak directly. When responding, name the revision and what you actually
ran, plus any local edits or blockers. Follow each project's approval
rules. Route decisions back to the requester when the assignment calls
for it. Use `deck wait --timeout 30` only when the answer blocks progress.

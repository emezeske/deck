# Worktrees

## Design

A project window belongs to one checkout on one machine. New tabs inherit
that checkout. A task can have corresponding checkouts on several machines.
Use the primary checkout for the project's main line. Use a separate worktree
for each independent development stream. Lifetime is a decision at cleanup
time. A weekend experiment can become a year of research.

### Identity and routing

Use the existing primary project UUID for its window, surfaces, layouts,
actions, jobs, archive, source search and transfers. A secondary checkout
has its own scope UUID shared across participating machines. Its selector
is `project/task`, its window title `task/project/machine`. Scope follows
the checkout, independent of its branch or physical location. The project
room covers all tasks. Each task also has its own room.

Resolve a destination by identity. Never substitute the primary checkout
for a missing task. Agents, terminals and jobs inherit the scope. A viewer
can close a window without ending its sessions. History survives retirement.
An absent checkout needs explicit restoration or a new destination.

### Creation

The owning host resolves local paths. Create an independent local Git
clone in a stable sibling directory and branch at the selected checkout's
committed HEAD. A task named `pitchtrack` gets the branch `deck/pitchtrack`.
Deck checks that branch name when verifying the checkout.
Local edits stay behind. Provision explicitly named ignored
files from the primary after checkout.
Forking an agent into a worktree carries the conversation and a copy of
the source tab's name. The two tabs can be renamed independently. Launch an
agent at creation or add sessions later. Prepare builds in background jobs.

Local clones can hard-link immutable Git objects on the same volume. Keep
the index, refs, config, working files and build outputs private. Avoid
object alternates, which let pruning in one repository break another.
Git linked worktrees share branch and configuration state and ordinary
removal fails with populated submodules. Verify the pinned submodule
revisions. Register each submodule with Git, including nested modules.
Keep their Git folders in the parent's `.git/modules`, or a recursive
`git fetch` fails on nested modules. Worktrees made before this need
`git submodule absorbgitdirs` once.
Copy its credential-free upstream origin from the local source module.
Each source module needs an HTTPS origin or an SSH origin using `git@`.
Creation never fetches or uses a URL supplied by an incoming commit.
Keep hooks, credentials and untracked project actions out of the
source clone.

### Local worktree files

Declare required local inputs in the primary checkout's `.deck` or
`.deck/actions.toml`. For example, a web service might need a local
environment file and an additional test key on Linux.

```toml
version = 1

[worktree]
copy = [".env.local"]

[worktree.linux]
copy = ["config/test.key"]
```

The host adds the matching `windows`, `macos` or `linux` list to the shared
list. The destination machine's registered primary supplies both the rules
and the bytes, even when forking a task or receiving one from another
machine. The sending machine transfers committed Git objects only,
up to 1 GiB in chunks. The branch there moves only after all of them arrived.

Provision before publishing the checkout or starting a spare's build.
Require regular files ignored by Git in both checkouts. Reject redirects,
traversal, glob patterns, duplicates and case conflicts with tracked files.
Exclude `.gitignore` because copying it could expose other local inputs.
Allow up to 32 files of 1 MiB each.
The host stages each independent copy inside the task's Git directory
and publishes it without replacement. A missing required input prevents
creation. The ordinary transfer restrictions on private files still apply.

Claim, restore, fast-forward and integration leave the copies alone.
Run `deck worktree provision` inside an existing task to fill missing files.
The command leaves existing files intact even if the primary has changed.
An archive retains its local copies.

### Agent data

[Files that agents keep](agents/data.md) describes the folders. The host
(`workbench/data.rs`) adds `.agent-data` with a `.gitignore` of its own when
it starts a session or job, so no project has to ignore it. It leaves an empty
checkout alone, since `git clone URL .` needs one. `cache` and `keep` are in
`~/agent-data/PROJECT`, shared by all of a project's checkouts. A host with its
own `DECK_STATE_DIR` keeps them in that folder instead.

Once a day, at least 10 minutes after the host starts, it cleans every
registered and archived checkout. A dev instance never does, since it can have
the same checkouts registered. `host/agent-data.json` records the last run and
when each scratch item was first there. A scratch item goes a week after both
that time and the newest modification or creation time inside it. File times
alone are not enough: an unpacked or moved file can keep old ones. If the item's
own times change, something else may have replaced it and its week starts over.
If anything inside cannot be read or is on another drive, the item stays.

Sessions and jobs get a `UV_CACHE_DIR` in their checkout. The host deletes that
cache whole, over 10 GiB or once the checkout is archived, and only while it
can take the lock that uv holds as long as a program it started runs. `uv cache
prune` waits for the same lock, so one long-running `uvx` server on a shared
cache blocks it. Claude Code passes `UV_CACHE_DIR` on to its MCP servers
and Codex does not. A server started with `uvx` needs its own `UV_CACHE_DIR` in
Claude's settings, or it keeps the checkout's cache in use.

Each deletion starts with a rename into `.agent-data/trash`. Links are deleted,
never followed.

### Collaboration

Agents may commit to their dedicated task branch and push that branch
without further approval. The primary checkout retains its project rules.
Integrating a task into main needs the Captain's authorization, which
includes pushing main to origin right after. Exchange commits over paired Deck
connections. Verify the source revision, the destination's identity and that
it is clean before moving it. A rebased branch replaces its copy on another
machine only if the source branch's reflog shows it once had that copy's
tip. Otherwise the copy has commits of its own, and the transfer refuses.
A replaced tip stays in the destination's reflog. A transfer must never
update another worktree accidentally.

The agent conversation is the primary review surface. The Captain reviews
the task's changes in its Git tab and tells the agent in chat to integrate,
which includes the push. Deck checks the Git state, never whether
approval was given: agents have shell access anyway. The agent rebases its
branch on main, tidies its commits and runs the tests there before integrating.

Main's history stays linear and keeps every commit, so that a bisect can
find one change. The host refuses a branch that is not based on main's tip
or has merge commits. A task's clone has no commit hooks, so the host runs
the primary's in a temporary detached Git checkout without initializing
submodules: pre-commit once on the whole change, commit-msg on each message.
A hook that refuses or edits anything stops the integration. The host
rechecks registrations, agents, jobs, editor buffers and clean branch tips
under its publication guard, then fast-forwards main. It never pushes. The
agent does that next, with its own Git credentials.
See the [CLI workflow](agents/README.md#work-in-an-isolated-checkout).

### Machine resources

Each Deck state directory has a local queue. A short kernel lock protects
the queue file. A separate open file per request tracks process lifetime.
Earlier conflicting requests win, including writers waiting behind shared
readers. Independent sets can run concurrently. CLI commands and action
jobs use the same queue. A stopped or crashed process loses its ticket
when the last holder closes. Locks do not coordinate other machines or a
separate dev instance. Keep the protected program in the foreground.

The host persists service assignments by local checkout and service name.
Ports are preferences. Service scripts must use those exact numbers, check
bind errors and configure their proxy targets. Restart a session to pick up
changed assignments. See [project actions](project-windows.md).

### Storage and retirement

Closing a window, archiving a checkout, reclaiming build space, discarding
a checkout and deleting a branch are distinct operations. Preserve unique
commits, submodule changes, untracked and ignored inputs, editor recovery
and active sessions. Refuse uncertain cleanup. Keep a checkout's identity
separate from a reusable path. A recycled checkout needs a new identity
so old requests cannot reach its next occupant.

Keep a warm spare at a stable physical path. Assigning it at the same
commit preserves the build graph and precompiled headers. Verify actual
inputs and measure a no-op build. Never hard-link mutable compiler outputs
or transplant a CMake build directory. Bound shared dependency, compiler
and linker caches separately. Prepare spares only within disk and CPU
budgets. Source creation must work independently of a build.

The primary can have one prepared checkout per machine. Preparation
registers a fresh private clone as an archive before launching a normal
background job. The registry associates its ID with the primary commit
and job ID. Claim checks the job result, clean tree, branch, submodules
and primary revision, then renames the branch in place. The build script
must keep generated output ignored and independent of the branch name.
Restoring the archive removes eligibility for assignment. Ordinary archives
and used task directories are never build spares. No automatic eviction
or build runs on checkout creation.

### Project compatibility checklist

- Keep mutable outputs, temporary files, configuration, server state and
  test data per checkout. Audit shared databases, browser cookies, user
  preferences, singleton processes and authentication callbacks.
- Let project launchers declare named ports. Persist assignments locally
  per checkout. Configure both ends of a proxy. Check the real bind and
  report a conflict rather than connecting to someone else's server.
- Coordinate exclusive machine resources across invocations, including
  foreground windows, audio devices, shared tests and plugin installation.
  Use shared access for ordinary compute and exclusive access for benchmarks.
  Acquire a set together with a finite wait. Only one layer owns each lock.
  A waiting job must be cancelable. Hold resources for the protected process
  lifetime through a host update.
- Check that direct script invocations coordinate with toolbar actions.
  Keep project-specific choices in project scripts and action definitions.
  For Anukari, serialize independent CTest runs and avoid implicit installation
  of secondary plugins into canonical directories. For Anukari Web, assign
  both the Worker and Next.js ports and point the Worker to its own backend.
- Measure cold creation, first useful build, same-commit reuse, single-source
  and common-header edits, disk growth and concurrent operation on each host.
  Check cancellation, crash recovery, stale paths and divergent branches.

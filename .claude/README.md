# Claude Code settings

`.claude/settings.json` is checked in, so it is where settings every machine
needs belong; `~/.claude/settings.json` is per-machine. Both are strict JSON
with a schema: a `//` comment silently drops the whole file and even a `"//"`
key is rejected, so notes about the settings live here.

- `env.CLAUDE_CODE_THRIFTY_SONIC: "0"` opts out of the "bash-first"
  experiment, which otherwise tells the agent to edit files with `sed` /
  heredocs instead of the Edit tool. Unset is not off: it falls back to the
  experiment's cohort assignment. It is an experiment flag, so it may switch
  off other things bundled with it. Set it in both scopes.
- `permissions.defaultMode: bypassPermissions` is why sessions here don't
  prompt per tool call.

## Agent instructions

The repo has no `CLAUDE.md` on purpose. Claude Code reads `AGENTS.md`
natively, but only when no `CLAUDE.md` exists in the working directory or
above it. It loads the root `AGENTS.md` at launch and a nested `AGENTS.md`
when it reads a file in that folder's subtree. Adding a `CLAUDE.md` anywhere
above them switches all of that off.

Skills live in `.claude/skills/`.

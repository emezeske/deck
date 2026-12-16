# Agent-facing documentation style

For authors of the script API's documentation (what `deck_docs` serves), the
generated API reference, MCP tool descriptions and server instructions, and
the CLI's help. This guide is repository documentation; it is not served to
agents.

## Write for what an agent is trying to do

Explain what an agent can do, what the owner will see happen, and how the
agent can check that it worked. Include a detail when it changes how an agent
acts or recovers. Prefer cause and effect over lists of fields.

Leave implementation out of served docs: internal type and function names,
source paths, threads, storage layout and development history belong in
developer docs. Preserve exact user-visible limits even when their origin is
an implementation choice.

## Separate constraints from advice

- Use "must", "always" and "never" for API constraints and necessary
  conditions, with the consequence when useful: "A command sent to a session
  on another host must name the host; without it the script fails before
  anything runs."
- Give other advice a purpose and scope: "To show a test run beside its
  agent, split the agent's panel rather than opening a new tab."
- Identify example values as examples. Keep examples concrete and runnable;
  do not turn one example's choices into general requirements.
- Distinguish what a call guarantees from what usually happens: a command
  that was accepted is not a command that finished.

## Give each fact a home

| Text | Purpose |
|---|---|
| Overview | A short path to a first useful script and the core concepts |
| Generated API reference | Exact names, types, defaults and errors of every command and query |
| Topic | One area (layouts, terminals, chat, files) in depth: behavior, interactions, limits |
| Recipe | A small working script, its intent and its consequential choices |
| Troubleshooting | Symptom, the check that discriminates, and the remedy |
| Tool description | Enough to choose and call the tool, with pointers to topics |

Link to the primary explanation instead of copying it. A short reminder is
useful at a dangerous or easily misunderstood step; repeating whole tables and
procedures is not. Search can return one section alone, so each section names
its subject and does not lean on a distant qualification.

Start with the overview, then look up only what the task needs. Never require
reading the whole manual before a small script.

## Keep prose and examples economical

Use short sentences, concrete verbs and familiar terms. Put the main point
before exceptions. Split paragraphs that mix several decisions. Tables help
compare commands or results; avoid long essays inside table cells.

Explain current behavior, not the sequence of attempts that produced it.
Examples state their purpose and assumptions, use meaningful names, check
fallible calls, and keep any loop bounded. Comments explain consequential
choices.

## Errors are documentation too

An error an agent receives explains the consequence and the recovery, without
describing threads or storage. It preserves whether work started, whether
changes remain, and whether retrying could repeat an operation: "Typed 2 of 3
lines into terminal `build` before it closed; nothing was retried."

## Validate the edit

Check behavioral claims against the current commands and their tests. Search
the other topics, the generated reference and the tool descriptions for
copies of a changed claim. Run every changed example script.

For a substantial change to navigation or a workflow, try a real task with an
agent that sees only the served docs and tools. Define what success looks
like and a call budget first. Record where it looked, what failed and whether
its script did the job. Separate missing guidance from the agent's own
assumptions and from bugs; do not add a rule for every mistake.

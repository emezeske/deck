# Files that agents keep

A folder's place says when its contents can go. An `ABOUT.md` inside says what
they are, so that another agent can decide months later without asking.

| Folder | What goes there | When it can go |
|---|---|---|
| `.agent-data/scratch/` | Small one-off files, loose if you like | Any time. Deck deletes what is untouched for 7 days |
| `.agent-data/task/` | Work for the current task | When the task is finished |
| `~/agent-data/PROJECT/cache/` | What can be made or downloaded again for certain | When space is short |
| `~/agent-data/PROJECT/keep/` | What cannot be made again | Only when the Captain says so |

The first two belong to your checkout. The last two are shared by all of a
project's checkouts on the machine and survive a deleted worktree or
`git clean`. Git ignores `.agent-data`. Outside a project all four are in
`~/agent-data/general/`.

Deck decides "untouched" by when files were added or changed. Reading them or
running a program from there does not count, so keep a dataset in use elsewhere.

## Make a folder

Make one only for work that deserves its own description: an investigation, a
dataset, a comparison. Most prompts need none. If the work continues something
that already has a folder, use that one.

```sh
deck data new keep wind-recordings --about "Downloaded wind recordings used to tune the presets"
deck data new task wind-presets --about "Wind preset tuning" --needs keep/wind-recordings
deck data new cache wind-spectra --about "Spectra of the recordings" --remake "uv run tools/spectra.py"
```

It prints the new folder's path. Put downloads you depend on in `keep`: sources
disappear. Nothing goes loose in `task`, `cache` or `keep`.

`deck data new` writes the header of `ABOUT.md`:

```
What:       Downloaded wind recordings used to tune the presets
Made by:    mac.lan/41 "Wind presets", claude:5f0c..., 2026-12-28
Remake:     Can't
Delete:     Only when the Captain says so
Needs:      none
Backed up:  never
```

Keep these lines first, one per line, and correct them when they change. Below
them, after an empty line, write whatever helps: sources, settings, results.
`Needs` lists the folders this one uses, separated by commas. Name one of
another project as `PROJECT:keep/NAME`. There is no line for the reverse:
`deck data list` works it out. To read the conversation that made a folder, pass
the UUID from `Made by` to `deck search`.

## Look and clean up

`deck data list` shows this project's folders on every machine with their sizes,
what needs them and any problems: a missing `ABOUT.md`, a needed folder that is
gone, a `keep` folder without a recorded backup. Add `--all-projects` for
everything or `--machine NAME` for one machine. It changes nothing.

Before deleting a folder, read its `ABOUT.md` and check that the list shows
nothing that needs it. Delete whole folders. Never clean up inside a mixed one
by file type or name: that is how recordings that should have stayed were lost.
Never delete anything in `keep` without the Captain's word.

Never copy to, change or delete anything in a backup location without the
Captain's approval each time. After an approved backup, write the place and date
in `Backed up`, such as `Backed up:  T9 drive, 2026-12-28`. The project's own
guide names the locations.

## Archive a worktree

`deck worktree archive` stops and lists the worktree's `task` folders until you
decide about each. Nothing changes until all have a decision:

```sh
deck --project synth/wind worktree archive --keep wind-presets --delete first-try
```

`--keep` moves the folder to the project's `keep` and needs an `ABOUT.md`. It
refuses if that is on another drive. Copy the folder there yourself, check the
copy, then use `--delete`.
`--delete` is for work that is finished and needed by nothing.

## Throwaway Python scripts

Never put a `# /// script` header in a throwaway script. uv builds a separate
environment for each such script, often a thousand files or more, and keeps it
after the script is gone. Name the packages on the command line instead:

```sh
uv run --no-project --with numpy --with scipy .agent-data/scratch/probe.py
```

Scripts that name the same packages share one environment. If the project has a
shared environment for scratch work, use that. Headers are fine in permanent,
checked-in scripts.

Deck gives each checkout its own uv cache through `UV_CACHE_DIR`, replacing any
value set for the whole machine, so the first use of a package downloads it
again. Deck deletes the cache when the worktree is archived, or when it exceeds
10 GiB and no uv program is using it.

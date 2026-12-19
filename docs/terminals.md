# Terminal sessions

One detached `deck-host --session ID` owns the shell, PTY and terminal
emulator. Every viewer of the tab sees the same program. The main
host keeps each viewer's scroll position and current attachment.
[Runtime](runtime.md) describes how the host finds a surviving owner
and how a restart affects running commands.

## Launch

`deck-host/src/terminal.rs` opens a PTY with `portable-pty`, using ConPTY
on Windows. The default shell is PowerShell on Windows and `$SHELL` on
Unix. When a shell has no explicit arguments, PowerShell gets PSReadLine
Vi mode, and Bash and Zsh get `-o vi`. A custom argument list goes through
unchanged. Deck sends no setup commands through the input stream.

The Windows launcher resolves bare names using PATH and PATHEXT. Batch
files run through cmd.exe. On macOS the host consults the login shell
for PATH at startup. A session gets the host's CLI on PATH, its working
directory, true color terminal settings and the [Deck environment](agents/README.md).
The project and worktree variables describe its launch scope.

The PTY slave belongs to the child. An early setup failure stops and
reaps that child. After startup a waiter tracks program exit and closes
the PTY so the reader can finish. A reader feeds output into
`alacritty_terminal`. Program replies and user input share a writer.
The emulator exposes cells, styles, links and cursor state as a
[grid](network.md#workspace-connection-and-views).

## Interaction

The client handles selection, links and clipboard shortcuts before
forwarding keys. The host requires an attachment for keys and paste.
`keys.rs` encodes terminal input according to the emulator's application
cursor mode. A separate paste path checks bracketed paste mode. The
[voice command editor](native-agents.md#dictating-with-sotto-on-windows)
requires explicit confirmation and sends a single line without Enter.
A terminal can be running any program, including an interactive prompt.

Wheel events can produce terminal mouse reports. Shift+wheel and
Shift+PageUp or Shift+PageDown address the viewer's private history.
A scrolled view hides the cursor and stays anchored as output arrives.
At the emulator's 10,000-line limit new output can displace the anchor.
Typing or pasting returns that viewer to the live screen.

All viewers share the underlying PTY size. Interaction selects the
sizing view. A passive resize cannot take over from an attached owner.
Deck accounts for history pulled into a taller grid when resizing ConPTY.

## Recovery boundaries

The main host samples changed output every five seconds and retains up
to 2,000 lines in `host/output/ID.txt`. A cold launch can replay this
text above the new program. Only a surviving owner preserves shell
variables, running commands and emulator modes. A cold launch starts a
new program and input sent before PowerShell finishes initializing its
line editor can be lost. Closing a tab discards its saved output.

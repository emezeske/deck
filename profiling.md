# Profiling Deck

Measure the time a person waits. Start at the input event and stop when the
result is visible and usable. A diff has at least two milestones, readable
text and syntax color. A scroll has a sequence of deadlines and a final
position. Average throughput hides a single frozen second.

## Targets

| Interaction | Target on the local machine |
| --- | --- |
| Press, hover, type, move the cursor, switch to an open tab | Feedback on the next frame |
| Scroll, resize, select, drag a thumb | Keep up with the display. Investigate any gap over 50 ms during motion |
| Open a small diff from a loaded list | Text and syntax within 100 ms at p95 |
| Open a large repository | First useful rows within 500 ms. Continue to accept input during verification |

Treat these as investigation thresholds. Measure every affected interaction.
Keep controls responsive during network requests, long builds and large
reads. For remote work, report network latency and first useful result
separately. A loading indication counts as feedback only.

## Reproduce before tuning

With `DECK_PROFILE=1`, `cargo xtask test-ui` writes the history reader's
20 scroll draws per agent in microseconds to
`tmp/ui-state/ui-test/ui-test.log`. The fixture exercises a narrow reader
after resizing and expanding activity. This measures CPU work to build the
frame. For end-to-end latency also measure a click through visible content
in Home History.

1. Record the revision, build profile, OS, display scale, refresh rate,
   client and host, checkout size and what else is running. Keep the tested
   window visible and active. Windows can throttle an occluded client.
   Record the first open separately from subsequent trials. Use matching
   data and builds on both sides of a comparison.
2. Use an isolated dev group. Keep input targeted at its window. Use
   `cargo xtask help` for window input and screenshots. Prefer a release
   build with symbols for CPU sampling. Keep the matching binary and symbols
   together. Do a final pass in the normal installed build when authorized.
3. Exercise the actual gesture. Record the window at native frame rate or
   sample a small rectangle of the rendered result with a monotonic clock.
   Count a change in the relevant pixels, excluding spinners, caret blinks
   and hover. Check screenshots by eye. Include capture overhead and sample
   period in the uncertainty. A screen capture can itself force a redraw.
4. Repeat short operations at least 20 times for p95. Sort the times and
   take rank ceil(0.95 * count), starting at one. Report sample count,
   median, p95 and worst case. For small samples report individual times.
   Keep stalls in the data. Repeat with tracing off to check overhead.

## Native conversations

Measure typing separately from submitting. Focus the draft in a dev
window and time a key to the first captured frame containing its glyph.
Vary intervals so the sample does not always hit the same display phase.
When sampling the desktop, verify the foreground window and PID on every
read. Record the capture method. A screen read can add a frame of its own.

Use an isolated agent home and loopback response fixture for streaming.
Send an initial paragraph, pause, then timestamp a distinctive second
line immediately before flushing it. Stop when that line becomes visible.
Using the second line excludes agent startup. This still includes the CLI,
host, polling, Markdown layout and capture. Repeat after hiding the tab
during a reply. The completed message must appear once on return.

Measure reconnect from a fresh authenticated link through the first
successful read with the saved cursor. On two viewers, check that they
agree on the message list after a dropped link. Only reads can be retried.

## Follow a slow frame

In PowerShell from the Deck repository, start a fresh isolated group.

```powershell
cargo xtask dev --stop
$env:DECK_PROFILE = "1"
cargo xtask dev --network
Remove-Item Env:DECK_PROFILE
```

On macOS and Linux use `DECK_PROFILE=1 cargo xtask dev --network`.
Set the variable on each machine being measured. Restart the dev group
after changing it. Stop with `cargo xtask dev --stop`.

Read `tmp/dev-state/network/client/client.log` and
`tmp/dev-state/network/host/host.log`. Compare durations within one clock.
Correlate requests by surface, operation and order. Never subtract timestamps
on different hosts without measuring their clock offsets.

- Git response measures the client round trip. Tool launch and completion
  times both start before process setup. Subtract launch time to see the
  wait for exit. Compare one identical Git invocation outside Deck. Count
  commands, including validation. A cached selection can skip the host.
- For a thumb drag, follow the requested top line from send scroll to
  received viewport and paint viewport. A paint trace marks the start of
  drawing. Use captured pixels to confirm presentation. Look for a backlog
  after release and for gaps while targets are changing.
- If the trace does not explain a stall, sample just the affected process
  during repeated input. Use Visual Studio CPU Usage on Windows, Instruments
  Time Profiler on macOS or `perf record -g -p PID -- sleep 15` followed by
  `perf report` on Linux where available. An idle thread may be waiting on
  I/O, a lock or an unrequested frame. Inspect the other end of the wait.

## Workloads

- Open Git with submodules, a few modified source files and thousands of
  untracked files. Select a small C++ change immediately, again after status
  settles and again after editing it externally. Keep the pointer still
  until color arrives. Switch rapidly, scroll both lists, open history and
  check staged, renamed and untracked files. Check that old replies never
  replace a newer selection.
- Open a long syntax-colored file in Neovim. Drag rapidly for 20 seconds,
  reverse repeatedly, drift sideways across the text and release off the
  track. Repeat with unsaved changes and a second client. Exercise the wheel
  separately. Verify the final viewport, click placement and idle blink.
- In a Markdown tab measure external save, atomic replacement and unsaved
  editor changes. Test a remote viewer too. Check the tab menu, Files, Home
  and Output in narrow and wide windows with real content.

Change one cause at a time. Keep a regression test for the behavior or
amount of work, avoiding tight wall-clock assertions in the test suite.
Record the before and after numbers, remaining slow cases and any gaps in
coverage in the handoff.

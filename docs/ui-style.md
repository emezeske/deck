# Deck UI style guide

Start with the task in the window. The first words and the leftmost
controls should tell someone where they are and what they can do there.

## Hierarchy and labels

- Write qualified names as `session/project/machine` and locations as
  `project/machine`. For a worktree, show `session/task/project/machine`.
  Omit missing parts. Leave the slashes unpadded.
  Use short names if the surrounding UI supplies the context.
- Number items only when their position conveys information, such as
  steps in a procedure. Use realistic titles in screenshots.
- Start each custom title bar with the Deck icon. Title project windows
  `project/machine` and other workspaces
  `general/machine`. Use `home` and `Connect` for the other windows.
  Preserve the spelling of registered project and machine names.
  Omit the application name from every window title. Append ` (dev)`
  only to identify a development instance. Avoid repeating the title in the footer.
- Put a filename in one place, usually the tab. Use its icon for the tool.
  Show paths on demand. In chat, qualify a participant when context is
  missing and use the short name within the conversation.
- Put controls next to what they affect. Keep Git actions by the change
  list, diff navigation by the diff, and run controls with the run picker.
  Use tabs to switch views, a labeled button for an action and a selector
  for a choice. Give icon buttons a tooltip and an accessible name.
- Lead with readable content. Keep hashes, full paths, timestamps and
  diagnostics in details unless needed to distinguish entries.

## Shared controls

Use [style.rs](../crates/deck-client/src/style.rs) for the palette,
typography, page, toolbar, tabs, buttons, selectors, rows and scrollbars.
Look for a matching component before adding code. Fix a repeated difference
at the shared definition. Keep data and behavior in the owning view.
For host-driven content, translate the data into the existing control's
interface, as the Neovim viewport does with `ScrollbarHandle`.

- Use the same feedback for hover, selection, press, focus and disabled
  states. Verify that every enabled toolbar button visibly highlights
  against the bar, including outlined text buttons beside icons.
  Keep selection visible when the pointer leaves. Show an arrow
  over a scrollbar, a hand over links and a text cursor over editable text.
- Make read-only text people may want to reuse selectable. For plain
  text, wrap `SelectableText` runs in `reading::copyable` to give the
  selection keyboard focus and a Copy menu. Give separate runs a stable
  identity and document order. Test a drag across lines and links in
  `test-ui` with `copy_and_open_menu` and `check_copy_menu` so both ways
  of copying are exercised on the clipboard.
- Every scrollable panel needs a visible scrollbar when content overflows.
  Keep tracks stationary. Reserve a gutter so text, buttons and values
  stay clear of the thumb. Hide the thumb when all content fits. Wrap
  related controls together when space is tight.
- Use `scrollable` for a column, `capped` for a short area that can grow,
  and `scrollbar` with a tracked handle for virtual lists. Keep long lists
  virtualized. Verify wheel, track click, thumb drag and off-track release.
- Prefer automatic pagination as the last few rows come into view. Keep the
  current rows and scroll position stable. Fetch one page at a time and stop
  on errors or exhaustion. Reserve a retry action for failures.

## Dialogs

Use a centered Deck dialog for alerts, confirmations and choices.
Use `style::alert` for a message with a single Close button, `style::confirm`
for one action and Cancel, and `style::choices` for several actions. Extend
the shared dialog in `style.rs` if a new task needs another capability.
Never use an OS alert, a native message box or GPUI's `Window::prompt`.
System file pickers and OS permission requests remain platform controls.

Name the decision or problem in the title. Explain the consequence or the
next step briefly. Label actions with verbs. Keep long content scrollable
and actions visible. Escape cancels. Opening a dialog with Enter must never
also accept the action.

In single-line forms, Enter in the field should run the primary button's
validation and action exactly once. Listen for the input's `PressEnter`
event. Keep confirmations separate and require an explicit click.

## Alignment and spacing

- Work in logical pixels. Start with 4 between related controls, 8 between
  groups and 12 to 16 at content edges. Use one inset down each column.
  Align icon centers, text baselines, disclosure arrows and the ends of
  right-aligned values. Reserve the icon slot when a participant is unknown.
- Give headers and rows one column layout. Reserve fixed space for short
  codes, counts and actions. Let names use the remaining space and truncate
  long paths before they displace controls. Keep table text readable when
  a cell wraps. Prefer spacing to borders between related items.
- Terminals and Neovim have 16 on either side of the grid. Reserve an
  additional scrollbar gutter in Neovim. Use the same grid bounds for
  measurement, paint and input. Check this at a pane divider too.
- Keep the tab strip and new-session menu local to each pane. Open a new
  editor or viewer from a Markdown tab in that tab's pane, even if another pane has
  focus. Leave existing editors where they are.
- Center session search in the window title bar. Keep empty title bar
  space draggable and leave room for platform window controls. Check
  narrow and stacked panes as well as the maximized window. If Linux
  supplies the title bar, keep search in the "+" menu beside source search.

## Color and type

Use the terminal background and foreground for ordinary content. Interface
text uses the theme's font, which is Segoe UI Variable Text on Windows 11
and the system font elsewhere. Use the shared UI size for labels, smaller
muted text for supporting information, and `grid_view::code_font` at the grid
size for code. Keep Markdown body and table text the same size. Reserve
larger text for document headings. Check table headers and selected text
against their actual backgrounds. Aim for at least 4.5 to 1 contrast for
reading text.

Use color to convey meaning. Links and navigation use the accent. Git
keeps the status letter as well as the color. Modified files use amber,
additions green, deletions and conflicts red, renames and copies blue, and
untracked files muted text. Use a shape, label or icon as a second cue.
Reserve activity animation for work in progress.
Use `style::spinner` or the badge on `style::icon`. Both animate
without redrawing the view. GPUI's `with_animation` and the library's
`Spinner` redraw all of it for each frame, which is costly in a long
conversation.

## Review before shipping

1. Render the changed screen in a dev window with representative data.
   Include empty, crowded, narrow and wide layouts, long names, overflow
   and a remote checkout. Inspect both normal and high display scales.
2. Open screenshots and compare related views side by side. Check the
   first and last rows, gutters, clipping, alignment, contrast, focus,
   hover, selection and dragging. Verify the actual click targets.
3. Repeat after fixes. Follow [profiling.md](../profiling.md) to measure
   input to useful pixels, frame gaps and completion. Report the paths
   and platforms exercised and any remaining gaps.

# Watch a ting in the terminal

`ting` (in an interactive terminal outside an agent harness session) or `ting tui [TING]` opens a live terminal interface for browsing a ting's tree,
reading files, watching workflow states and taking part in conversations. The
only write action it performs is sending messages; it never edits files,
changes workflows or moves the feed read mark.

```sh
ting tui
ting tui release-review
ting tui --identity simen release-review
```

Select a ting by positional argument or `TING_IN`. When omitted, `ting tui`
opens the sole live ting or shows a picker. Press `Ctrl+T` at any time to
switch tings.

## Identity and presence

- Without an identity, browse any ting read-only over `/v1/live`.
- With an unregistered identity, a registration form prompts for a name
  (required) and optional description to create a `human` IAM. Press `Esc` to
  continue read-only for the run.
- With a registered IAM, opening a ting joins it and holds a presence lease
  while the TUI runs without advancing the feed read mark.

## Navigation

There is one cursor in the tree. Every row has two positions: its name on the
left and its chat marker on the right. On a file, the name shows **File** and
the chat marker shows **Chat**. Folders show **Chat** on both positions: an
open folder shows only its own messages and workflow, while a closed folder
rolls up everything at or below it (and closed `/` shows every message in the
ting).

- `→` moves from a row's name to its chat marker (never toggles folders).
- `←` moves from a chat marker back to the name, or from a name to the parent
  folder's name (never toggles folders).
- `Shift+→` / `Shift+←` open / close the current row's folder from tree, canvas
  or composer (including while typing), keeping focus, row and stop.
- `↑` / `↓` move between visible rows on names (`↑` from `/` selects the ting
  name in the header to switch tings), or jump between rows with messages on
  chat markers.
- `Shift+↑` / `Shift+↓` move the tree cursor up/down from anywhere, including
  while typing, without moving focus.
- `Enter` on a folder's name toggles it; on a file's name focuses the file
  pane; on any chat marker focuses the composer. `Esc` and `Shift+Tab` return
  to the tree; `Tab` switches focus between the two panes.
- In File view, `↑`/`↓` scroll and `←`/`→` move between stops. In Chat, focus
  is always in the composer; when the draft is empty, `↑`/`↓` scroll and
  `←`/`→` move between stops.
- `PgUp`/`PgDn`/`Home`/`End` scroll the canvas from either pane (in File: top
  and bottom; in Chat: newest message; while typing, `Home`/`End` edit the
  line).
- `Ctrl+P` (or `/` in the tree or File view) opens Quick open with fuzzy path
  matching (`Names`) and Ting's own `Search`.
- `Shift+Enter`, `Ctrl+J` or `Alt+Enter` inserts a newline in the composer;
  `Cmd+Backspace` (or `Ctrl+U`) deletes from the cursor to the start of the
  current line.
- `@` at the start of a word in the composer opens a recipient picker; choosing
  an actor inserts their display name (without `@`, in accent colour, followed
  by a space) as an atomic inline token that addresses them alongside the
  current node.
- `?` outside text fields or `F1` anywhere shows all keys; `q` in the tree or
  `Ctrl+C` anywhere quits.

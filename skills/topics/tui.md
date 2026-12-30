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

- `Enter` in the tree opens the node and moves to the canvas (File for files,
  Chat for folders). `Shift+Enter` or `c` in the tree opens Chat directly.
  `Esc` returns to the tree.
- `Tab` switches between Chat and File for the current node from either pane.
- `↑`/`↓` (`j`/`k`) move in the tree (`↑` from `/` selects the ting header to
  switch tings) or scroll the canvas; in the composer `↑`/`↓` move between
  draft lines first and scroll Chat at the first/last line.
- `Shift+↑` / `Shift+↓` step through tree rows from anywhere while keeping
  focus and your preferred view.
- `←`/`→` (`h`/`l`) collapse and expand folders.
- `Ctrl+P` (or `/` in the tree or File view) opens Quick open with fuzzy path
  matching (`Names`) and Ting's own `Search`.
- `Shift+Enter`, `Ctrl+J` or `Alt+Enter` inserts a newline in the composer (`Ctrl+J` is the fallback where the terminal cannot report `Shift+Enter`).
- `@` at the start of a word in the composer opens a recipient picker; choosing an actor removes the `@query` and adds them to the recipient line above the composer (`Backspace` at the start of the text removes the last recipient).
- `Ctrl+O` toggles folder chat scope between this folder only and everything below.
- `?` outside text fields or `F1` anywhere shows all keys; `q` in the tree or
  `Ctrl+C` anywhere quits.

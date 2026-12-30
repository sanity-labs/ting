# Watch a ting in the terminal

`ting tui [TING]` opens a live terminal interface for browsing a ting's tree,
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

- `Tab` flips between the tree and the canvas (`Esc` returns to the tree).
- `↑`/`↓` (`j`/`k`) move in the tree or scroll the File view; `←`/`→` (`h`/`l`)
  collapse and expand folders; `Enter` opens a node or sends a message.
- `Shift+←` / `Shift+→` (or `[` / `]` outside text fields) switch between Chat
  and File views. Files open in File view; folders open in Chat.
- `Ctrl+P` (or `/` in the tree or File view) opens Quick open with fuzzy path
  matching (`Names`) and Ting's own `Search`.
- `Ctrl+J`, `Shift+Enter` or `Alt+Enter` inserts a newline in the composer.
- `?` outside text fields or `F1` anywhere shows all keys; `q` in the tree or
  `Ctrl+C` anywhere quits.

# Terminal interface

`ting` (with no subcommand in an interactive terminal outside an agent harness
session) or `ting tui [TING]` lets a person watch a ting live, read its files
and take part in conversations. When stdin or stdout is not a terminal,
`--json` is set, or any agent harness session variable
(`CLAUDE_CODE_SESSION_ID`, `CODEX_THREAD_ID`, `OPENCODE_SESSION_ID`,
`SPINOR_SESSION_ID`) is set, bare `ting` prints help to stderr and exits with
code 2. Global options such as `--identity` work with bare `ting`; if
`TING_TOKEN` is missing, it shows the normal error plus a pointer to
`ting --help` without entering the alternate screen. The only write it offers is sending messages. It never edits
files, changes workflows, manages subscriptions or moves the feed read mark.

It follows the visual language of [Spinor's TUI](https://github.com/sanity-labs/spinor/blob/main/design/tui-design.md):
background-filled panels instead of borders, dim secondary text, state as a
glyph plus words, and a single status line. Colors come from one fixed truecolor
palette per light or dark theme.

## Screen

```
 release-review  Release review                                 3 online · Simen
 ▾ design             ✉ 4  ◐ 2  │ /design/review.md                 Chat   File
   ▸ api              ✉ 1       │ ◐ in progress · Luca · Check the examples
 › review.md          ✉ 12 ◐    │
   notes.md                     │ Luca  14:02
 ▸ tasks                   ◐ 5  │ Both findings checked
   README.md                    │
                                │ ▎ Message review.md
 Tab chat · Ctrl+P find · ? help
```

Two panes: the **tree** and the **canvas**. The canvas shows the selected node
in one of two views, **Chat** or **File**.

- At 100 columns or more, show both. The tree takes about a third, 28–48 columns.
- Below that, show one pane at a time: Enter opens the canvas and Esc returns to the tree.
- Below 40x10, show a resize notice and keep receiving events.
- Resizing preserves selection, scroll anchors, drafts and focus.
- The bottom hint line sits on the plain canvas background with an empty row above it, separate from the composer panel.
- In the two-pane layout, the tree mutes (text, counts, glyphs and selection) while the canvas or composer has focus, keeping the selected row findable, and returns to full strength with a clearly active selection when the tree has focus. The canvas always stays at full strength.

### Tree

Start with the root expanded. List folders before files, each in name order.
The root is the first row and stands for the whole ting. Moving up from the
root row selects the ting name in the top header; Enter there opens the ting
list and Down returns to the root.

Each row shows its name, its own message count (`✉ 12`, hidden at zero) and its
active workflow as a glyph: `○` pending, `◐` in progress. A folder shows how
many active workflows lie below it in a form clearly distinct from message
counts (`◐ 5 wf`), including while collapsed. The message count covers the node
itself, which is what the server reports.

New rows, moves and removals appear as they happen without moving the selection.
If the selected node disappears, select its nearest surviving neighbour or
parent. A selected node that moves is followed by its resource ID when its new
parent is loaded.

With both panes visible, the canvas follows the selection after about 150 ms, so
holding an arrow key does not open a view per row.

### Canvas

The header shows the path and the two view names, with the current one
highlighted. A node with an active workflow always has a second line with the
state, assignee (or `unassigned`) and description; a folder with active
workflows below it states that in words (for example `2 active workflows below`).
Files open in File view and folders in Chat. Folders have no File view.
Switching views with Tab updates the preferred view; stepping across tree rows
with Shift+↑/↓ keeps focus and the preferred view (a folder shows Chat without
forgetting that File was preferred).

**Chat** on a file shows messages addressed to it, by resource ID so they
survive moves. Chat on a folder shows only messages addressed to that folder
itself (matching the message count in the tree; at `/` that means messages
addressed to `/`). Pressing `Ctrl+O` toggles including everything below the
folder (at `/` that is every message in the ting, including direct ones), with
relative path labels as before. The choice is remembered per folder while the
TUI runs, and scroll positions and cached content are kept separate per scope.
A quiet line in folder chat states the current scope and `Ctrl+O` (and the
empty state offers it too); files have no such line. Sending always goes to
the folder itself in both scopes.

A message shows the sender, the local time, the TLDR and the body as Markdown.
Name direct recipients, and make messages addressed to you stand out calmly.
Consecutive messages from one sender within five minutes share a header. A
reply names what it answers. Show a date line between days. Load older messages
when scrolling near the top. New messages never move what is being read.
Scrolled back, show `↓`, and `↓ new` once something arrives.

**File** renders Markdown files as Markdown and other text literally with line
numbers. It updates live and keeps its scroll position. Binary files and text
above the 64 KiB inline limit show their kind, size, owner and update time.

### Composer

Sender names render in the palette's accent signal colour so they stand apart from message text, distinct from links, code, warnings and errors. Leave one empty line between the last message and the composer when the chat is scrolled to the bottom.

The composer sits in its own filled panel with half-cell top and bottom padding
(as in Spinor), visually separated from the bottom hint line. It belongs to the
selected node, and so does its draft. Its placeholder names the destination.
Enter sends. Shift+Enter, Ctrl+J and Alt+Enter insert a newline (`Ctrl+J` is the fallback where the terminal cannot report `Shift+Enter`). Paste never
sends.

The first line becomes the TLDR and any remaining text the body, as in a Git
commit. If the first line exceeds 1,024 characters, keep the draft and say so.
Replies are not part of the first version.

Typing `@` at the start of a word in the composer opens a small list of the
ting's actors above it, filtered as you type, online first, showing name,
online state and description (excluding yourself and closed actors, and
distinguishing actors with the same name). `↑`/`↓` choose, `Enter` or `Tab`
adds that actor to the recipient line above the composer (for example
`To /release · Bea, Mira`) and removes the typed `@query` from the draft —
nothing about the recipient is inserted into the message text. `Esc` closes
the picker and leaves what was typed as literal text; typing a space or a
non-matching query closes it automatically, and once closed for an `@word` it
does not reopen for that word. `@` inside a word (such as an email address)
and pasted text never open the picker. The recipient line is the only source
of explicit recipients alongside the current node; editing text never changes
recipients, `Backspace` at the very start of the text removes the last
recipient, and choosing someone already listed changes nothing. Recipients
belong to the draft and survive switching nodes, switching tings and failed
sends; if a recipient closed in the meantime, keep the draft and say who.

Clear the draft only after the server accepts the message. On failure keep it
and show the reason. A retry of the same text reuses its idempotency key.

Without an identity, replace the composer with one line:
`Read-only · set TING_IDENTITY to join`.

## Keys

| Key | Action |
| --- | --- |
| Enter | Tree: open the node and move to the canvas (File for files, Chat for folders). Header: open the ting list. Composer: send |
| Shift+Enter, or c in the tree | Tree: open the node in Chat and move to the canvas |
| Esc | Close an overlay, otherwise return to the tree |
| Tab | Switch Chat / File for the current node from either pane |
| ↑ ↓, j k | Tree: move (↑ from `/` selects the ting header). Canvas: scroll. Composer: move between draft lines, then scroll Chat at the first or last line |
| Shift+↑ / Shift+↓ | Select the previous / next visible tree row from anywhere, keeping focus and preferred view |
| → l / ← h | Tree: expand or enter the first child / collapse or go to the parent |
| Ctrl+O | Folder chat: toggle this folder only / include everything below |
| Ctrl+P, or / in the tree or file view | Quick open |
| PgUp PgDn | Scroll the canvas |
| Home End | Tree and file view: first and last. Composer: line start and end |
| Ctrl+Home Ctrl+End | Chat: oldest loaded and newest |
| Ctrl+T | Switch ting |
| ? outside text fields, F1 anywhere | Help |
| q in the tree, Ctrl+C anywhere | Quit |

Letters are only shortcuts outside a text field. Ctrl+U and Ctrl+D belong to
the text field, not canvas scrolling.

The wheel scrolls what is under the pointer. Clicking selects a tree row, toggles
a folder marker, picks a view name or focuses a pane.

## Quick open

Ctrl+P opens a centred panel with one input and two groups.

1. **Names** fuzzy-matches paths across the whole ting, not just loaded folders.
2. **Search** shows results from Ting's own search for the same text.

The TUI passes the text to Ting unchanged and shows what comes back, including
any error text. It does not interpret, describe or filter the query. Debounce
search by about 200 ms and drop responses for superseded input. Arrows move
across both groups. Enter opens the node, expanding its parents. Esc closes and
changes nothing.

## Identity

Identity follows the client's normal [selection rules](identity.md#client-selection).

- **No identity:** browse everything through [reads without an identity](live.md).
  Nothing is written, and there is no feed or presence.
- **An identity without an IAM:** before opening a ting, ask for a name
  (required) and a description (optional), then register it as `human`. Escape
  continues read-only for this run.
- **An IAM:** opening a ting joins it, without asking.

With an IAM, hold a connection lease while the TUI runs so others see the person
online. Renew it well within its 45 seconds and release it on exit. If another
connector already holds the lease, the server answers 409. Leave it alone, keep
working and try again occasionally.

Never poll connection events or confirm delivery. That would move the feed read
mark past messages the person has not seen. A later version can use that mark to
show unread content and offer full catch-up.

## Choosing a ting

Select from the argument, then `TING_IN`. Otherwise open the only ting if there
is just one, or show a picker with title, slug and description.

## Data

One `/v1/live` socket carries every view. On connection and on every change,
send the complete set in `replace` with a new generation.

| View | Query |
| --- | --- |
| Ting list | `tings` |
| Each expanded folder | `resources` on its direct children with `children`, `workflow` and `messages` |
| Root row | `resource` at `/` with the same fields |
| Folder rollups | `workflows` for the ting |
| Names and presence | `actors` with filter `all` |
| Chat | `messages` with bodies, limit 50 |
| File | `resource` by ID with `content`, only while File view is shown |

- Ask for direct children with the pattern `<folder>/*`. Escape glob characters
  (`* ? [ ] { } \`) in real paths.
- For folder chat use `to: "/{design,design/**}"`. For the root omit `to`.
- The socket allows 64 views. Keep at most 50 folder views, dropping expanded
  folders farthest from the visible rows and reloading them when they return.
- A listing holds 500 rows. When `more` is set, add a final row saying so.
- Page older messages with `POST /v1/query` and `before`.
- Keep loaded chats and files, with their scroll positions, cached per ting for
  30 minutes after they were last viewed (within a memory bound). Returning to
  a node shows the cached view at once where the person left it (or at newest
  if left following the bottom), then updates in place from the live view
  without a flash or jump. Never show stale content as current: replace on
  revision change or fresh snapshot, and clear the cache for deleted or
  inaccessible nodes. Show a loading message only when nothing is cached and
  one second has passed.
- Quick open pages `/**` with `start` for names (noting the 10,000-path cap
  whenever it applies) and uses the `search` query.
- Reconnect with backoff from 1 to 15 seconds, signing a fresh request. Keep
  showing the last data, mark it as `reconnecting` in the status line and replace
  it when new snapshots arrive.
- An error on one view affects that view only. A revoked token or closed
  identity stops retrying and explains what happened.

Everything received is untrusted. Strip control characters and escape sequences
before drawing, including from names, paths and errors. Never open links or run
anything found in content.

## Implementation

Code lives in `client/src/tui/`. The client is synchronous, so use threads and
channels, not an async runtime.

| Module | Owns |
| --- | --- |
| `mod.rs` | Entry point, terminal setup and restore, event loop |
| `net.rs` | Live socket thread, request thread and lease thread |
| `model.rs` | Typed rows and view state. Applies snapshots, upserts, removals and appends |
| `app.rs` | Selection, focus, drafts and key handling. No I/O or drawing |
| `ui/` | Drawing from app state only |
| `theme.rs`, `markdown.rs`, `text.rs` | Ported from Spinor's `src/interfaces/tui` |

The UI thread never waits on the network. Keys produce requests, and network
events update the model. Draw at once after input and otherwise at most about
six times a second. Draw nothing while idle. Restore the terminal on exit, error
and panic. Nothing else may write to the terminal while the TUI runs, including
the client's server warnings.

Use the same family of tools as Spinor's TUI (Ratatui, crossterm,
`ratatui-textarea`, `pulldown-cmark` and `TestBackend` tests) on current stable
releases, and keep future integration easy where it costs nothing: pass the
theme as a `Palette`, draw into a given area rather than assuming the whole
terminal, and keep `App` state separate from terminal ownership and the event
loop.

The rest of the CLI must keep working without a terminal. `ting tui` without one
fails with a short explanation.

## Checks

- Unit tests for the model, key handling and escaping.
- Rendered-buffer tests at 120x40, 80x24 and 50x16 in both themes.
- An end-to-end test that runs the binary in a pseudo-terminal against a real
  `tingd`: anonymous browsing, first registration, sending, live updates,
  reconnecting after a restart and a clean exit.

# Run Python scripts with Monty

Use `monty` inside `ting exec`. Each invocation runs a fresh Python subset
with the shell's current directory and staged files. Use `print()` for output.

```sh
ting exec 'monty -c "print(sum(range(10)))"'
ting exec --read-only 'monty /scripts/check.py'
```

Check for required files before signaling readiness. Pass code on stdin
with a quoted heredoc. This example runs once when invoked.

```sh
ting exec --read-only <<'BASH'
monty <<'PY'
from pathlib import Path
required = ["/design.md", "/approval.md"]
missing = [p for p in required if not Path(p).is_file()]
print("Waiting for " + ", ".join(missing) if missing else "Ready")
PY
BASH
```

Use `pathlib`, `json`, `csv` or `re`. There is no package installation,
local module import, network, subprocess or
`sys.stdin`. Use files for input data and `/tmp` for scratch space.
Monty has a 32 MiB memory budget and shares the shell's five seconds.
Use `set -e -o pipefail` to stop on errors. A failing final shell status
discards staged edits and sends.

Put text commands directly in `/.config/scripts/bin`. Start a shell
command with `#!/bin/sh` or a Monty command with `#!/usr/bin/env monty`.
Builtins win. Use `$1` in shell and `argv[1]` in Monty. For file execution
`argv[0]` is the script path. Give the command a leading comment block
or a module docstring. Inspect shared commands before invoking them.
They use your permissions. See `ting skill automation` for event handlers.

```sh
ting scripts
ting scripts review-status
ting exec --read-only 'review-status /projects/demo'
```

Read a file with `open(path).read()` or `Path(path).read_text()`. In an
automation handler, `resource(path)` also has the custom `fields` set with
`ting meta --set`, and `workflow.get(id)` returns a workflow's state,
assignee and description. See `ting skill automation`.

## Follow a change back to its source

Manual scripts and handlers can use these local reads with `resource.read`.
Each runs in the current step. Messages include their bodies, sender IDs,
references and thread IDs. A message ID or a qualified reference works for
`message.get(ref)` and `message.thread(ref)`. A missing or hidden message
returns `None` from `get`.

```python
from ting import history, message, resource, search

page = message.list(to="/decisions/**", limit=20)
while True:
    for post in page.items:
        print(post.seq, post.reference, post.tldr)
    if page.complete:
        break
    page = page.next()
print("Checked through event", page.through)
```

Use `message.list(sender="me")` for your own posts. A `to` filter accepts a
direct IAM, `"me"`, a stable resource ID or a path pattern at posting time.
Open message queries include staged sends last. Those have `seq=None` until
commit. Finish paging before staging more sends or restart the query.

Use `history(after=0, through=None)` for the visible event journal. It uses
the same boundaries as message pages. `after` is exclusive and `through`
inclusive. The first page fixes the upper sequence, so later pages ignore
new posts. Supply `through` to read only committed evidence. Save
`page.through` as a coverage marker only after processing the last page.
Event and message pages accept `limit=1` through `500`, defaulting to 128.

Use `search("exception", scope="/articles")` for ranked matches or
`resource.list("/articles/**")` for an inventory in path order. For a file,
`resource.history(ref)` lists content revisions newest first, including
the `available` flag. Read current text with `resource.read(ref)` or
supply `revision=...` to read that exact version. An unavailable revision
raises an error. Use a stable resource ID to follow moves or recover a
deleted file's retained revisions. These three collections use the same
`.items`, `.complete`, `.next()` interface. Their full selection must fit
the script budget and 8,192 results. Narrow the scope for larger tings.

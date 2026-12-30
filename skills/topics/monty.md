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

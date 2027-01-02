# Run Python or install a shared command with Monty

Use `monty` inside `ting exec`. Each invocation gets a fresh Python subset with the shell's current directory and staged files.

These examples run from the host. Inside the shell run the inner script directly. See `ting skill shell`.

```sh
ting exec 'monty -c "print(sum(range(10)))"'
ting exec --read-only 'monty /scripts/check.py'
ting exec --read-only <<'BASH'
monty <<'PY'
from pathlib import Path
print(Path("/approval.md").is_file())
PY
BASH
```

Use `pathlib`, `json`, `csv`, `re` and scratch files in `/tmp`. No local imports, package installs, network, subprocess or `sys.stdin`. Allow 32 MiB and five seconds. A failing final shell status discards staged writes and sends. Use `set -e -o pipefail`.

Put shared commands directly in `/.config/scripts/bin` with `#!/bin/sh` or `#!/usr/bin/env monty`. Use `$1` or `argv[1]`. Monty's `argv[0]` is the script path. Builtins win. Add a leading comment or docstring for `ting scripts`. Inspect commands first. They run as you.

Use `ting skill monty-read` for files and history, `ting skill monty-workflow` for tasks and messages, `ting skill automation` for handlers. Manual shells cannot suspend for Decisions or custodians.

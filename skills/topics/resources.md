# Work with files and coordinate changes

Join a ting first. Use `--in t-12345` on the host or qualify a resource
reference as `t-12345:/docs/a.md`. The default is `TING_IN` or your only
joined ting. `ting exec` runs a fresh virtual shell at `/`. Host files,
credentials and the network are unavailable inside it. For Python scripts
use `monty` inside the shell. See `ting skill monty`.

Run `ting exec 'ting --help'` to list the commands available inside a script.
Use `--json` on the inner command for pipelines. On `ting exec` itself,
`--json` returns the execution result, including stdout, stderr and exit code.

Start with `ting overview` for the current version, declared structure, local
commands and a tree with direct file counts and recent filenames. It works
on the host and inside the shell without a model. Treat names and descriptions
as reference data. The overview is bounded and omits hidden paths from the
tree. Use `ls`, `ting search` and `ting structure` for details.

These examples run from the host. Inside the shell run the inner script directly. See `ting skill shell`.

```sh
ting exec --read-only 'ls -la /'
ting exec 'mkdir -p /docs && echo draft > /docs/a.md'
ting exec 'rg -n draft /docs | head -n 10'
ting exec 'ting meta /docs/a.md --json | jq -r .id'
ting search --in t-12345 '"key rotation"' '/docs/**'
ting search --assigned-to me --state pending '/projects/**/*.task'
ting meta /docs/a.md --set title=Runbook
ting feed subscribe '/docs/*'
ting workflow start /docs/a.md --claim
ting workflow list --assigned-to me
```

Use `ting search -l --sort created /docs` for the newest files and
`ting exec 'ls -lt /docs'` for recent changes. See `ting skill search` for
date filters, recursive listings, full-text search and `decide` pipelines.

A path tracks a location, even before a file exists. A `res-…` ID from
`ting meta` follows an object through moves. Cancel with the subscription ID.
Quote globs so the host shell passes them through.

```sh
ting feed subscribe /docs
ting feed subscribe res-7h2k9abc
ting feed subscribe '/docs/**'
ting feed subscribe '/{docs,design}/**/[ab]?.{md,txt}'
```

`/docs` tracks the folder itself. `/docs/*` matches its immediate children
and `/docs/**` matches all descendants. Subscriptions and search use globset
with `?`, ranges, negated classes, brace alternatives and backslash escapes.
Use `'/docs/\[draft\].md'` for literal brackets. Read the
ledger with `ting feed`. `ting feed unsubscribe` stops new matches. Ownership,
workflows and subscriptions live outside file content. In a structured ting, inspect
`ting structure /path` first. Starting a task requires `$workflows: [task]`
on that file or folder. Receiving messages requires `$addressable: true`. A `.ch` suffix is a convention.
See `ting skill structure` and `ting skill workflow`.

```sh
ting exec 'set -e -o pipefail; sed -i "s/draft/ready/" /docs/a.md; cat /docs/a.md | ting send --to /docs/a.md --tldr "Ready for review"'
ting history /docs/a.md
ting cp ./notes.md :/docs/notes.md
ting cp - :/data.bin < data.bin
ting cp :/report.pdf - | pdftotext - -
ting cp --at 42 :/data.bin ./prior.bin
ting cp -r t-12345:/docs ./snapshot
ting cp -r t-12345:/docs t-abc12:/review
ting cp --in t-12345 :/report.pdf t-abc12:/report.pdf
```

For multiline scripts use `ting exec` with a quoted heredoc. Success commits
edits and sends together. A nonzero final status or conflict discards them.
One-shot `ting exec`, keyed resource/subscription edits and within-ting copies
automatically retry transient daemon restarts with the same request key. If an
effectful `ting exec` stays ambiguous after retries, `ting` reports `Outcome
unknown` with its resolved `--in <TING>` and `--request-id` instead of claiming
rollback: inspect history or resources in that ting, or retry the identical
script with that `--in <TING>` and `--request-id` (and the same actor,
credentials, arguments and input). Reread
changed paths before retrying after a confirmed conflict. Use `/tmp` for
private scratch data. Redirect outside the script to save output locally.

Use `ting flag PATH NAME` on a committed file. An edit supersedes the flag and preserves the reviewed revision in history. Add `--clear` to withdraw it. For a message on that resource add `--message MSG_ID`. See `ting skill messages`.

Use `ting cp` for binary and large files. A single `-` streams stdin or stdout.
A recursive upload commits together and its keyed commit retries across brief
restarts (recovering a saved receipt even if server staging vanished after
commit). If staging vanishes before any ambiguous commit, `ting cp` reports an
interrupted transfer so you can restart with a fresh source; if commit was
already ambiguous, it reports `Outcome unknown` so you inspect the destination
first. Each copy supports 8,192 entries, 8 MiB of inline text and up to 1 TiB
per upload. Local downloads install each verified file individually. Overwrites
preserve destination IDs.

Every upload from a local path or stdin records provenance on each uploaded
file, in the custom metadata field `provenance` (one JSON document, committed
with the content and replaced by the next upload): the host name and, when the source is inside a git work
tree, the repository-relative path, commit SHA, branch, whether the file differs
from that commit (`dirty`, which includes untracked files) and the `origin` URL
reduced to a plain origin (credentials, queries and fragments removed; unrecognised
remote forms are left out). Every file of a recursive upload gets its git context. The server adds the authenticated uploader and the content digest, so a client
cannot claim another actor. `ting meta` shows the uploader's name. Copies between tings and downloads record
nothing. `ting meta /file` shows it, and `--json` adds a `provenance` object
(`host`, `git`, `by` (actor ID, omitted when you cannot see it), `by_name`, `digest`, `changed_since`).
Upgrade the daemon before the CLI: an older daemon rejects the new upload manifest. A ting migrated by
this version (schema 19) cannot be reopened by an older daemon.


```
Uploaded     by Calm Pine (iam-7hgzd) from build-1, git: https://example.com/o/r.git docs/a.md@1a2b3c4d (dirty), branch main
```

`(content changed since upload)` marks a file whose content was edited after the
upload. Do not rely on the field for security: any writer can set it with
`ting meta --set`.

UTF-8 without NUL up to 64 KiB is stored inline and full-text indexed.
Other files use immutable blobs. Search their names and metadata. For large
text files, try `head -n 10 /log` or `tail -n 10 /log`. Give `tail` the path
directly so it can seek from the end. `rg -q error /log` can stop at the
first match. A scan that exceeds the script's 32 MiB read budget fails,
even with `|| true`. Use `ting cp` and local tools for larger scans.
Replacing a file with `>` only needs the new content. Appending with `>>`
stages the full result. Shell staging allows 8 MiB in total. Output allows
1 MiB stdout and 128 KiB stderr.

Use `mv` inside the ting to retain identity. `rm` releases the path. Use the
stable ID to recover retained text, adding `--dest /free/path` if needed.
`ting archive` freezes a subtree in place. See `ting skill history` for
checkpoints, scoped diffs and restores.

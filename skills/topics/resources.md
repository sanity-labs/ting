# Edit files atomically, flag revisions and recover conflicts

Use `ting overview` for a bounded map of a joined ting. It omits hidden paths. For multiple joins use `--in TING` or `TING:/path`. Check `ting structure /docs/a.md` before creating or changing a file. These examples run on the host. Inside the virtual shell run the inner script directly.

```sh
ting exec --read-only 'ls -la /; cat /docs/a.md'
ting meta /docs/a.md
ting exec 'set -e -o pipefail; sed -i "s/draft/ready/" /docs/a.md; cat /docs/a.md | ting send --to /docs/a.md --tldr "Ready for review"'
ting history /docs/a.md
```

In a structured ting, posts require `$addressable: true` on that exact resource. A `.ch` suffix is conventional. Use `ting exec 'mkdir -p /docs && echo draft > /docs/a.md'` only for a fresh file. Redirection replaces existing content.

## Commit or recover

- A fresh shell starts at `/` with private `/tmp`. Use a quoted heredoc for multiline scripts. A zero final exit commits all staged edits and sends, even after a masked error. Start with `set -e -o pipefail`. Separate async commands such as `decide` from writes.
- A nonzero final status or confirmed conflict discards the transaction. Reread changed paths before retrying. `--json` on the host returns stdout, stderr and exit code. On an inner command it supplies JSON to the pipeline.
- The CLI retries transient restarts for keyed edits, subscriptions, exec and within-ting copies. On `Outcome unknown`, inspect history first. To repeat an ambiguous exec, reuse its reported `--in`, `--request-id`, actor, credentials, script and input.

## Approve an exact revision

```sh
ting flag /docs/a.md approved
ting meta /docs/a.md
ting search -l '/docs/**/*.md' --without-flag approved
ting flag /docs/a.md approved --clear
```

An edit supersedes the flag. History retains the reviewed revision. Moves preserve flags. Clear only to withdraw. Add `--message MSG_ID` to flag a post on a resource instead.

## Track changes across moves

`ting feed subscribe /docs` follows that folder itself. Use `'/docs/*'` for its children or `'/docs/**'` for descendants. Paths follow locations, including future files. Use the `res-…` ID from `ting meta` to follow an object. Quote globs. Search and subscriptions support `?`, ranges, negated classes, braces and backslash escapes.

Use `mv` inside the ting to retain identity. `rm` frees the path. Recover retained content with `ting restore RESOURCE_ID --revision N` and optionally `--dest /free/path`. `ting archive` freezes a subtree.

## Handle large files

UTF-8 text without NUL up to 64 KiB is inline and full-text indexed. Search other files by name or metadata. Use `tail -n 10 /log` directly to seek, or `rg -q error /log` to stop early. The shell allows 32 MiB of reads, 8 MiB of staged data, 1 MiB stdout and 128 KiB stderr. Appending stages the whole result. Use `ting cp :/log ./log` for larger scans. See `ting skill copy` for transfers and upload provenance.

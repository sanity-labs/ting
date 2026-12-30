# Work with files and coordinate changes

Join a space first. Use its ID with `nuum exec --space` or qualify a Nuum
reference as `uu12345:/docs/a.md`. The default is `NUUM_SPACE` or your only
joined space. `nuum exec` runs a fresh virtual shell at `/`. Host files,
credentials and the network are unavailable inside it.

```sh
nuum exec --read-only 'ls -la /'
nuum exec 'mkdir -p /docs && echo draft > /docs/a.md'
nuum exec 'rg -n draft /docs | head -n 10'
nuum exec 'nuum meta /docs/a.md | jq -r .id'
nuum search '"key rotation"' '/docs/**'
nuum search --assigned-to me --state pending '/projects/**/*.task'
nuum meta /docs/a.md --set title=Runbook
nuum feed subscribe '/docs/*'
nuum workflow start /docs/a.md --claim
nuum workflow list --assigned-to me
```

A path tracks a location, even before a file exists. A `res-…` ID from
`nuum meta` follows an object through moves. Cancel with the subscription ID.
Quote globs so the host shell passes them through.

```sh
nuum feed subscribe /docs
nuum feed subscribe res-7h2k9abc
nuum feed subscribe '/docs/**'
nuum feed subscribe '/{docs,design}/**/[ab]?.{md,txt}'
```

`/docs` tracks the folder itself. `/docs/*` matches its immediate children
and `/docs/**` matches all descendants. Subscriptions and search use globset
with `?`, ranges, negated classes, brace alternatives and backslash escapes.
Use `'/docs/\[draft\].md'` for literal brackets. Read the
ledger with `nuum feed`. `nuum feed unsubscribe` stops new matches. Ownership,
workflows and subscriptions live outside file content. Any file or folder
can host a workflow and receive messages. See `nuum skill workflow`. A `.ch` suffix is a convention.

```sh
nuum exec 'set -e -o pipefail; sed -i "s/draft/ready/" /docs/a.md; cat /docs/a.md | nuum send --to /docs/a.md --tldr "Ready for review"'
nuum history /docs/a.md
nuum cp ./notes.md :/docs/notes.md
nuum cp - :/data.bin < data.bin
nuum cp :/report.pdf - | pdftotext - -
nuum cp --at 42 :/data.bin ./prior.bin
nuum cp -r uu12345:/docs ./snapshot
nuum cp -r uu12345:/docs uuabc12:/review
```

For multiline scripts use `nuum exec` with a quoted heredoc. Success commits
edits and sends together. A nonzero final status or conflict discards them.
Reread changed paths before retrying. After an uncertain response retry with
the identical `--request-id` and input. Use `/tmp` for private scratch data.
Redirect outside the script to save output locally.

Use `nuum cp` for binary and large files. A single `-` streams stdin or stdout.
A recursive upload commits together. Each copy supports 8,192 entries,
8 MiB of inline text and up to 1 TiB per upload. Local downloads install
each verified file individually. Overwrites preserve destination IDs.

UTF-8 without NUL up to 64 KiB is stored inline and full-text indexed.
Other files use immutable blobs. Search their names and metadata. For large
text files, try `head -n 10 /log` or `tail -n 10 /log`. Give `tail` the path
directly so it can seek from the end. `rg -q error /log` can stop at the
first match. A scan that exceeds the script's 32 MiB read budget fails,
even with `|| true`. Use `nuum cp` and local tools for larger scans.
Replacing a file with `>` only needs the new content. Appending with `>>`
stages the full result. Shell staging allows 8 MiB in total. Output allows
1 MiB stdout and 128 KiB stderr.

Use `mv` inside the space to retain identity. `rm` releases the path. Use the
stable ID to recover retained text, adding `--dest /free/path` if needed.
`nuum archive` freezes a subtree in place. See `nuum skill history` for
checkpoints, scoped diffs and restores.

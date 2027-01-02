# Find files by date or text and rank them with decide

Use `rg` for matching lines, `ting search` for ranked resources and `decide` to evaluate the contents of a small set of files. Run these examples inside the virtual shell. From a host, wrap each pipeline in `ting exec`. Custodians use the same commands in `exec`.

## Find lines or filenames

```sh
rg -n 'Acorn|Oak' /docs
rg -l Acorn /docs
```

`-n` includes line numbers. `-l` prints each matching file path once. Use the latter for pipelines that need to open whole files.

## Find new or recently changed files

Use `ls` for one directory and `rg --files` to include subdirectories.

```sh
ls -lt /docs                          # Latest changes first
ls -ltr /docs                         # Oldest changes first
rg --files --sortr created /docs | head -n 10
rg --files --sort created /docs       # Oldest files first
rg --files --sortr modified /docs     # Most recently changed first
find /docs -type f -mtime -7          # Changed in the past week
find /docs -type f -newerBm /marker   # Created after /marker was modified
```

Use `ting search` to combine dates with text, globs or metadata filters.

```sh
ting search -l --sort created /docs
ting search -l --sort created --reverse /docs
ting search -l --created-since 7d --sort created '/docs/**/*.md'
ting search -l Acorn /docs --updated-since 24h --sort updated
ting meta --json /docs/login.md | jq '{path, created_ms, updated_ms}'
```

Text matches default to relevance. Without text, the latest updates come first.
Both date sorts put newest first. Use `-r` or `--reverse` to reverse the order.
The two age filters accept durations such as `30m`, `24h` or `7d`. With both
filters, a resource must meet both conditions. Use `-a` to include hidden paths.

`ting meta` and JSON search hits expose `created_ms` and `updated_ms` in Unix
milliseconds. Creation follows the resource ID through moves and restores.
Content edits, metadata changes, moves and restores advance the update time.
A new copy starts with fresh dates. Overwriting an existing file keeps the
destination's creation time. Changes committed together share a timestamp.

## Search the full-text index

```sh
ting search 'Acorn login' /docs
ting search '"sign in"' '/docs/**/*.md'
ting search -l Acorn /docs --ext md --updated-since 7d
```

Ting indexes names, titles, descriptions and current inline text. A title can match even when the body never mentions Acorn. All terms must match. Keep the inner double quotes for an exact phrase. The default output includes excerpts. `-l` gives only file paths, in search order. The host CLI can also run `ting search` directly.

## Filter by file flags

After reviewing `/docs/login.md`, mark its current content as reviewed. Then
find Markdown files matching `login` that have been reviewed but not approved.
Both commands work directly on the host and inside `ting exec`.

```sh
ting flag /docs/login.md reviewed
ting search -l login '/docs/**/*.md' --with-flag reviewed --without-flag approved
```

Both options select files only and work without a text query. Repeat `--with-flag`
to require **all** the named flags. Repeat `--without-flag` to exclude files with
**any** of those flags. Names are literal and case-sensitive. Don't put the same
name on both sides.

Only flags on the current content count. Editing the content makes an old flag
show as `superseded` in `ting meta` and match `--without-flag`. Clearing a flag
also makes it absent. Moving a file or changing its metadata preserves its flags.

## Rank and test the evidence

```sh
rg -l Acorn /docs | decide --paths -s 'Acorn is the current product name.'
ting search -l Acorn /docs | head -n 8 | decide -p -q 'How do I sign in?'
decide -g '/docs/*.md' -g '/guides/**/*.md' -q 'How do I sign in?' \
  -s 'This page describes SSO.' -s 'This page covers password recovery.'
cat /notice | decide -s 'The notice lists exceptions.'
```

Use `-p` or `--paths` for one literal path per line, including names with spaces. Plain stdin counts as one document. The model receives the selected bodies and your instructions.

For question answering, narrow candidates before scoring and read the top `-q` results. For maintenance, scan the full scope in batches and repeat `-s` for each possible effect or exception. Check likely matches in every column before editing.

For a complete invocation from the host, keep the pipe inside `ting exec`.

```sh
ting exec 'ting search -l Acorn /docs | decide -p -q "How do I sign in?" --tsv | head -n 3'
```

Count one score per file for each `-s` and each `-q`. Use at most 32 files per command and 64 scores per exec, including loops. For 29 files and three statements, run the same glob in two exec calls with two statements then one. Compare unique returned paths against the inventory before claiming coverage. Include the final short batch. To check for omissions within one call, save sorted expected paths under `/tmp/expected`, extract returned paths with `jq -r '.items[].path' /tmp/result.json | sort -u > /tmp/seen`, then run `comm -23 /tmp/expected /tmp/seen`.

`-q` sorts by descending relevance. Each `-s` adds a probability in argument order. Scores range from 0 to 1. Use the labeled table for reading, `--tsv` for pipelines or `--json` for statements and source revisions. See `ting skill decisions` for model roles, limits and Monty examples. `rg` and `ting search` work without a model.

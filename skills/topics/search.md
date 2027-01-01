# Find files with rg, full-text search and decide

Use `rg` for matching lines, `ting search` for ranked resources and `decide` to evaluate the contents of a small set of files. Run these examples inside the virtual shell. From a host, wrap each pipeline in `ting exec`. Custodians use the same commands in `exec`.

## Find lines or filenames

```sh
rg -n 'Acorn|Oak' /docs
rg -l Acorn /docs
```

`-n` includes line numbers. `-l` prints each matching file path once. Use the latter for pipelines that need to open whole files.

## Search the full-text index

```sh
ting search 'Acorn login' /docs
ting search '"sign in"' '/docs/**/*.md'
ting search -l Acorn /docs --ext md --updated-since 7d
```

Ting indexes names, titles, descriptions and current inline text. A title can match even when the body never mentions Acorn. All terms must match. Keep the inner double quotes for an exact phrase. The default output includes excerpts. `-l` gives only file paths, in search order. The host CLI can also run `ting search` directly.

## Rank and test the evidence

```sh
rg -l Acorn /docs | decide --paths -s 'Acorn is the current product name.'
ting search -l Acorn /docs | head -n 8 | decide -p -q 'How do I sign in?'
decide -g '/docs/*.md' -g '/guides/**/*.md' -q 'How do I sign in?' \
  -s 'This page describes SSO.' -s 'This page covers password recovery.'
cat /notice | decide -s 'The notice lists exceptions.'
```

Use `-p` or `--paths` for one literal path per line, including names with spaces. Plain stdin counts as one document. Limit candidates **before** scoring to save model calls. The model receives the selected bodies and your instructions. Check the top files before acting.

For a complete invocation from the host, keep the pipe inside `ting exec`.

```sh
ting exec 'ting search -l Acorn /docs | decide -p -q "How do I sign in?" --tsv | head -n 3'
```

`-q` sorts by descending relevance. Each `-s` adds a probability in argument order. Scores range from 0 to 1. Use the labeled table for reading, `--tsv` for pipelines or `--json` for statements and source revisions. See `ting skill decisions` for model roles, limits and Monty examples. `rg` and `ting search` work without a model.

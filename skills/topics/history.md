# Diff changes, inspect an approved revision or restore a file

Keep one integer per ting and review scope. Read the current version first.
Use it as the upper bound throughout the review. Save it only after success.

```sh
ting history current
ting history changed '/docs/**' --since 1700 --until 1842
ting history diff '/docs/**/*.md' --since 1700 --until 1842
ting history show /docs/auth.md --at 1842
```

Start at 0. `--since` excludes that version. `--until` includes it and defaults
to the request snapshot. `--json` gives both bounds. Use `current --in t-12345`
and qualified paths like `t-12345:/docs/**` for multiple joins.

`changed` lists each touched ID once. A added, M modified (including metadata),
R renamed, D deleted, T created and deleted within the range. Either side of a
move can match. `diff` compares the selected text at both ends. Entries and
exits appear as additions and deletions. Quote globs as for subscriptions.

```sh
ting history /docs/auth.md
ting history res-7h2k9abc --revision 14
ting restore res-7h2k9abc --revision 14
```

`show --at` resolves the historical path. `--revision` selects an exact
content revision. Both print inline text or a blob download command.
Use `ting cp --at 1842 :/clip.mp4 ./prior.mp4` to fetch exact bytes.
Diff summarizes blobs by type and size. Old content expires after 30 days by default. If a
diff needs expired text it fails. Rebuild from a fresh checkpoint using
`changed --since 0` and `show --at` on live files.

## Find the version approved before an edit

Use `ting history PATH` to identify the flagged content revision, then `ting history RESOURCE_ID --revision N` to read it.

`ting flag PATH approved` marks the current content revision. Edits and restores leave it superseded. Moves preserve it. `ting meta PATH` shows the latest assertion, `ting history PATH` shows recorded sets and withdrawals by revision. Use `ting flag PATH approved --clear` to withdraw.

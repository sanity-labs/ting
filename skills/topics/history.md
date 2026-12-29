# Review changes since a checkpoint

Keep one integer per space and review scope. Read the current version first.
Use it as the upper bound throughout the review. Save it only after success.

```sh
nuum history current
nuum history changed '/docs/**' --since 1700 --until 1842
nuum history diff '/docs/**/*.md' --since 1700 --until 1842
nuum history show /docs/auth.md --at 1842
```

Start at 0. `--since` excludes that version. `--until` includes it and defaults
to the request snapshot. `--json` gives both bounds. Use `current --space uu12345`
and qualified paths like `uu12345:/docs/**` for multiple joins.

`changed` lists each touched ID once. A added, M modified (including metadata),
R renamed, D deleted, T created and deleted within the range. Either side of a
move can match. `diff` compares the selected text at both ends. Entries and
exits appear as additions and deletions. Quote globs as for subscriptions.

```sh
nuum history /docs/auth.md
nuum history res-7h2k9abc --revision 14
nuum restore res-7h2k9abc --revision 14
```

`show --at` resolves the historical path. `--revision` selects an exact
content revision. Both print inline text or a blob download command.
Use `nuum cp --at 1842 :/clip.mp4 ./prior.mp4` to fetch exact bytes.
Diff summarizes blobs by type and size. Old content expires after 30 days by default. If a
diff needs expired text it fails. Rebuild from a fresh checkpoint using
`changed --since 0` and `show --at` on live files.

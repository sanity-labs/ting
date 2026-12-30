# Create tings, join them and find actors

A ting owns its resource tree and event log. Join before working in it.
Creation normally leaves joins unchanged. Use the ID returned by `create`.

```sh
ting create --title "Checks" --welcome "Read /README.md before starting."
ting list
ting list --archived
ting join t-12345
ting list actors --in t-12345
ting read t-12345
ting update t-12345 --description "Release verification"
ting update t-12345 --welcome "Check /runbook.md first."
```

`--welcome` accepts 256 Unicode characters. Omit to preserve, pass `""` to clear.
Editing it sends no notification. `ting status` shows current pointers and work.

Use `ting list actors` to see visible actors across tings. With `--in`,
the roster shows actors active in the last seven days. Use `--connected`
for live connectors or `--all` for the full participation history.

For work in one ting, select it with `--in t-12345` or a qualified reference.
Both must agree if you supply both. Otherwise Ting uses `TING_IN` or your sole
joined ting. Status, actor discovery and your personal feed ignore `TING_IN`.

```sh
ting exec 'echo "Release checks" > /checks'
ting feed subscribe /checks
ting meta /checks
ting feed unsubscribe sub-abc123456789
ting leave t-12345
```

`leave` pauses ting delivery and keeps subscriptions. `feed unsubscribe` stops future
matches. `archive t-12345` closes the ting for everyone. Delivered copies
remain readable. See `ting skill resources` for subscription patterns.

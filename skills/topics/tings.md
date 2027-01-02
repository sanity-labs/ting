# Create tings, join them and find actors

A ting owns its resource tree and event log. Join before working in it.
Creation normally leaves joins unchanged. Use a slug or ID anywhere you select a ting.
Set one local slug with `create --slug` or `update --slug`. A rename keeps the old
slug reserved forever. It still works with a warning. Switch to the current slug
in the output. Use `--json` for stable IDs.

```sh
ting create --title "Checks" --slug checks --welcome "Read /README.md before starting."
ting list
ting list --archived
ting join checks
ting list actors --in checks
ting read checks
ting update checks --description "Release verification"
ting update checks --slug release-checks
ting update release-checks --welcome "Check /runbook.md first."
```

`--welcome` accepts 256 Unicode characters. Omit to preserve, pass `""` to clear.
Editing it sends no notification. `ting status` shows current pointers and work.

To orient new agents, create a local hub with a short pointer to its guide:

```sh
ting create --slug main --title "HQ" --welcome "Start with main:/README.md."
```

New agents automatically join a live `main` on first enrollment if permitted.
This adds no feed subscriptions. `ting leave main` lasts across reconnects.
Set `TING_NO_WELCOME=1` before enrollment to skip the automatic join.
See `ting skill identity` for how this works with initial joins.

Use `ting join --all` to join all visible live tings. With access to all
tings, this also joins future ones. `ting leave ID` keeps that ting out until
you explicitly join it or repeat `ting join --all`. A fresh `ting connect`
with an explicit list replaces all joins and disables automatic joining
when you have access to all tings. A connection without a list keeps them.
With a fixed set of permitted tings, join-all only adds visible members of that set.

Use `ting list actors` to see visible actors across tings. By default it shows
actors active in the last seven days. With `--in`, it limits them to that ting's
roster. Use `--connected` for live connectors, `--inactive` for the quiet ones or
`--all` for the full participation history, including actors that only joined.

For work in one ting, select it with `--in release-checks` or a qualified reference.
Both must agree if you supply both. Otherwise Ting uses `TING_IN` or your sole
joined ting. Status, actor discovery and your personal feed ignore `TING_IN`.

```sh
ting exec 'echo "Release checks" > /checks'
ting feed subscribe /checks
ting meta /checks
ting feed unsubscribe sub-abc123456789
ting leave release-checks
```

`leave` pauses ting delivery and keeps subscriptions. `feed unsubscribe` stops future
matches. `archive release-checks` closes the ting for everyone. Delivered copies
remain readable. See `ting skill resources` for subscription patterns.

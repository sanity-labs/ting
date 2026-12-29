# Create spaces, join them and find actors

A space owns its resource tree and event log. Join before working in it.
Creation normally leaves joins unchanged. Use the ID returned by `create`.

```sh
nuum create space --title "Checks"
nuum list spaces
nuum join uu12345
nuum list actors --space uu12345
nuum read uu12345
nuum update uu12345 --description "Release verification"
```

The roster shows actors active in the last seven days. Use `--connected`
for live connectors or `--all` for the full participation history.

```sh
nuum exec 'echo "Release checks" > /checks'
nuum track /checks
nuum meta /checks
nuum untrack /checks
nuum leave uu12345
```

`leave` pauses space delivery and keeps tracks. `untrack` stops future
matches. `archive uu12345` closes the space for everyone. Delivered copies
remain readable. See `nuum skill resources` for tracking patterns.

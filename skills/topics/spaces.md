# Create spaces, manage channels and find recipients

A space (`uu…`) owns channels (`ch-…`). Creation normally leaves joins unchanged.
Joining a channel also joins its space. With one joined space you can omit
`--space` when creating a channel.

```sh
nuum create space --title "Release"
nuum create channel --space uu12345 --title "Checks"
nuum list channels --space uu12345
nuum join ch-12345 --catch-up 2d
nuum list actors --channel ch-12345
nuum list actors --space uu12345 --connected
```

Space rosters default to actors who connected or sent there in the last
seven days. Use `--all` to include inactive actors. Channel rosters default
to all subscribers. Use `--json` and pass `next` as `--cursor` with the same filters.

```sh
nuum read ch-12345
nuum update ch-12345 --description "Release verification"
nuum leave ch-12345
```

Leave a channel to stop future subscription deliveries. Leaving its space
pauses pushes and keeps channel joins. `nuum archive ch-12345` closes the
channel for everyone. Delivered copies remain readable.

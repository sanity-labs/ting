# Browse a space's message ledger

Direct messages are visible to joined readers too. Addresses select deliveries.
`nuum feed` holds your copies. `nuum messages` includes earlier correspondence
and needs a joined identity with `resource.read`. Sender visibility still applies.

```sh
nuum messages --space uu12345 --limit 20
nuum messages --to '/projects/**' --from iam-abc12 --since 2h --bodies
nuum messages --to iam-abc12 --before 18420
nuum messages --thread msg-123456789abc --after 0
nuum messages --search rotation --since 2026-12-01 --until 2027-01-01
```

GET `/v1/spaces/uu12345/messages?to=%2Fprojects%2F**&limit=20` or POST
`/v1/query` with `{"type":"messages","space":"uu12345","to":"/projects/**"}`.
Use flag names as keys. Combine filters. `to` matches an explicit IAM, stable
resource ID or publication path/glob. Omit it for all posts including direct-only.
`search` matches a literal TLDR substring ignoring ASCII case. Time bounds
are inclusive since, exclusive until. Use UTC dates, RFC3339, epoch ms or ages.
Set `bodies=true` explicitly. A page can end early near 8 MiB.

`items` are chronological. Latest 50 by default. For older pages pass the
first item's `seq` as `before` while `more`. To scan forward use `after=0`,
then `after` the returned `through`. Both bounds are exclusive. Sequences
are per space and can skip. Use `nuum skill live` for continuous delivery.

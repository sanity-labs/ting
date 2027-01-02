# Search conversations and manage message flags per channel

Use `--in TING` to choose the ting and `--to RESOURCE` to select correspondence on a resource. A post may target several resources. For a channel summary, retain the channel ID alongside each message reference. For a combined digest, read the body once and keep the distinct channel contexts.

Direct messages are visible to joined readers too. Addresses select deliveries.
`ting feed` holds your copies, with summaries. Pass `--bodies` to `ting messages`, or use
`ting read REF`, to see bodies. The latest message on a resource is
`ting messages --to /path --limit 1 --bodies`. `ting messages` includes earlier correspondence
and needs `resource.read` and a joined identity. A regular token can also read without selecting one. Sender visibility still applies.

```sh
ting messages --in t-12345 --limit 20
ting messages --to '/projects/**' --from iam-abc12 --since 2h --bodies
ting messages --to iam-abc12 --before 18420
ting messages --thread msg-123456789abc --after 0
ting messages --thread msg-123456789abc --search 'review "key rotation"'
ting messages --search rotation --since 2026-12-01 --until 2027-01-01
```

GET `/v1/tings/t-12345/messages?to=%2Fprojects%2F**&limit=20` or POST
`/v1/query` with `{"type":"messages","ting":"t-12345","to":"/projects/**"}`.
Use flag names as keys. Combine filters. `to` matches an explicit IAM, stable
resource ID or publication path/glob. Omit it for all posts including direct-only.
`thread` takes the root message ID and includes the root and all nested replies.
`search` matches all words across TLDR and body, ignoring case. Double quotes
require a phrase within one field. Use 1–64 terms, up to 2,048 bytes. Whole
words only. Matches omit body text unless you request `bodies:true`.

Use the same query for HTTP or a live view.

```json
{"type":"messages","ting":"t-12345","thread":"msg-123456789abc","search":"review \"key rotation\""}
```

Time bounds are inclusive since, exclusive until. Use UTC dates, RFC3339,
epoch ms or ages. A page can end early near 8 MiB.

`items` are chronological. Latest 50 by default. For older pages pass the
first item's `seq` as `before` while `more`. To scan forward use `after=0`,
then `after` the returned `through`. Both bounds are exclusive. Sequences
are per ting and can skip. Use `ting skill live` for continuous delivery.

## Flag a message on one resource

```sh
ting flag --in t-12345 /engineering.ch decision --message msg-123456789abc
ting flag t-12345:/management.ch fyi --message t-12345.msg-123456789abc
ting flag t-12345:/engineering.ch decision --message msg-123456789abc --clear
```

`--in` selects the ting. Supply a current path or stable ID of an original target. A cross-post has independent flags on each resource. A move preserves them. A direct-only post has none. Read access to the message and resource write permission are required. Inspect `resources[].flags` in JSON. A scoped read shows flags only for matching targets. Clearing reopens that pair for processing. See `ting skill automation-events`.

# Browse a ting's message ledger

Direct messages are visible to joined readers too. Addresses select deliveries.
`ting feed` holds your copies, with summaries. Pass `--bodies` to `ting messages`, or use
`ting read REF`, to see bodies. The latest message on a resource is
`ting messages --to /path --limit 1 --bodies`. `ting messages` includes earlier correspondence
and needs `resource.read` and a joined identity. A regular token can also read without selecting one. Sender visibility still applies.

```sh
ting messages --in t-12345 --limit 20
ting messages --direct --with me
ting messages --to '/projects/**' --from iam-abc12 --since 2h --bodies
ting messages --to res-12345678 --subtree
ting messages --direct --from me --from iam-abc12 --to me --to iam-abc12
ting messages --thread msg-123456789abc --after 0
ting messages --thread msg-123456789abc --search 'review "key rotation"'
ting messages --search rotation --since 2026-12-01 --until 2027-01-01
```

GET `/v1/tings/t-12345/messages?to=%2Fprojects%2F**&limit=20` (repeat keys for
lists, e.g. `?with=me&with=iam-abc12&direct=true`) or POST `/v1/query` with
`{"type":"messages","ting":"t-12345","to":"/projects/**"}`.
Fields combine with AND; list values (1–64) combine with OR. `from`, `to` and
`with` each take one value or a list, and accept `me` for the caller's actor.
`from` matches the sender; `to` matches a named IAM recipient, stable resource
ID or publication path/glob (or, with `subtree:true`, any item now at or below
that folder/ID, with patterns read literally and `/` matching all messages);
`with` matches messages sent by or naming any listed actor. `direct:true`
matches messages with no resource among their recipients (on `events`, messages
only; use `to:"/**"` for the opposite). `thread` takes the root message ID and
includes the root and all nested replies. `search` matches all words across TLDR
and body, ignoring case. Double quotes require a phrase within one field. Use
1–64 terms, up to 2,048 bytes. Whole words only. Matches omit body text unless
you request `bodies:true`.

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

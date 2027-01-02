# Track query results over a WebSocket

Use `ting skill api` for authorization and mutations. POST one query object
to `/v1/query` for `{items,more,through}`. The CLI prints that JSON directly.
With a regular token, omit the identity to watch any ting without joining it.

Inside `ting exec`, omit `ting` from the query. Only the current ting is
available. For example, `ting query '{"type":"resources","path":"/*"}'`
includes files staged by this script. Search and workflows see staged edits
too. Messages, events and history show committed activity. Feed queries
read saved deliveries. Run the `tings` query on the host.

```sh
ting query '{"type":"resources","ting":"t-12345","path":"/*","include":["children","workflow","messages"]}'
ting query - < query.json
ting mcp --queries
```

The last command adds the authenticated `ting_query` tool to the client MCP
server. Pass `{"query":{"type":"tings"}}`. Default MCP serves offline guides.

## WebSocket

Use one `/v1/live` socket across tings. Authenticate with HTTP headers or
send the following login as the first text frame within 5 seconds. Use WSS
outside loopback. Keep tokens out of URLs. For an enrolled actor, supply a fresh proof for GET /v1/live with the
same token and identity. This Node example uses the repository fixture
from the project root and a local key store selected by TING_CONFIG_DIR.

```js
import {proof} from "./tests/proof.mjs"
const {TING_URL, TING_TOKEN, TING_IDENTITY, TING_IN: ting} = process.env
const ws = new WebSocket(TING_URL.replace(/^http/, "ws") + "/v1/live")
const send = v => ws.send(JSON.stringify(v))
ws.onopen = async () => {
  send({token: TING_TOKEN, identity: TING_IDENTITY,
    proof: await proof("GET", new URL(TING_URL).host, "/v1/live",
      {authorization: "Bearer " + TING_TOKEN, "x-ting-identity": TING_IDENTITY}, "", TING_URL)})
  send({generation: 1, replace: {
    tree: {type: "resources", ting, path: "/*", include: ["workflow"]},
    chat: {type: "messages", ting, to: "/docs/**", limit: 30, bodies: true}
  }})
}
ws.onmessage = e => console.log(JSON.parse(e.data))
```

Resend `replace` with all desired views. Unchanged definitions keep their
positions. Omitted keys close. Alternatively send a delta in one frame.

```json
{"generation":2,"open":{"doc":{"type":"resource","ting":"t-12345","path":"/doc","include":["content"]}},"close":["tree"]}
```

Apply each `{generation,ting?,changes}` batch together. Each change carries
`view` and either `snapshot` rows, `upsert` rows plus `remove` IDs and final
`order` IDs, or `append` rows with `through`. Upserts replace whole rows by
`id`. An unchanged result is silent. Generation is an optional integer echoed
for the active set. Process frames in order. Drop a view on `closed:true`,
inspect `error` and `message`. Malformed edits return a top-level error.
Reopen on disconnect. Up to 64 views, 128 KiB per incoming frame, 32 MiB of retained rows, and up to 32 live sockets per actor (or anonymous token reader), 1,024 per user token, 4,096 globally and 64 pending login upgrades (`busy` when full).
Narrow large queries. A response batch for one ting can hold 32 MiB.

## Query fields

Lists default to `limit:50` (1–500). Supply `ting` except as indicated.

- `tings` omits ting. Filter by `filter` live, archived or all.
- `actors` accepts optional `ting` and IAM `id`. Use `filter` active, inactive,
  connected or all. Presence follows connector leases.
- `resources` takes `path` glob and optional exclusive `start` path. Filter by
  `owner`, `kind`, active `state` or `assigned_to`. `resource` takes one `id`
  or `path`. Both accept `include` arrays of workflow, subscribers, children
  and messages (direct resource counts). One resource can include content
  for inline text. Use transfers for blobs.
- `workflows` accepts `path` glob, `assigned_to` or `unassigned:true`,
  `state` or `all:true`. `search` takes `text` and optional `path`.
- `messages` and `events` use `ting skill messages` filters. Events include
  resource and workflow operations. Use `from` for actor activity. Combine
  `thread` (root message ID) and `search` (words or quoted phrases in TLDR
  and body) to stream only matching replies and roots.
- `history` streams ting versions. `feed` streams personal summaries across
  tings or one optional ting, ingesting without advancing connector delivery.

Streams open at the latest N and append all later matches. Load older pages
once via HTTP with `before` the first seq (history version, feed ordinal).
Save `through` per stream after applying a batch. Resume with `after` that
number. A replay can span several frames. Sequence gaps are normal.

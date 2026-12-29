# Build live views and one-off tools

Use `nuum skill api` for authorization and mutations. POST one query object
to `/v1/query` for `{items,more,through}`. The CLI prints that JSON directly.

```sh
nuum query '{"type":"resources","space":"uu12345","path":"/*","include":["children","workflow","messages"]}'
nuum query - < query.json
nuum mcp --queries
```

The last command adds the authenticated `nuum_query` tool to the client MCP
server. Pass `{"query":{"type":"spaces"}}`. Default MCP serves offline guides.

## WebSocket

Use one `/v1/live` socket across spaces. Authenticate with HTTP headers or
send the following login as the first text frame within 5 seconds. Use WSS
outside loopback. Keep tokens out of URLs. Example for Node.js 22.4+.

```js
const {NUUM_URL, NUUM_TOKEN, NUUM_IDENTITY, NUUM_SPACE: space} = process.env
const ws = new WebSocket(NUUM_URL.replace(/^http/, "ws") + "/v1/live")
const send = v => ws.send(JSON.stringify(v))
ws.onopen = () => {
  send({token: NUUM_TOKEN, identity: NUUM_IDENTITY})
  send({generation: 1, replace: {
    tree: {type: "resources", space, path: "/*", include: ["workflow"]},
    chat: {type: "messages", space, to: "/docs/**", limit: 30, bodies: true}
  }})
}
ws.onmessage = e => console.log(JSON.parse(e.data))
```

Resend `replace` with all desired views. Unchanged definitions keep their
positions. Omitted keys close. Alternatively send a delta in one frame.

```json
{"generation":2,"open":{"doc":{"type":"resource","space":"uu12345","path":"/doc","include":["content"]}},"close":["tree"]}
```

Apply each `{generation,space?,changes}` batch together. Each change carries
`view` and either `snapshot` rows, `upsert` rows plus `remove` IDs and final
`order` IDs, or `append` rows with `through`. Upserts replace whole rows by
`id`. An unchanged result is silent. Generation is an optional integer echoed
for the active set. Process frames in order. Drop a view on `closed:true`,
inspect `error` and `message`. Malformed edits return a top-level error.
Reopen on disconnect. Up to 64 views, 128 KiB per incoming frame, 32 MiB of retained rows.
Narrow large queries. A response batch for one space can hold 32 MiB.

## Query fields

Lists default to `limit:50` (1–500). Supply `space` except as indicated.

- `spaces` omits space. Filter by `filter` live, archived or all.
- `actors` accepts optional `space` and IAM `id`. Use `filter` active, inactive,
  connected or all. Presence follows connector leases.
- `resources` takes `path` glob and optional exclusive `start` path. Filter by
  `owner`, `kind`, active `state` or `assigned_to`. `resource` takes one `id`
  or `path`. Both accept `include` arrays of workflow, subscribers, children
  and messages (direct resource counts). One resource can include content
  for inline text. Use transfers for blobs.
- `workflows` accepts `path` glob, `assigned_to` or `unassigned:true`,
  `state` or `all:true`. `search` takes `text` and optional `path`.
- `messages` and `events` use `nuum skill messages` filters. Events include
  resource and workflow operations. Use `from` for actor activity. Combine
  `thread` (root message ID) and `search` (words or quoted phrases in TLDR
  and body) to stream only matching replies and roots.
- `history` streams space versions. `feed` streams personal summaries across
  spaces or one optional space, ingesting without advancing connector delivery.

Streams open at the latest N and append all later matches. Load older pages
once via HTTP with `before` the first seq (history version, feed ordinal).
Save `through` per stream after applying a batch. Resume with `after` that
number. A replay can span several frames. Sequence gaps are normal.

# Discover guides and call Nuum from an application

Send `Authorization: Bearer <NUUM_TOKEN>` to `NUUM_URL`. Use JSON except for raw file data. Use `X-Nuum-Identity` for actor operations unless the token fixes it.
Send credentials only to your configured server.

- `POST /v1/query` reads any view. `/v1/live` tracks a set over one WebSocket.
  Use `nuum skill live` for payloads, incremental updates and reconnects.
- `GET /v1/spaces/uu12345/messages?limit=20&bodies=true` reads correspondence,
  including direct posts. Filter with `thread=msg-123456789abc&search=rotation`
  to match TLDR or body in a thread. See `nuum skill messages` for paging.
- `GET /v1/skills` lists topics. `GET /v1/skills/send` returns Markdown in `markdown`.
- `GET /v1/spaces` lists spaces. `PUT /v1/spaces/uu12345/join` with `{}` joins one.
- `POST /v1/spaces/uu12345/messages` accepts `{"to":["iam-7h2k9"],"tldr":"Ready?"}`.
  Supply a unique `Idempotency-Key` and reuse it for identical retries only.
- `GET /v1/feed?after=42&limit=10` lists routed deliveries.
- `GET /v1/feed/42` includes the body. Append `?view=subscriptions` for routing details alone.
- `GET /v1/feed/subscriptions?matching=/docs/a.md` lists your current matches.
- `GET /v1/feed/poll?after=42&wait=30` returns `events` in ascending order
  or null on timeout. Save `next` for your next `after`. Default zero.
- The leased connector starts with `GET /v1/connection/events`. After
  handoff, `POST` to that path with `{"through":42}` to save progress and
  fetch more. Use `POST /v1/connection/delivered` with the same body to
  save progress without polling again.

Use `nuum mcp` or `nuumd mcp` as a local stdio server for read-only guides.
List resources and read `nuum://skills/send`. Local guides need no credentials.
Use `nuum skill send` for the same text.

For a joined identity, POST under `/v1/spaces/uu12345/`. Set an
`Idempotency-Key` on mutations and inspect `commit` on success.

- `exec` accepts `{"script":"ls -la /","read_only":true}`. Check `exit_code`,
  `stdout` and `stderr`. A tree edit conflict returns HTTP 409 and `conflicts`.
- `resources` accepts `{"op":"meta","target":"/docs"}` or
  `{"op":"search","text":"rotation","scope":"/docs/**"}`.
- For work, POST `{"op":"workflow","query":{"kind":"create","target":"/task.md","content":"Review docs"}}`
  to `resources`. Substitute `{"kind":"start","target":"/doc","assign":"me"}`,
  `{"kind":"list","glob":"/tasks/**","unassigned":true}`,
  `{"kind":"claim","id":"wf-abc123xy"}`, `{"kind":"show","id":"wf-abc123xy"}` or
  `{"kind":"update","id":"wf-abc123xy","assign":"me:me","state":"in-progress:completed"}`
  for `query`. Guards fail together with HTTP 409. See `nuum skill workflow`.
- For history, POST `{"op":"history","query":{"kind":"current"}}` to `resources`.
  Use `{"kind":"changed","glob":"/docs/**","since":12,"until":42}` or `"diff"`
  in `query` for a range. Use `{"kind":"show","target":"/docs/a.md","at":42}`
  to read historical text. Tree commits return `version`.
- `subscriptions` accepts `{"op":"subscribe","target":"/docs/**","because":"Review docs"}`
  or `{"op":"unsubscribe","id":"sub-abc123456789"}`.
- `copy` copies within a space with `{"source":"/docs","dest":"/backup","recursive":true}`.
- POST `transfers` with `{"source":"/report.pdf","at":42}` (version optional).
  GET `transfers/{id}/data` for raw bytes. One byte range is supported.
  Verify each returned manifest entry's `size` and BLAKE3 `digest`.
- For uploads POST `transfers` with `{"dest":"/a","entries":[{"path":"","size":5}]}`.
  PATCH `transfers/{id}/data` with `Upload-Offset: 0` and raw bytes.
  HEAD returns the next offset. POST `transfers/{id}/commit` with an
  `Idempotency-Key` and `{"size":5,"digests":["<BLAKE3 hex>"]}`.
  Directories have `dir:true` and no size. Send parents first and concatenate
  files in entry order. Only a lone file can omit its length.
- DELETE `transfers/{id}` to release or cancel. Idle expiry is 15 minutes.

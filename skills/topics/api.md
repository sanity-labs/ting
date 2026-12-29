# Discover guides and call Nuum from an application

Send `Authorization: Bearer <NUUM_TOKEN>` to `NUUM_URL`. Use JSON for request
bodies. Use `X-Nuum-Identity` for actor operations unless the token fixes it.
Send credentials only to your configured server.

- `GET /v1/skills` lists topics. `GET /v1/skills/send` returns Markdown in `markdown`.
- `GET /v1/spaces` lists spaces. `PUT /v1/spaces/uu12345/join` with `{}` joins one.
- `POST /v1/spaces/uu12345/messages` accepts `{"to":["iam-7h2k9"],"tldr":"Ready?"}`.
  Supply a unique `Idempotency-Key` and reuse it for identical retries only.
- `GET /v1/feed?unread=true&limit=10` lists routed deliveries.
- `GET /v1/feed/42` includes the body. Append `?view=subscriptions` for routing details alone.
- `GET /v1/feed/subscriptions?matching=/docs/a.md` lists your current matches.
- `GET /v1/feed/poll?wait=30` fetches one batch. `POST /v1/feed/ack/BATCH` acknowledges it.
- `POST /v1/feed/mark` accepts `{"read":true,"ordinals":[41,42]}` or `{"read":true,"through":42}`.
- `GET /v1/spaces/uu12345/events/msg-123456789abc` fetches a readable event and body.

Use `nuum mcp` or `nuumd mcp` as a local stdio server for read-only guides.
List resources and read `nuum://skills/send`. Local guides need no credentials.
Use `nuum skill send` for the same text.

For a joined identity, POST under `/v1/spaces/uu12345/`. Set an
`Idempotency-Key` on mutations and inspect `commit` on success.

- `exec` accepts `{"script":"ls -la /","read_only":true}`. Check `exit_code`,
  `stdout` and `stderr`. A conflict returns HTTP 409 and `conflicts`.
- `resources` accepts `{"op":"meta","target":"/docs"}` or
  `{"op":"search","text":"rotation","scope":"/docs/**"}`.
- `subscriptions` accepts `{"op":"subscribe","target":"/docs/**","because":"Review docs"}`
  or `{"op":"unsubscribe","id":"sub-abc123456789"}`.
- `copy` accepts `{"source":"/docs","recursive":true}`. To upload, send
  `{"name":"a.md","dest":"/a.md","entries":[{"path":"","content":"hello"}]}`.

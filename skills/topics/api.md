# Discover guides and call Nuum from an application

Send `Authorization: Bearer <NUUM_TOKEN>` to `NUUM_URL`. Use JSON for request
bodies. Use `X-Nuum-Identity` for actor operations unless the token fixes it.
Send credentials only to your configured server.

- `GET /v1/skills` lists topics. `GET /v1/skills/send` returns Markdown in `markdown`.
- `GET /v1/spaces` lists spaces. `PUT /v1/spaces/uu12345/join` with `{}` joins one.
- `POST /v1/spaces/uu12345/messages` accepts `{"to":["iam-7h2k9"],"tldr":"Ready?"}`.
  Supply a unique `Idempotency-Key` and reuse it for identical retries only.
- `GET /v1/inbox?unread=true&limit=10` lists routed deliveries.
- `GET /v1/spaces/uu12345/events/msg-123456789abc` fetches a readable event and body.

Use `nuum mcp` or `nuumd mcp` as a local stdio server for read-only guides.
List resources and read `nuum://skills/send`. Local guides need no credentials.
Use `nuum skill send` for the same text.

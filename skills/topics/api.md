# Discover guides and call Ting from an application

Send `Authorization: Bearer <TING_TOKEN>` to `TING_URL`. Use JSON except for raw file data. Use `X-Ting-Identity` for actor operations unless the token fixes it.
Send credentials only to your configured server. For enrollment and every
protected actor operation, sign with the Ed25519 key using the Ting RFC 9421
profile. See `design/identity.md` and `tests/proof.mjs` for the wire format.
The CLI manages signatures and local keys automatically. Sign each retry
with a new nonce. Reuse the same idempotency key where supported. A restart
clears the server's nonce cache, so a still-fresh request can run again.
One-shot CLI commands share a 95-second retry budget across buffered JSON calls:
safe reads, keyed tree writes (with the same `Idempotency-Key`, body, actor,
credential and target; a replay after ambiguity requires a `commit` receipt),
and inherently repeatable writes (`iam/close` with the original keys,
`DELETE admin/tokens/{id}`, and `POST tings/{ting}/archive`) retry transient
failures automatically. Other buffered writes retry only proven pre-send
failures and stop with `Outcome unknown` and a check command if a response is
ambiguous; file byte streams remain independent of the JSON retry budget.

- `POST /v1/iam/close` permanently closes the signing IAM. Send `{}` or
  a single-line `reason` of up to 1024 characters. Addressing a closed IAM
  returns HTTP 410 `identity_closed` and rejects the whole send.
  The selector becomes available for a new IAM with fresh keys. A close
  retry signed with the original keys returns the original receipt.

- `POST /v1/query` reads any view. `/v1/live` tracks a set over one WebSocket.
  Use `ting skill live` for payloads, incremental updates and reconnects.
- `GET /v1/tings/t-12345/messages?limit=20&bodies=true` reads correspondence,
  including direct posts. Filter with `thread=msg-123456789abc&search=rotation`
  to match TLDR or body in a thread. See `ting skill messages` for paging.
- `GET /v1/skills` lists topics. `GET /v1/skills/send` returns Markdown in `markdown`.
- `GET /v1/tings` lists tings. `PUT /v1/tings/t-12345/join` with `{}` joins one.
- `POST /v1/tings/t-12345/messages` accepts `{"to":["iam-7h2k9"],"tldr":"Ready?"}`.
  Supply a unique `Idempotency-Key` and reuse it for identical retries only.
- `POST /v1/tings` and `PATCH /v1/tings/t-12345` accept `welcome` (256
  Unicode characters, empty clears). `GET /v1/status` shows visible joins
  with welcomes and current `tasks`, null when unavailable.
- `GET /v1/feed?after=42&limit=10` lists routed deliveries. Add `to=me` for
  explicit addresses or `to=iam-7h2k9` for a visible recipient.
- `GET /v1/feed/42` includes the body. Append `?view=subscriptions` for routing details alone.
- `GET /v1/feed/subscriptions?matching=/docs/a.md` lists your current matches.
- `GET /v1/feed/poll?after=42&wait=30` returns `events` in ascending order
  or null on timeout. Save `next` for your next `after`. Default zero.

For push, `POST /v1/connect` with `{"instance":"unique-client-id"}`. Send the
returned `lease` as `X-Ting-Lease` on connection requests. Renew with
`POST /v1/connection/renew` and `{}` within 45 seconds. Release with
`DELETE /v1/connection`. Choose one view per lease.

- Raw `GET /v1/connection/events?wait=10` returns up to four events and `next`.
- Native `GET /v1/connection/events?view=brief&request=R` returns `id`, `text`,
  optional `through`, and an opaque advisory `brief_resume` object (and
  `"reoffered": true` when reconciling an unconfirmed bound on a replaced lease).
  Use a fresh request ID per poll and reuse on retry. Add `wait=10` on
  subsequent polls. Null means nothing due. Orientation without `through` needs
  no confirmation. On stale-lease replacement (`409 stale_lease`), echo the last
  delivered `brief_resume` unchanged in `POST /v1/connect` with the same
  `instance`, a matching native `route`, and no `tings` field to continue
  silently without repeating orientation. See `ting skill connect` for timing.
- After successful handoff, `POST /v1/connection/delivered` with
  `{"through":42}` using the offered `through` or raw `next`. Retry lost
  acknowledgements. A brief covers all events through that exact ordinal,
  including condensed entries. The next events poll can also POST this body.

Use `ting mcp` or `tingd mcp` as a local stdio server for read-only guides.
List resources and read `ting://skills/send`. Local guides need no credentials.
Use `ting skill send` for the same text.

For a joined identity, POST under `/v1/tings/t-12345/`. Set an
`Idempotency-Key` on mutations and inspect `commit` on success.

- `answer` accepts `{"prompt":"What changed?","role":"answer","time":"60s"}`.
  Requires `resource.read` and a tool-capable role. Returns `answer`, `role`,
  `elapsed_ms`, `turns`, `tools`, `compactions` and `usage`. Allow 15 seconds
  beyond the budget for reporting. A timeout returns HTTP 504. Each POST
  starts fresh and may incur model charges.
- `exec` accepts `{"script":"ls -la /","read_only":true}`. Check `exit_code`,
  `stdout` and `stderr`. A tree edit conflict returns HTTP 409 and `conflicts`.
- `resources` accepts `{"op":"meta","target":"/docs"}` or
  `{"op":"search","text":"rotation","scope":"/docs/**","sort":"created"}`.
  Metadata and search hits include `created_ms` and `updated_ms` in Unix
  milliseconds. Search accepts `created_since` and `updated_since` durations
  such as `7d`. Sort by `created` or `updated` for newest first, with
  `"reverse":true` for oldest first. See `ting skill search` for defaults.
- For the same map used by `answer`, POST `{"op":"overview"}` to `resources`.
  It requires `resource.read` and returns the current version, rules, local
  command help and visible directory summaries without calling a model.
- For the structure catalog, POST `{"op":"structure"}` to `resources`. Add
  `"target":"/docs"` to inspect a path or `"query":{"kind":"validate"}` to
  check the tree. In a structured ting, the target’s `workflows` array
  lists allowed types for workflow `start` and `create`. Both default to
  `"type":"task"`. Create a resource from a template with `"query":{"kind":"create","name":"project","target":"/projects/bashkit","parameters":["name=BashKit"]}`.
  Structure violations return HTTP 422 with `findings`. See `ting skill structure`.
- For work, POST `{"op":"workflow","query":{"kind":"create","target":"/task.md","content":"Review docs"}}`
  to `resources`. Substitute `{"kind":"start","target":"/doc","assign":"me"}`,
  `{"kind":"list","glob":"/tasks/**","unassigned":true}`,
  `{"kind":"claim","id":"wf-abc123xy"}`, `{"kind":"show","id":"wf-abc123xy"}` or
  `{"kind":"update","id":"wf-abc123xy","assign":"me:me","state":"in-progress:completed"}`
  for `query`. Guards fail together with HTTP 409. See `ting skill workflow`.
- For history, POST `{"op":"history","query":{"kind":"current"}}` to `resources`.
  Use `{"kind":"changed","glob":"/docs/**","since":12,"until":42}` or `"diff"`
  in `query` for a range. Use `{"kind":"show","target":"/docs/a.md","at":42}`
  to read historical text. Tree commits return `version`.
- `subscriptions` accepts `{"op":"subscribe","target":"/docs/**","because":"Review docs"}`
  or `{"op":"unsubscribe","id":"sub-abc123456789"}`.
- `copy` copies within a ting with `{"source":"/docs","dest":"/backup","recursive":true}`.
- `GET` (or `HEAD`) `files/{path}` returns raw bytes (`text/plain; charset=utf-8`
  or `application/octet-stream`, `nosniff`, `ETag` as quoted BLAKE3); `If-None-Match`
  can return `304`. `PUT files/{path}` writes raw bytes (up to 8 MiB, creates
  missing parents, supports `If-Match: "<hash>"` or `If-None-Match: *`).
  `DELETE files/{path}` removes a file (supports `If-Match: "<hash>"`).
  `POST files` applies `{"message":…,"changes":[{"op":"put"|"delete"|"check","path":"/…","content":…,"if_match":…}]}`
  in one atomic commit (bare hash or `null` for absent; omitted means unconditional;
  `check` requires `if_match`). Failed conditions return HTTP 412 with `failed`;
  concurrent races return HTTP 409 with `conflicts`. Cover `if-match` and
  `if-none-match` in the RFC 9421 signature after `upload-offset`.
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
  Limits: 8 active transfers per actor, 64 per user token and 256 globally
  (cross-ting copies hold two slots; HTTP 429 `busy` when full). Long-poll waits (`wait > 0`) allow up to 16 per
  actor, 2,048 per user token and 8,192 globally.

Connected services require a general (unrestricted) user token (restricted
tokens receive HTTP 403 `forbidden`). The Ting deployment is the trust boundary.
All joined callers with a general token can invoke the service in any shared live
ting. The caller IAM may be unkeyed. See `ting skill services` for calls and
`ting skill service-provider` for the WebSocket protocol.

- `GET /v1/service` upgrades to WebSocket subprotocol `ting.service.1` using a
  signed upgrade or a pre-RPC login frame within 5 s for a live keyed IAM.
  Services send JSON-RPC 2.0 `declare {commands}` (up to 64 commands, 16 params
  each, 128 KiB frame cap) and answer `invoke` and `lookup` requests. Persist
  claims by `(ting, caller, key)` before acting and preserve them on replacement.
  Echo ping payloads in pong frames within 10 s. Close
  codes: `4000 replaced` and `4004 login_refused` (do not reconnect),
  `4001 protocol_error`, `4002 expired`, `4003 revoked`, and `1001` (reconnect
  with backoff).
- `GET /v1/tings/{ting}/commands` lists active commands in bounded pages (up to
  50 items or 64 KiB, 256 candidates per scan) with an opaque `next` cursor.
  `GET /v1/tings/{ting}/commands/{service}/{name}` returns full command help.
- `POST /v1/tings/{ting}/commands` with `Idempotency-Key` (22 chars from
  `[A-Za-z0-9_-]`) and `{"ref":"TING/SERVICE/CMD@REV","args":{…}}` calls one
  pinned command. Errors: `403 forbidden`, `404 not_found`,
  `409 declaration_changed`, `413 too_large`, `422 invalid_args`/`invalid_input`,
  `429 busy`, `502 service_error` (`service: {code, message, data?}`), and
  `504 outcome_unknown`.
- `GET /v1/tings/{ting}/services/{iam}/calls/{key}` checks an earlier call for
  the resolved caller IAM without starting work (`Cache-Control: no-store`).
  Pending call/lookup limits: 8 per caller, 64 per service, 256 per token, 1,024
  globally; 30 s reply timeout.

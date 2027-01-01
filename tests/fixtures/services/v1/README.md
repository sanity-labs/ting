# Ting Services v1 Contract Fixtures (`ting.service.1`)

Plain JSON request/response contract vectors for the `ting.service.1` protocol.
Both `tingd`/`ting` and independent service providers test against these files
without requiring Rust or any language-specific tooling.

## Directory Layout

Every `*.json` file in this directory defines one protocol exchange case.
Any test runner can discover all cases by globbing `*.json` in sorted order.

## Case File Schema

Each case file is a UTF-8 JSON object with the following fields:

| Field | Type | Description |
|---|---|---|
| `id` | string | Unique snake_case case identifier matching the filename stem. |
| `version` | string | Protocol subprotocol identifier (`"ting.service.1"`). |
| `transport` | string | `"http"`, `"ws"`, or `"http+ws"`. |
| `direction` | string | Primary initiator direction: `"service_to_ting"`, `"ting_to_service"`, or `"caller_to_ting"`. |
| `method` | string | Protocol method (`"declare"`, `"invoke"`, `"lookup"`, `"login"`, `"close"`, or HTTP `"METHOD /path"`). |
| `description` | string | Short human-readable description of the scenario and rule under test. |
| `preconditions` | object (optional) | Setup assumptions (e.g. active revision, stale revision, claim store state, token kind, capacity). |
| `substitutions` | object | Map of concrete literal tokens appearing in this case to their generated-ID role and format rule (see below). |
| `exchange` | array | Ordered list of wire steps (`step: 1, 2, ...`) in this exchange. |
| `expected` | object | Machine-checkable expected outcome (`disposition`, `http_status`, `http_error`, `rpc_error_code`, `state`, `provider_state`, `close_code`, `close_reason`, `reconnect`, `sent_to_service`, `wire_valid`, `notes`). |

### Step Kinds in `exchange`

Every step has `step` (1-based integer), `transport` (`"http"` or `"ws"`),
`direction` (`"caller_to_ting"`, `"ting_to_caller"`, `"service_to_ting"`, or
`"ting_to_service"`), and `kind`:

- **`http_request`**:
  - `http_method`: `"GET"` or `"POST"`
  - `path`: request target including query string if any (e.g. `/v1/tings/{ting}/commands?cursor={next}`)
  - `headers`: array of `[name, value]` pairs (array form preserves duplicate headers such as duplicate `idempotency-key`)
  - `raw_body`: exact UTF-8 request body string (empty string `""` when no body). Stored as a raw string so malformed JSON, duplicate keys, and exact byte lengths are preserved verbatim.
- **`http_response`**:
  - `status`: integer HTTP status code (`101`, `200`, `401`, `403`, `404`, `409`, `413`, `422`, `429`, `502`, `504`)
  - `headers`: array of `[name, value]` pairs
  - `raw_body`: exact UTF-8 response body string (empty string `""` for `101`)
- **`ws_login`**:
  - `raw`: exact UTF-8 text of the pre-RPC raw JSON login frame (sent within 5 s on an unauthenticated `/v1/service` upgrade; login precedes JSON-RPC and has no JSON-RPC envelope)
- **`ws_error`**:
  - `raw`: exact UTF-8 text of a pre-RPC JSON error frame (`{"error":...,"message":...}`) sent before closing an unauthenticated socket
- **`ws_raw`**:
  - `raw`: exact UTF-8 text of a raw WebSocket text frame (used for unparseable/malformed frames)
- **`jsonrpc_request`**:
  - `method`: `"declare"`, `"invoke"`, `"lookup"`, or an invalid method name in error cases
  - `raw`: exact UTF-8 JSON-RPC 2.0 text frame (max 131,072 bytes)
- **`jsonrpc_response`**:
  - `method`: method of the request being answered (`"declare"`, `"invoke"`, `"lookup"`, or `null` for parse/invalid-request errors)
  - `raw`: exact UTF-8 JSON-RPC 2.0 response text frame (max 131,072 bytes)
- **`ws_close`**:
  - `code`: integer WebSocket close status code (`1001`, `4000`, `4001`, `4002`, `4003`, `4004`)
  - `reason`: UTF-8 close reason string (`"going away"`, `"replaced"`, `"protocol_error"`, `"expired"`, `"revoked"`, `"login_refused"`)

### Transport-Managed Headers

Standard HTTP/WebSocket framing headers (`Host`, `Content-Length`, `Date`,
`Sec-WebSocket-Key`, `Sec-WebSocket-Accept`) are supplied and verified by the
HTTP/WebSocket transport layer during replay. Fixture `headers` arrays omit
those transport-managed headers and include only protocol-significant headers
(`Connection`, `Upgrade`, `Sec-WebSocket-Version`, `Sec-WebSocket-Protocol`,
`Authorization`, `X-Ting-Identity`, `Idempotency-Key`, `Content-Type`, and RFC
9421 proof headers).

## Placeholder Substitutions & Replay

Every concrete identifier in the raw frames is already syntactically valid on the
wire so static parsers and validators can run against the files directly without
preprocessing.

When replaying a case against a live test server or provider that mints fresh
identifiers, consult `substitutions`. Each entry maps a concrete literal string
in the fixture to an object:

```json
{
  "Vx3q9k7DfPz2Lm8RtY4wAb": {
    "role": "revision",
    "pattern": "^[A-Za-z0-9_-]{22}$",
    "generated_by": "tingd"
  }
}
```

Rules for applying substitutions:

1. **Literal vs JSON-string-escaped substitution (preserving malformed/duplicate JSON)**:
   - In **HTTP `path`** and **HTTP `headers` values**, replace the unescaped literal placeholder string with the concrete replacement string.
   - In **`raw`** and **`raw_body`** text strings (which contain JSON text), replace the **JSON-string-escaped** form of the placeholder—i.e., `json_encode_string(placeholder)` with its surrounding `"` stripped—with the **JSON-string-escaped** form of the concrete replacement string (`json_encode_string(replacement)` without outer quotes). For ASCII tokens without quotes or backslashes this is identical to literal replacement; for tokens containing quotes (such as `proof_signature_input` inside `05_ws_login_frame_ok.json`'s `ws_login.raw`), JSON-string-escaped substitution matches the escaped string inside the raw JSON text without parsing or reserializing it, so malformed JSON, duplicate object keys, and exact byte lengths remain intact.
2. **Proof regeneration after substitution (`generated_by: "harness"`)**:
   - After binding harness-generated tokens (`ting_id`, `service_iam`, `caller_iam`, `idempotency_key`, `service_token`, `caller_token`, `service_identity`, `caller_identity`, `proof_keys`), any live replay of signed requests (`01_ws_upgrade_signed.json`, `05_ws_login_frame_ok.json`, etc.) **must recompute** the RFC 9421 `signature-input` and `signature` over the actual target (`GET /v1/service`), authority, headers, keys, fresh timestamp, and fresh nonce rather than sending the static fixture signature bytes, then substitute the recomputed values using Rule 1.
3. **Binding `generated_by: "tingd"` tokens (`revision`, `revision_2`, `cursor`)**:
   - **Minted within the exchange**: When an earlier step in the exchange mints the value (e.g. a `declare` response minting `revision` or `revision_2`, or page 1 of `GET /v1/tings/{ting}/commands` minting `cursor`), capture the server-generated value from that step, verify it matches `pattern`, and bind the placeholder key to the captured value for all later steps.
   - **Minted during setup (no prior step in the exchange)**: When a case lists `revision` (`generated_by: "tingd"`) and `preconditions.active_revision` without an earlier `declare` step in `exchange`, the harness runs the setup `declare` before step 1, captures the returned revision, and binds the `revision` placeholder key to that setup revision before sending step 1.
   - **Stale revisions**: When `preconditions.stale_revision` is present, bind `stale_revision` to a valid 22-char `[A-Za-z0-9_-]` token (such as a superseded revision from an earlier setup `declare`) distinct from the currently active revision.
4. **JSON-RPC `id` fields**: Non-negative safe integers (`0..=9007199254740991`, i.e. `0..=2^53 - 1`), strictly increasing per direction (`service_to_ting` and `ting_to_service` are independent sequences) and never reused on a connection. Match responses to requests by `$.id` rather than literal string substitution. `id: null` is valid only on `-32700` and `-32600` error responses.
5. **Oversized payloads**: Case `43_refusal_413_too_large.json` uses a `repeat_pattern` note in `substitutions` (`"__PAD_131072__"` expanded to exceed 131,072 encoded frame bytes) to keep the repository fixture compact while specifying the exact oversized byte boundary.

## Assertion Rules

- **Message texts are examples.** Human-readable prose fields (`message`, `text`, `doc`, `summary`, `step` labels) in these fixtures are illustrative examples. Both sides must assert **states, HTTP/JSON-RPC/close codes, wire structure, and `data.name`**, never exact prose strings. (Machine-parsed tokens—such as HTTP `error` identifiers, JSON-RPC `data.name`, WebSocket close reasons, and `state` values—are normative. Structural non-emptiness constraints still apply: `RpcError.message` must be non-empty and `failed.step` must be non-blank.)
- **Unknown-agent `status` semantics.** Invoking `status` for an unknown agent returns service error `2001` with `data.name = "no_such_agent"` (HTTP `502 service_error`) and stores **no claim**, so a subsequent `lookup` for that key returns `{"state":"none"}` (see `35_error_2001_service_defined.json`).
- **Unparseable WebSocket frames.** Both `08_ws_close_4001_protocol_error.json` and `36_rpc_error_32700_parse_error.json` specify the deterministic ordered response to an unparseable WebSocket text frame: `tingd` sends a JSON-RPC `-32700` error response with `"id": null` and immediately closes the generation with `4001 protocol_error`.

## Protocol Summary Reference

- **WebSocket endpoint**: `GET /v1/service`, subprotocol `ting.service.1`, no query parameters.
- **Auth**: general (unrestricted) token only; service IAM must be live with stored keys and valid RFC 9421 proof (signed GET upgrade or pre-RPC `Login` frame within 5 s). First `declare` within 5 s.
- **IDs & keys**:
  - `key` and `revision`: opaque 22-char `[A-Za-z0-9_-]` (never decoded; compared byte-for-byte).
  - `ting`: `t-[a-z0-9]{5}`; `iam`: `iam-[a-z0-9]{5}`.
  - Command/param names: `[a-z][a-z0-9-]{0,31}`, unique within scope.
  - Enum values: 1–32 unique strings matching `[a-z0-9][a-z0-9._-]{0,31}`.
  - Reference: `TING/SERVICE-IAM/COMMAND@REVISION`.
- **Wire objects & parameter specs**:
  - Every structured payload (`declare` params, command specs, parameter specs, `invoke`/`lookup` params, `declare`/call/lookup results, JSON-RPC error objects, login frames, and HTTP envelopes) MUST be a JSON object—positional JSON arrays are rejected.
  - `ParamSpec`: `{"name": string, "type": "text"|"number"|"flag"|"enum", "required"?: boolean, "values"?: string[], "doc"?: string}`. `required` defaults to `false` when omitted. Explicit `null` is rejected for `required`, `values`, and `doc`; `values` is required on `enum` and forbidden on non-`enum` parameters.
- **Duplicate keys & numeric precision (RFC 8259 §6 + RFC 8785)**:
  - Duplicate object keys at any depth (including Unicode-escaped equivalents such as `"a"` and `"\u0061"`) are rejected on the raw token stream before parsing into maps.
  - **Integer tokens** (JSON numbers with no `.`, `e`, or `E`) MUST be within `[-(2^53 - 1), 2^53 - 1]` (`-9007199254740991..=9007199254740991`). Integer tokens outside that range—including `±9007199254740992` and values beyond 64-bit machine integers—are rejected on the raw token stream before any float conversion (`422 invalid_args` in HTTP `args`, `-32602` in RPC `args`, `422 invalid_input` / `-32600` outside `args`).
  - **Decimal and exponent tokens** (containing `.`, `e`, or `E`) are parsed to exact nearest IEEE 754 binary64 values; tokens overflowing to `±Infinity` (e.g. `1e309`) are rejected with the same error.
  - **RFC 8785 (JCS) canonicalization** sorts object keys by UTF-16 code units and formats numbers via ECMAScript `Number::toString` (`-0` and `-0.0` canonicalize to `0`; `1` and `1.0` both canonicalize to `1`).
- **Claim identity & idempotency**:
  - Claims are keyed by `(ting, caller, key)` where `caller` is the caller's IAM ID and `key` is the opaque 22-char idempotency key.
  - On repeat `invoke` for an existing `(ting, caller, key)`, the service compares `(command, canonical_jcs(args))` byte-for-byte against the stored claim. Matching repeats return the claim's current state (`started`, `done`, `failed`, or `stranded`; never `accepted`); mismatched repeats return JSON-RPC `1002` (`data.name = "key_reused"`).
- **Pagination**:
  - Continue `GET /v1/tings/{ting}/commands` pagination using the query parameter `?cursor=<next>` with the opaque `next` value returned by the previous page. Each page caps at 50 commands or 64 KiB of encoded JSON output, probing at most 256 serving members per request.
- **Limits**: max 128 KiB (131,072 bytes) per WS frame and encoded `invoke` frame; max 64 commands per `declare`; max 16 params per command; max 256-byte UTF-8 summary; max 50 commands or 64 KiB per list page; pending tiers 8/caller, 64/service, 256/token, 1,024/server; 10 s writer send timeout; 30 s call reply timeout.
- **Result states & exact fields**:
  - `invoke` (`CallResult`):
    - `{"state":"accepted","command":string,"text":string}` (first reply only)
    - `{"state":"started","command":string}` (repeat only)
    - `{"state":"done","command":string,"text":string}`
    - `{"state":"failed","command":string,"step":string (non-blank),"text":string}`
    - `{"state":"stranded","command":string}` (repeat only)
    - `command` must match the invoked command; no extra fields allowed.
  - `lookup` (`LookupResult`):
    - `started`, `done`, `failed`, `stranded` with the exact same fields as above, or `{"state":"none"}` (no other fields). `accepted` is never valid for `lookup`.
- **JSON-RPC error codes**: `-32700`, `-32600`, `-32601`, `-32602` (standard); `1001` (`claims_unavailable`), `1002` (`key_reused`), `1003` (`claims_full`); `2000..=2999` (`data.name` matches `[a-z_]{1,32}`). `message` must be a non-empty string.
- **Heartbeat**. After declaration, respond to WebSocket pings with the identical payload. The server probes every 10 s and removes the service if the matching pong has not arrived by the next probe. Pending calls then have unknown outcomes.
- **Close codes**: `4000` `replaced` and `4004` `login_refused` (do **not** reconnect automatically); `4001` `protocol_error`, `4002` `expired`, `4003` `revoked`, `1001` `going away` (reconnect with backoff). Permanent login-frame refusals (invalid/expired/revoked token, restricted token, missing keys, wrong/invalid proof, malformed login) send the JSON error frame then close with `4004 login_refused`; temporary login-frame refusals (`login_timeout`, `429 busy`, `5xx` internal error) send the error frame and close without `4004` (retry with backoff). Refused signed upgrades stay plain HTTP (`401`/`403` stop; `429`/`5xx` retry with backoff). `4003` during a session keeps its meaning; reconnecting after it gets `4004` and stops the loop.
- **Crossed redeclarations**: `tingd` serializes `declare` responses and `invoke` requests on the generation's single writer. No `invoke` for revision B precedes the successful `declare` response minting B. Providers bind responses to declarations by request ID and dispatch by `revision`, keeping old handlers until earlier frames are dispatched or refusing unavailable revisions with `-32602` without acting. On `tingd`, before releasing *any* reply (result or error) to the HTTP caller, `tingd` rechecks the pinned revision; if a newer revision became active while the call was in flight (cases `15` and `16`), `tingd` withholds the service payload and answers HTTP `504 outcome_unknown`. When the pinned revision is still current (case `60`), `tingd` releases HTTP `502 service_error`.

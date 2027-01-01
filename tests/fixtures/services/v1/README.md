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
| `preconditions` | object (optional) | Setup assumptions (e.g. active revision, claim store state, token kind, capacity). |
| `substitutions` | object | Map of concrete literal tokens appearing in this case to their generated-ID role and format rule (see below). |
| `exchange` | array | Ordered list of wire steps (`step: 1, 2, ...`) in this exchange. |
| `expected` | object | Machine-checkable expected outcome (`disposition`, `http_status`, `http_error`, `rpc_error_code`, `state`, `close_code`, `close_reason`, `reconnect`, `sent_to_service`, `wire_valid`, `notes`). |

### Step Kinds in `exchange`

Every step has `step` (1-based integer), `transport` (`"http"` or `"ws"`),
`direction` (`"caller_to_ting"`, `"ting_to_caller"`, `"service_to_ting"`, or
`"ting_to_service"`), and `kind`:

- **`http_request`**:
  - `http_method`: `"GET"` or `"POST"`
  - `path`: request target including query string if any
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
  - `code`: integer WebSocket close status code (`1001`, `4000`, `4001`, `4002`, `4003`)
  - `reason`: UTF-8 close reason string (`"going away"`, `"replaced"`, `"protocol_error"`, `"expired"`, `"revoked"`)

## Placeholder Substitutions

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

1. **`generated_by: "harness"` / `"caller"`** (`ting_id`, `service_iam`, `caller_iam`, `idempotency_key`, `token`, `identity`, `proof_*`): replace every occurrence of the literal key in request paths, headers, and raw bodies/frames with the harness's concrete value before sending, and apply the same mapping to expected responses.
2. **`generated_by: "tingd"`** (`revision`, `revision_2`, `cursor`): capture the server-generated value from the earlier step (e.g. `declare` response or first list page), verify it matches `pattern`, and bind that literal token to the captured value for all subsequent steps in the exchange.
3. **JSON-RPC `id` fields**: integer request IDs are strictly increasing per direction (`service_to_ting` and `ting_to_service` are independent sequences) and never reused on a connection. Match responses to requests by `$.id` rather than literal string substitution.
4. **Oversized payloads**: case `43_refusal_413_too_large.json` uses a `repeat_pattern` note in `substitutions` (`"__PAD_131072__"` expanded to exceed 131,072 encoded frame bytes) to keep the repository fixture compact while specifying the exact oversized byte boundary.

## Assertion Rules

- **Message texts are examples.** Human-readable prose fields (`message`, `text`, `doc`, `summary`, `step` labels) in these fixtures are illustrative examples. Both sides must assert **states, HTTP/JSON-RPC/close codes, wire structure, and `data.name`**, never exact prose strings. (Machine-parsed tokens—such as HTTP `error` identifiers, JSON-RPC `data.name`, WebSocket close reasons, and `state` values—are normative.)
- **Unknown-agent `status` semantics.** Invoking `status` for an unknown agent returns service error `2001` with `data.name = "no_such_agent"` (HTTP `502 service_error`) and stores **no claim**, so a subsequent `lookup` for that key returns `{"state":"none"}` (see `35_error_2001_service_defined.json`).

## Protocol Summary Reference

- **WebSocket endpoint**: `GET /v1/service`, subprotocol `ting.service.1`, no query parameters.
- **Auth**: general (unrestricted) token only; service IAM must be live with stored keys and valid RFC 9421 proof (signed GET upgrade or pre-RPC `Login` frame within 5 s). First `declare` within 5 s.
- **IDs & keys**:
  - `key` and `revision`: opaque 22-char `[A-Za-z0-9_-]` (never decoded; compared byte-for-byte).
  - `ting`: `t-[a-z0-9]{5}`; `iam`: `iam-[a-z0-9]{5}`.
  - Command/param names: `[a-z][a-z0-9-]{0,31}`, unique within scope.
  - Enum values: 1–32 unique strings matching `[a-z0-9][a-z0-9._-]{0,31}`.
  - Reference: `TING/SERVICE-IAM/COMMAND@REVISION`.
- **Limits**: max 128 KiB (131,072 bytes) per WS frame and encoded `invoke` frame; max 64 commands per `declare`; max 16 params per command; max 256-byte UTF-8 summary; max 50 commands or 64 KiB per list page; pending tiers 8/caller, 64/service, 256/token, 1,024/server; 10 s writer send timeout; 30 s call reply timeout.
- **Result states**:
  - `invoke` allows: `accepted` (`command`, `text` — first reply only), `started` (`command` — repeat), `done` (`command`, `text`), `failed` (`command`, `step`, `text`), `stranded` (`command` — repeat). `command` must match the invoked command.
  - `lookup` allows: `started` (`command`), `done` (`command`, `text`), `failed` (`command`, `step`, `text`), `stranded` (`command`), `none` (no other fields).
- **JSON-RPC error codes**: `-32700`, `-32600`, `-32601`, `-32602` (standard); `1001` (`claims_unavailable`), `1002` (`key_reused`), `1003` (`claims_full`); `2000..=2999` (`data.name` matches `[a-z_]{1,32}`).
- **Close codes**: `4000` `replaced` (do **not** reconnect automatically); `4001` `protocol_error`, `4002` `expired`, `4003` `revoked`, `1001` `going away` (reconnect with backoff).
- **Crossed redeclarations**: `tingd` serializes `declare` responses and `invoke` requests on the generation's single writer. No `invoke` for revision B precedes the successful `declare` response minting B. Providers bind responses to declarations by request ID and dispatch by `revision`, keeping old handlers until earlier frames are dispatched or refusing unavailable revisions with `-32602` without acting.

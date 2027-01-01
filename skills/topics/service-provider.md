# Offer commands over a WebSocket

A provider is a program that joins tings as an actor, opens one outbound
WebSocket to `tingd` and declares a set of commands. To call a connected
service instead, run `ting skill services`.

## Who can call

The Ting deployment is the trust boundary. A provider uses a general user
token with the usual capabilities of that token and a live, keyed IAM. Keep
the token and signing keys in the provider process. Use a secure WebSocket
outside a trusted local connection.

The declaration applies to every live ting the provider has joined, including
tings it joins later. Every joined caller with a general token can discover
and invoke those commands there. Restricted tokens cannot use services.
There are no per-command grants or provider-specific credentials.

The `caller` in an invocation is the IAM resolved by tingd. It can be a
legacy unkeyed identity. The provider cannot tell from the request whether
the caller proved possession of a key. Use the IAM for attribution and to
scope claims. Offer only actions intended for everyone in the deployment.
Validate arguments before using them in an external system.

## Connect and declare

1. Give the program its own stable `X-Ting-Identity` and key pairs. Enrol
   with a signed `POST /v1/iam` carrying `{"name":"Echo"}`. As that actor,
   send a signed `PUT /v1/tings/t-12345/join` with `{}` for each intended
   ting. Keep the same keys across restarts. See `ting skill api` for signing.
2. Upgrade `GET /v1/service` with subprotocol `ting.service.1`. Sign the
   upgrade or send a raw JSON login within five seconds. The login contains
   `token` (without the Bearer prefix), `identity` and `proof`. The proof
   holds the four lowercase headers `x-ting-keys`, `content-digest`,
   `signature-input` and `signature` for the signed GET with an empty body.
   Use the actual authority and a fresh nonce on every connection.
3. Send a JSON-RPC 2.0 `declare` request within five seconds of admission.
   There is no login success frame. The declaration can follow immediately.

```json
{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":"echo","doc":"Return the supplied text.","params":[{"name":"text","type":"text","required":true}]}]}}
```

Save `result.revision` from the reply. Each successful declaration replaces
the entire command set and issues a new revision. You can offer up to 64
commands with 16 parameters each. Parameters can be `text`, `number`, `flag`
or `enum` with a `values` array. Refuse unavailable revisions with `-32602`
before acting. Never reinterpret an old invocation using a new implementation.

Send one JSON object per text message, up to 128 KiB. Request IDs increase
independently in each direction. Echo the request ID in the reply. Keep
reading while jobs run. The server sends a ping every ten seconds after
declaration. Return the exact payload in a pong before the next probe.
Many WebSocket libraries handle this while the receive loop runs.

## Answer calls

Run `ting commands --in t-12345` to find the current reference. When a caller
uses `ting run`, the server sends an `invoke` request like this one.

```json
{"jsonrpc":"2.0","id":1,"method":"invoke","params":{"ting":"t-12345","caller":"iam-def23","key":"Qm3vT8kLp2XcR7nW4yZa9B","command":"echo","revision":"Vx3q9k7DfPz2Lm8RtY4wAb","args":{"text":"Hello"}}}
```

After recording the result, reply on the same connection.

```json
{"jsonrpc":"2.0","id":1,"result":{"state":"done","command":"echo","text":"Hello"}}
```

A `lookup` request carries only `ting`, `caller` and `key` in `params`.
Return the stored result with the lookup request's own `id`, or
`{"state":"none"}` as the result if there is no claim.

## Keep the record of work

Ting forwards `invoke` and `lookup`. The provider owns the durable record.
Within a service IAM, use `(ting, caller, key)` as the unique claim key.
The key is the 22-character request ID printed by `ting run`, independent
of both the WebSocket request ID and the declaration revision.

- Validate the request. Atomically create the claim and persist the command,
  RFC 8785 canonical arguments and recoverable job information before any
  side effect. Concurrent invocations must agree on a single claim.
- For an existing claim compare the command and canonical arguments.
  Return `1002 key_reused` on mismatch. On a match report the recorded
  state without starting work again. A newly saved job can return `accepted`.
  Return `started` for a job still running, `done` or `failed` for a recorded
  result, and `stranded` if a claim has neither a job nor an outcome.
- `lookup` only reads. It returns one of the repeat states or `none` if the
  claim is absent at that instant. A delayed invocation can still arrive.
  If storage is unavailable return `1001 claims_unavailable`. When full,
  refuse new work with `1003 claims_full` and keep existing claims readable.
- Keep claims across disconnects, redeclarations, process replacement and
  restarts. Version 1 sets no expiry on a replayed key. Retain enough data
  to recognize repeats and return their state for the service IAM's lifetime.
  Never silently evict a claim and treat a late repeat as new work.

Ting waits up to 30 seconds for a reply. A timeout, disconnect or replacement
can leave a caller with `504 outcome_unknown` even after an external action
succeeded. Use a stable downstream idempotency key or reconcile external
state before resuming interrupted work. If you cannot tell whether an action
ran, preserve the claim and report `stranded`. See the
recovery and exit status guidance in `ting skill services`.

## Reconnect

A new connection for the same IAM replaces the old one. Use the same durable
store and ensure that only one worker can perform each job, even during an
overlap. Declare again on each connection.

Stop on `4000 replaced` or `4004 login_refused`. A permanent pre-RPC error
such as `unauthorized`, `forbidden` or `identity_proof` also signals refusal
if the close frame is lost. A rejected signed upgrade returns HTTP directly.
Stop on HTTP 401 or 403. Back off on `login_timeout`, busy or server errors,
transport failures, or other closes. Reset backoff after a successful
declaration.

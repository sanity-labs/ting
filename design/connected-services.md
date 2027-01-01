# Offering commands over a Ting WebSocket

A provider is a program that joins tings as an actor, opens one outbound
WebSocket to tingd and declares a set of commands. See the
[working mock](../tests/services-mock/README.md) for a local test setup and the
[wire fixtures](../tests/fixtures/services/v1/README.md) for exact messages.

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

1. Enrol the provider with its own keys using a signed `POST /v1/iam` and
   join the intended tings as that actor. Keep its identity and keys across
   restarts. See the mock's [enrolment code](../tests/services-mock/src/enrol.rs).
2. Upgrade `GET /v1/service` with subprotocol `ting.service.1`. Sign the upgrade
   or send a raw [login frame](../tests/fixtures/services/v1/05_ws_login_frame_ok.json)
   within five seconds. Generate a fresh proof for the actual host and path.
3. Send `declare` within five seconds of admission. Login has no separate
   success reply, so the declaration may immediately follow the login frame.
   A minimal declaration looks like this.

```json
{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":"echo","doc":"Return the supplied text.","params":[{"name":"text","type":"text","required":true}]}]}}
```

4. Associate the returned revision with that implementation. Each successful
   redeclaration replaces the entire command set and issues a new revision.
   Keep handling requests already dispatched against an older revision if
   you can honor it. Refuse unavailable revisions with `-32602` before acting.
   Never reinterpret an old invocation using a new implementation.

Send one JSON object per text message, up to 128 KiB. Request IDs increase
independently in each direction. Echo the request ID in the reply. Keep
reading while jobs run. The server sends a ping every ten seconds after
declaration. Return the exact payload in a pong before the next probe.
Many WebSocket libraries handle this while the receive loop runs.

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
[caller guide](../skills/topics/services.md) for recovery and exit statuses.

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

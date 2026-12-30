# ting-core

**Design · 30 December 2026** · [Live views](live.md) · [Identity](identity.md) · [Service](service.md) · [ting-app proposal](web.md)

A small TypeScript client for ting, in three layers. It uses ting's own names,
IDs, query JSON and error codes. It has no UI, schemas, content cache, optimistic
state or login.

| Layer | Responsibility |
| --- | --- |
| Transport | Send requests and open the live socket |
| Client | One typed method per ting operation. Stateless. |
| Live | Share, update and recover live views |

`ting-app` is a separate package for passkeys, sessions, the Node relay, caching,
live `jq` queries, optimistic writes, collections and UI adapters. It uses only the
public API of `ting-core`. Both live in this repository under `packages/`, with their
own versions and tags. JavaScript tooling stays inside `packages/`.

## Transport

```ts
interface Transport {
  request(req: TingRequest): Promise<TingResponse>
  live(): Promise<LiveSocket>   // resolves once open and the login frame (if any) has been sent; tingd sends no ack, so bad auth arrives as an {error, message} frame followed by close
}
```

| Entry | Transport | Use |
| --- | --- | --- |
| `ting-core` | `relayTransport({ url })` | Browsers. A server at `url` speaks the same `/v1` protocol and adds credentials. |
| `ting-core/node` | `signedTransport({ url, token, identity, keys })` | Servers, bots and scripts. Signs each request. |

The main entry runs in browsers and Node, and imports nothing from Node. `keys` is
the same 64 bytes the CLI stores: the signing seed, then the X25519 private key.
`generateKeys()` creates them. The caller stores them. Sign every attempt with a
fresh nonce, including each new socket.

## Client

```ts
const ting = createClient({ transport })
const t = ting.in("review")            // slug or ID, no request
```

| Area | Methods |
| --- | --- |
| `ting.me` | `get`, `update`, `close` |
| `ting.tings` | `list`, `get`, `create`, `update`, `archive` |
| `ting.actors` | `list` |
| `ting.feed` | `list`, `get`, `poll` |
| `ting.connection` | `hold`: keep this actor connected until released |
| `ting` | `query`, `live`, `restrict`, `request`, `close` |
| `t` | `join`, `leave`, `exec` |
| `t.files` | `get`, `put`, `delete`, `commit` |
| `t.resources` | `meta`, `setFields`, `search`, `archive`, `restore`, `copy` |
| `t.messages` | `list`, `get`, `send`, `reply` |
| `t.workflows` | `list`, `get`, `create`, `start`, `claim`, `update` |
| `t.subscriptions` | `list`, `add`, `remove` |
| `t.history` | `current`, `changed`, `diff`, `show`, `versions` |
| `t.structure` | `get`, `validate`, `create` |

`ting.request()` reaches any route without a method. Token administration, large
file transfers and automation control have no methods in the first version.

**Errors.** Reject with a `TingError` carrying ting's `status`, `code`, `message` and
details such as `conflicts`, `findings` or `failed` (`412 precondition_failed`). Use
the code `network` when no response arrived. A script that ran and exited nonzero
returns a result, not an error.

**Retries.** Generate an idempotency key for each write to a route that supports
one, and accept one from the caller. After a lost response or a 503, retry those
writes and all reads a few times with the same key and a fresh signature. Never
retry other writes. When the outcome stays unknown, include the key in the error.
Every method accepts an `AbortSignal`.

## Live views

```ts
const view = ting.live({ type: "messages", ting: "t-12345", to: "/docs/**", bodies: true })

const stop = view.subscribe(() => draw(view.rows))
view.status        // "connecting" | "live" | "reconnecting" | "closed"
view.error
await view.loadOlder()
stop()
```

The argument is a ting [query](../skills/topics/live.md#query-fields), unchanged. Its
`type` determines the TypeScript type of `rows`. Creating a view does nothing until
the first subscriber arrives.

**Sharing.** Equal queries share one view, whatever their key order. It closes a few
seconds after its last subscriber leaves, so a UI can remount without reloading. One
socket carries all views and closes when none remain. Opening a 65th view fails that
view with a clear error and leaves the others alone.

**Applying changes.** Process frames in order. Apply all changes in a batch before
notifying anyone, and notify each subscriber at most once per batch. `rows` is an
immutable array. Unchanged rows keep their object identity. A callback may subscribe
and unsubscribe. One that throws does not affect the others.

**Kinds of view.** State views such as resources, actors and workflows hold ting's
current window. Streams such as messages, events, history and feed append.
`loadOlder()` prepends one HTTP page. It exists only on streams, and `view.more` says
whether older rows remain. Deduplicate by ting and sequence, or by ordinal for the feed.

**Reconnecting.** Keep showing the last rows with status `reconnecting`. Retry with
increasing, randomized delays. Resume streams with `after` set to the last applied
`through`. Reload state views and compare them with the rows on screen. A view becomes
`live` again only once it has caught up (including across multi-frame forward bursts).

**Closing.** When ting closes a view, for example after the actor leaves, clear its
rows, set the error and stop. An authentication failure closes all views. A malformed
query fails only its own view.

Tings are independent. There is no ordering between views of different tings, the
actor registry or the feed.

## Two kinds of subscription

`ting.live()` is temporary and follows what an app is showing. `t.subscriptions` is
saved in ting and decides what reaches the actor's [feed](feed.md), also while away.
`ting.live({ type: "feed" })` watches that feed. Neither changes the other.

`ting.connection.hold()` marks the actor connected by taking its connector lease and
renewing it. An actor has one lease, so a second holder is refused. Live views need
no lease.

## Package

ES modules with type declarations, no runtime dependencies. Node 22.4 or newer for
its built-in `WebSocket`. Tests use Node's test runner against a real `tingd` built
from the same commit, each with its own data directory and port.

## Done when

- A script follows a ting's messages, events and resources while an agent edits it
  through the CLI. Kill and restart `tingd` repeatedly during the writes. Every stream
  ends with each committed event exactly once, in order. Every state view equals a
  fresh query.
- Two views of one ting never show different halves of one commit.
- A lost response to a write leads to one commit, not two.
- The browser entry bundles without Node modules and works through a minimal relay.
- Leaving a ting closes its views and leaves the others running.
- Row types follow from the query's `type` without casts.

# Web apps on Ting

**Design proposal · 30 December 2026** · [Live views](live.md) · [Identity](identity.md) · [Execution](execution.md) · [Structure](structure.md)

A headless TypeScript library for real-time web apps that use a ting as their
backend. People in the browser and agents using the CLI work on the same files,
messages and workflows. The app chooses its UI framework and design system.

Version 1 is online only and runs against an unmodified `tingd`.

```text
browser ── cookie, HTTP and one WebSocket ──▶ Node server ── signed requests ──▶ tingd
```

## Trust boundary

**Anyone who can reach the site can sign up and act in every ting the server's
token can reach.** Version 1 is for a tailnet or another network that already
controls who can open the site. Passkeys establish who someone is. They do not
limit what that person can do.

The Node server holds the ting token and every user's identity keys, so it can
act as any of its users. Access control will come from ting later. Browsers may
call `exec` directly, and client mutations are a convenience with no security role.

## Login

1. The browser registers a passkey. The server verifies it and creates an account.
2. The server generates the account's Ed25519 and X25519 keys and a random
   identity such as `web:todo:4f9c…`, then enrolls a `human` IAM with the
   display name the person chose.
3. The browser receives an opaque session ID in an `HttpOnly`, `Secure`,
   `SameSite=Lax` cookie. Later logins use the passkey alone.

The IAM belongs to the account. An account can have several passkeys, so adding
or replacing one keeps the IAM, its feed and its history. A logged-in user can
add another passkey. Version 1 has no recovery for someone who loses them all.

Store accounts, passkeys, sessions and keys in one SQLite file. Encrypt the
identity keys with a secret from the server's environment. Back up both. Losing
either one orphans the IAMs, because ting cannot replace an enrolled key.

Passkeys are bound to a hostname. Choose a stable HTTPS name before inviting
people. `localhost` works for development.

## Node server

| Route | Purpose |
| --- | --- |
| `/ting/auth/*` | Register, log in, log out, add a passkey, read the current user |
| `/ting/v1/*` | Sign and forward allowed ting requests as the session's user |
| `/ting/live` | Relay one ting live socket for each browser socket |
| `/ting/content` | Load file contents in batches |

- Discard any ting credential, identity, key or signature header sent by the
  browser. Forward an explicit list of routes. Leave out token, admin and
  identity closure routes.
- Check `Origin` on every write and WebSocket upgrade. The cookie alone would
  let another site run `exec` as the user.
- Close a session's sockets on logout or expiry.
- Hold one connector lease per logged-in IAM and share it between tabs, so
  presence reflects people with the app open.

The handler accepts standard `Request` objects, with a small adapter for Node's
HTTP and WebSocket upgrade. The app can mount it beside its own framework.

## Collections and content

A collection maps a path pattern to a schema. Each record is one JSON file.

```ts
const app = defineApp({
  collections: { todos: collection("/todos/{id}.json", Todo) },
  mutations: {
    finish: mutation(Id, (tx, id) => tx.todos.update(id, { done: true })),
  },
})

const todos = client.todos.list()
todos.subscribe(render)
await client.finish("a1")
```

**Live lists carry hashes. Content loads on demand.** Every file row already has
a `blake3` hash, so the client keeps a content cache keyed by hash.

1. The live query delivers rows with paths, revisions and hashes.
2. The client requests hashes it lacks. Requests made in the same tick become
   one batch, and concurrent requests for one hash share a fetch.
3. When a row's hash changes, the record keeps its previous value, marked
   `stale`, until the new content arrives.
4. A file can change between the row and the fetch. Read the hash together with
   the content and cache under that returned hash. The next live frame brings
   the row up to date.
5. Saving a record puts its bytes in the cache, so its author never refetches it.

Hashes never go out of date, so entries need only a size limit. The Node server
keeps a second cache shared by its users. Look up content by ting, resource and
hash. Once ting has access control, check the user's access to the resource
before serving a cached hash. Knowing a hash must not grant access.

`list()` loads content for all of its rows by default, since most small lists
render it. `list({ content: "visible" })` loads a record when a component reads
it. Sorting or filtering by a field needs the content of every candidate row.
Lists are ordered by path and return up to 500 rows per page.

The schema can be any [Standard Schema](https://standardschema.dev). Validate
when reading, because agents can write files too, and expose an invalid record
as an error on that record. An app can also install a [structure](structure.md)
so that ting rejects invalid writes from everyone.

## Mutations

A mutation is a synchronous function from current records to changes.

1. Run it against local state and show the result at once.
2. Send all its changes as one `exec`, with an idempotency key. Guard each record
   it read with the hash it saw. Without that guard a request that starts after
   someone else's edit would overwrite it without a conflict.
3. On a conflict, load current content, run the function again and resend. Give
   up after three attempts, roll back and reject the promise.
4. Keep the local change on top of live data until each affected row reaches the
   `version` in the receipt, or its removal arrives. A receipt without a version
   made no change and settles at once.
5. After a lost response, retry with the same idempotency key and token.

Generate the script in one place, with every path and value quoted. `client.exec`
is available for anything the collection API does not cover.

## Other state

The client also exposes messages and threads, workflows, people and presence,
and tings, each as a store over the matching live view.

- Every store has `get()`, `subscribe()` and a status. Equal queries share a view,
  which closes shortly after its last subscriber leaves.
- All stores share one socket. Ting allows 64 views per socket. Report an error
  naming the open views when an app reaches that limit.
- Apply each live batch before notifying subscribers, so related views agree.
- After a disconnect, reopen state views and resume streams from their last
  position. Writes fail immediately while offline.
- Direct messages are visible to everyone who can read the ting. The API and
  its documentation must not call them private.

Typing indicators are left out. The Node server can later relay short-lived
signals between browsers without involving ting.

## Package

Keep one package in this repository at `packages/web`, so a protocol change and
its client change land together.

| Entry | Contents |
| --- | --- |
| `client` | Connection, cache, collections, mutations and stores. No DOM or framework dependency. |
| `server` | Passkeys, sessions, signing, proxy and content cache |
| `react` | Hooks over the client stores |
| `testing` | Start a disposable `tingd` with signed-in test users |

pnpm can install a subfolder of a git repository. npm cannot, so attach a
packaged tarball to releases for npm users.

## First slice

Build passkey login and a shared todo list with the React adapter. It is done
when these checks pass against a real `tingd`.

- Register, log out and log in with a virtual authenticator. The IAM is unchanged,
  including after adding a second passkey.
- Two browsers and a CLI agent edit one list and all see each change.
- Two people change different fields of one record at the same moment. Both
  changes survive.
- A change to one of 300 records fetches one content entry.
- Stop and restart `tingd`. The client recovers without a reload or a missed change.
- A forged identity header and a request from another origin are both rejected.

## Measurements

Release `tingd` 0.2.0 over loopback on the development Mac, with small records.
Medians cover 9 runs, or 100 for the write and live update.

| Operation | Median |
| --- | --- |
| Commit a small write | 3.5 ms |
| Receive the resulting live update | 15.7 ms |
| List 300 rows with hashes, about 100 KB | 2.1 ms |
| Load one record | 0.4 ms |
| Load 300 records with 16 parallel queries | 28.9 ms |
| Load 300 records with one `exec` | 5.4 ms |

Start with parallel queries. Each returns the content with its hash from one
snapshot, needs no output parsing and avoids the `exec` output limit. Passkeys,
the Node relay, presence leases and lists above 300 rows are not yet tested.

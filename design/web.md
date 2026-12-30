# ting-app: web apps on Ting

**Design proposal · 30 December 2026** · [Live views](live.md) · [Identity](identity.md) · [Execution](execution.md) · [Structure](structure.md)

A headless TypeScript library for real-time web apps that use a ting as their
backend. People in the browser and agents using the CLI work on the same files,
messages and workflows. The app chooses its UI framework and design system.

Version 1 is online only. It needs one addition to `tingd`, a
[plain HTTP interface for files](#file-http-interface). Login, live views and
messages use what ting already has.

**Status.** This is a proposal for the layer above [ting-core](ting-core.md), which is
built first. Revisit the client API here once `ting-core` works. The
[file HTTP interface](#file-http-interface) is agreed and belongs to `tingd`.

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

## File HTTP interface

Add conventional file routes to `tingd`. `exec` stays as it is for scripts and
for changes that combine edits with messages or workflows. Messages already have
`POST /v1/tings/{ting}/messages`.

| Route under `/v1/tings/{ting}` | Operation |
| --- | --- |
| `GET /files/{path}` | Return the file's bytes. `If-None-Match` can return 304. |
| `PUT /files/{path}` | Create or replace a file with the request body |
| `DELETE /files/{path}` | Delete a file |
| `POST /files` | Apply several changes in one commit |

```http
PUT /v1/tings/t-12345/files/todos/a1.json
If-Match: "df20119d…"

{"title":"Check the log","done":true}
```

- The `ETag` is the quoted `blake3` hash that live rows already carry.
- `If-Match` requires that content. `If-None-Match: *` on a `PUT` requires that
  the path is free. A `PUT` with neither overwrites. A failed condition returns
  412 with the current hash and revision.
- A write returns the commit `version` with each file's path, resource ID,
  revision and hash. An overwrite keeps the resource ID. A write that changes
  nothing commits nothing.
- `PUT` creates missing parent folders where the structure permits them.
- Permissions, structure validation, events, history and idempotency keys work as
  they do for `exec`. A race during the commit still returns 409.
- Request bodies share the existing 8 MiB staging limit. Larger files use
  [transfers](large-files.md). Folders are listed with queries.

A batch can also check a file that it only read. `null` means the path must be free.

```json
{"message":"Finish the review","changes":[
  {"op":"put","path":"/todos/a1.json","content":"{…}","if_match":"df20119d…"},
  {"op":"put","path":"/todos/b2.json","content":"{…}","if_match":null},
  {"op":"check","path":"/settings.json","if_match":"c11df74d…"},
  {"op":"delete","path":"/todos/c3.json"}
]}
```

The handlers stage changes in the same tree that `exec` uses and share its commit
path. Two parts of the request layer need work. It currently parses bodies as JSON,
so these routes need raw bodies and responses. `If-Match` and `If-None-Match` must
join the optional headers covered by the [request signature](identity.md#wire-format),
in the server, the Rust client and the Node test client. Otherwise a proxy could
remove a condition without detection.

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
5. A write returns the new hash. Cache the saved bytes under it, so the author
   never refetches them.

Hashes never go out of date, so entries need only a size limit. The Node server
keeps a second cache shared by its users. Look up content by ting, resource and
hash. Once ting has access control, check the user's access to the resource
before serving a cached hash. Knowing a hash must not grant access.

`list()` loads content for all of its rows by default, since most small lists
render it. `list({ content: "visible" })` loads a record when a component reads
it. Plain lists are ordered by path and return up to 500 rows per page.

The schema can be any [Standard Schema](https://standardschema.dev). Validate
when reading, because agents can write files too, and expose an invalid record
as an error on that record. An app can also install a [structure](structure.md)
so that ting rejects invalid writes from everyone.

## Queries

**Filter, sort and aggregate inside ting.** The browser receives the ordered
matches and loads only the content it lacks.

```ts
client.todos.list({ where: { done: false }, orderBy: "title", limit: 50 })
client.todos.list({ jq: 'select(.done == false and (.tags | index("urgent")))' })
client.query("overdue-by-owner", { before: "2027-01-01" })
```

| Form | Runs as |
| --- | --- |
| `where`, `orderBy`, `limit` | `jq` generated by the library. The usual choice. |
| `jq` | The app's own `jq` filter over each record |
| `client.query(name, args)` | A command in `/.config/scripts/bin`, usually [Monty](../skills/topics/monty.md). Use it for joins, grouping and totals. Agents can run the same command. |

Every form is a read-only `exec`. For lists, the same script ends by returning the
path, resource ID, revision and hash of each match, so order and hashes come from
one snapshot. Pass values as quoted arguments and never splice them into a program.

```sh
jq -c --argjson done false 'select(.done == $done) | {p: input_filename, k: .title}' /todos/*.json |
  jq -s -r 'sort_by(.k) | .[:50] | .[].p' |
  while IFS= read -r p; do ting meta "$p"; done | jq -c '[.path, .id, .revision, .blake3]'
```

**Every query is live.** The Node server holds the result and sends browsers only
the differences, in the same snapshot, upsert, remove and order form as ting's live
views. It includes content that is new to the browser. People with the same query
open share one result. Once ting has access control, share only between users with
the same access.

Open an `events` view with the collection's glob as `to` before the first run. It
reports edits, deletions and moves there and ignores the rest of the ting.

**Lists update one record at a time.** A list filter looks at a single record, so
run the same `jq` on just the changed files and add, remove or move them in the
held result. Keep the sort key and hash of every match, including those past
`limit`, to know which record moves up when one leaves. Each check reads the file's
current state, so repeated events do no harm. Run the checks for one query in order.

**Named queries rerun with a throttle.** A script can depend on many files, so it
declares the globs it reads and runs again when something there changes.

- Run at once on the first change after a quiet period. Then wait at least 250 ms or
  four times the last run's duration, whichever is longer, before starting again.
  This keeps one busy query to about a fifth of one worker's time.
- Combine changes that arrive meanwhile into one later run. Always run once more
  after the last change, so the result ends up current.
- Allow one run at a time per query and two across the Node server, leaving most of
  ting's 32 request slots free. Queue the rest fairly.
- Keep showing the previous result, marked `stale`. Back off after errors and stop
  when nobody is watching. A script can declare a longer minimum interval.

After a disconnect, resume events from the last processed position. If that fails,
run the query in full.

- For a pending local change, evaluate `where` and `orderBy` in the browser on that
  record. Other queries update when the server's result arrives.
- One unparsable file fails a `jq` query. Report the file's path. A structure
  prevents this for the collection.

A full run reads every record in the collection. `exec` allows 5 seconds, 32 MiB of
reads and 8,192 entries per folder. Divide larger collections into folders, for
example by project or month, and query one at a time. An index in ting is the
next step if apps outgrow this.

## Mutations

A mutation is a synchronous function from current records to changes.

1. Run it against local state and show the result at once.
2. Send all its changes as one `POST /files`, with an idempotency key. Set
   `if_match` on each record it read, so a stale edit fails instead of
   overwriting someone else's change.
3. On a 412 or 409, load current content, run the function again and resend. Give
   up after three attempts, roll back and reject the promise.
4. Keep the local change on top of live data until each affected row reaches the
   `version` in the receipt, or its removal arrives. A receipt without a version
   made no change and settles at once.
5. After a lost response, retry with the same idempotency key and token.

`client.exec` is available for anything the collection API does not cover.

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
- With 5,000 records, many viewers and an agent making rapid edits, every live list
  ends up equal to a fresh full run. Report the delay from write to browser.
- A slow named query under constant edits stays within its throttle and still shows
  the final state.
- Stop and restart `tingd`. The client recovers without a reload or a missed change.
- A file write with an old hash returns 412 and changes nothing. A batch with one
  failed condition commits none of its changes.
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

These queries filter on two fields, sort by title and return the first 50 matches
with their hashes. Records are about 250 bytes. Medians cover 5 runs.

| Records | `jq` | Monty |
| --- | --- | --- |
| 300 | 7.5 ms | 12.8 ms |
| 2,000 | 25 ms | 63 ms |
| 5,000 | 57 ms | 154 ms |

A folder with 10,000 records is rejected.

Load content with parallel queries. Each returns the content with its hash from
one snapshot. The write was measured through `exec`. The file routes, passkeys,
the Node relay, presence leases and many people running
live queries at once are not yet tested.

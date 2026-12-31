# Live application views and the ting ledger

A ting has one ordered ledger of messages. Every message can address actors,
resources or both. **Direct addresses select deliveries and confer no privacy.**
A joined reader with resource.read can browse historical correspondence, including
direct-only posts. Apply sender visibility and redact hidden recipients before
returning rows or computing counts. A message to several matching resources appears
once. Exact reads and replies support this same access. Preserve independent
participant and personal feed access. The actor feed records actual deliveries
and retains its private reasons and its own cursor.

A regular user token can run the same ting queries and live views without
selecting an identity. It can already join any ting, so this reveals nothing
new. Such a reader leaves no trace in the roster. Filters on `me`, the personal
feed, transfers and every mutation still need an identity. Restricted tokens
always act as an enrolled, joined actor.

Use `ting messages` or `GET /v1/tings/{ting}/messages`. Combine sender,
recipient, root thread ID, full-text search, time range and exclusive sequence bounds.
Paths and globs match paths at publication. Resource IDs survive moves. Sequence
numbers can have gaps. Request bodies explicitly. Page backwards with the oldest
returned sequence. This query also powers the live end of a conversation.

## Ledger search

Each ting indexes the TLDR and body of each new event together in one
contentless FTS5 row keyed by event sequence. A commit indexes its new rows
after writing bodies and before committing. A rollback discards both. A retry
that returns a saved receipt does no indexing. Subscription bookkeeping has
neither field and stays out of the index.

Use the resource search grammar. All terms must match within one event.
Separate terms may match different fields. A quoted phrase stays in one
field. Scan matching row IDs in sequence order within the cursor bounds,
apply the ordinary visibility and ledger filters before limiting, and return
the same chronological envelopes as an unfiltered page. Both `messages`
and `events` use this path for HTTP and live views. The personal feed still
searches saved summaries locally in the actor database.

## Protocol

One authenticated `/v1/live` WebSocket serves multiple tings. Use `POST /v1/query`
for a single read using the same query object. Ordinary HTTP mutations continue
to use their existing endpoints. See [live examples](../skills/topics/live.md)
for the wire format. Views are ephemeral and unrelated to stored feed subscriptions.
Opening a socket neither joins tings nor takes over connector delivery.

- Send a map of all currently visible views in `replace`. Omitted IDs close,
  new or changed queries start fresh and equivalent queries retain their state.
  Alternatively send maps in `open` and lists in `close` together. Reject ambiguous
  edits. A client generation can identify responses to a particular view set.
- State queries describe bounded windows of tings, actors, resources, a document,
  workflows or search results. Expand folders by adding views. Initial snapshots
  give way to upserts, removals and order changes. Follow IDs across moves or
  paths across replacements. Only request inline content for the open file.
  Retrieve immutable large content with the transfer API.
- Streams cover messages, activity, versions and personal deliveries. Initially
  load the latest N in chronological order. Append all later matches even across
  bursts larger than N. Fetch older pages separately with `before`. Resume with
  `after` and the last applied position or reopen from the latest window.
  Use ting event positions for messages/activity, commit versions for history,
  and actor ordinals for feed. No ordering or transaction spans tings.

## Consistency and cost

Subscribe to wakeups before reading. Sample data and its high-water mark in
one short SQLite snapshot. Refresh related views together and apply the resulting
ting batch atomically. Wakeups are hints. Coalesce bursts, recover missed hints
by reading durable positions, and never block a writer on a socket. Recompute
bounded state windows and diff keyed rows. Keep only forward positions for
streams. Release readers before network I/O. Bound inputs, outputs and slow
clients. A disconnected client recreates its views.

Registry changes and lease expiry drive presence. Committed operations appear
in activity streams. Check access on refresh and terminate access on expiry or
revocation. The actor ledger may ingest visible tings on demand without moving
the connector cursor. Personal reasons never appear in ting activity.

## Example app

A sidebar, conversation and roster can share one socket. The application names
each view and can combine tings in one map.

```json
{"generation":1,"replace":{
  "sidebar":{"type":"resources","ting":"t-12345","path":"/*","include":["children","workflow","messages"]},
  "chat":{"type":"messages","ting":"t-12345","to":"/docs/**","limit":50,"bodies":true},
  "team":{"type":"actors","ting":"t-67890","filter":"connected"}
}}
```

The first ting yields one batch. The team roster arrives separately from
the registry. An empty conversation still gets a frontier. When `include`
requests `"messages"`, every resource row includes `messages.count` for
messages addressed to that resource itself; folder rows also include
`messages.total` for distinct visible messages targeting any current resource
at or below the folder (following moves; messages to deleted files no longer
count under subfolders, while `/` counts and lists every visible message in the
ting including direct messages and messages to deleted files). Message views
accept `"subtree": true` with `to` set to a folder path or resource ID to list
the exact same current-tree set.

```json
{"generation":1,"ting":"t-12345","changes":[
  {"view":"chat","snapshot":[],"through":234,"more":false},
  {"view":"sidebar","snapshot":[],"more":false}
]}
```

Open the selected file while leaving other views alone.

```json
{"generation":2,"open":{"doc":{"type":"resource","ting":"t-12345","id":"res-7h2k9abc","include":["content"]}}}
```

Process batches in socket order, including changes for retained views during
a transition. A generation tags the whole active set. A malformed control frame
leaves the set intact. A failed read closes the affected view with an error.
Discard inaccessible rows on closure. Resume streams with their last applied
`through` and the same filters and credential. Deduplicate by ting and sequence
or by personal feed ordinal.

For a stream snapshot, `more` means older rows are available. Ask for `before`
the oldest row in a separate HTTP call. For a forward scan it means newer rows
remain. The socket sends these automatically in batches of up to 500 rows, independent of the initial window. A state view and a stream can
describe the same SQLite snapshot while the stream still has rows to transmit.
Apply each batch together and allow for this catch-up.

## Implementation boundaries

A bounded in-memory broadcast carries registry and ting wakeups. Each socket
coalesces for 10 ms and groups affected views by source. A lagged receiver
refreshes from durable state. Each ting group shares one reader transaction.
The first implementation compares bounded state windows per socket. Repeated
queries across sockets can be shared later if measurement warrants it. Live
sockets are capped at 32 per enrolled actor (or anonymous reader per token),
1,024 per user token, 4,096 globally and 64 pending pre-login upgrades,
returning `busy` (HTTP 429 or an error frame before close) when full. Long-poll
waiters are capped at 16 per actor, 2,048 per user token and 8,192 globally.

The registry owns presence and saved joins. Activity means committed messages,
workflow transitions and resource operations. There is no in-flight operation
telemetry. Activity excludes subscription bookkeeping. The optional client MCP
tool uses the HTTP query endpoint with local credentials. Data responses
do not inherit public caching hints from documentation.

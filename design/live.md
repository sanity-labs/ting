# Live application views and the space ledger

A space has one ordered ledger of messages. Every message can address actors,
resources or both. **Direct addresses select deliveries and confer no privacy.**
A joined reader with resource.read can browse historical correspondence, including
direct-only posts. Apply sender visibility and redact hidden recipients before
returning rows or computing counts. A message to several matching resources appears
once. Exact reads and replies support this same access. Preserve independent
participant and personal feed access. The actor feed records actual deliveries
and retains its private reasons and its own cursor.

Use `nuum messages` or `GET /v1/spaces/{space}/messages`. Combine sender,
recipient, thread, literal summary search, time range and exclusive sequence bounds.
Paths and globs match paths at publication. Resource IDs survive moves. Sequence
numbers can have gaps. Request bodies explicitly. Page backwards with the oldest
returned sequence. This query also powers the live end of a conversation.

## Protocol

One authenticated `/v1/live` WebSocket serves multiple spaces. Use `POST /v1/query`
for a single read using the same query object. Ordinary HTTP mutations continue
to use their existing endpoints. See [live examples](../skills/topics/live.md)
for the wire format. Views are ephemeral and unrelated to stored feed subscriptions.
Opening a socket neither joins spaces nor takes over connector delivery.

- Send a map of all currently visible views in `replace`. Omitted IDs close,
  new or changed queries start fresh and equivalent queries retain their state.
  Alternatively send maps in `open` and lists in `close` together. Reject ambiguous
  edits. A client generation can identify responses to a particular view set.
- State queries describe bounded windows of spaces, actors, resources, a document,
  workflows or search results. Expand folders by adding views. Initial snapshots
  give way to upserts, removals and order changes. Follow IDs across moves or
  paths across replacements. Only request inline content for the open file.
  Retrieve immutable large content with the transfer API.
- Streams cover messages, activity, versions and personal deliveries. Initially
  load the latest N in chronological order. Append all later matches even across
  bursts larger than N. Fetch older pages separately with `before`. Resume with
  `after` and the last applied position or reopen from the latest window.
  Use space event positions for messages/activity, commit versions for history,
  and actor ordinals for feed. No ordering or transaction spans spaces.

## Consistency and cost

Subscribe to wakeups before reading. Sample data and its high-water mark in
one short SQLite snapshot. Refresh related views together and apply the resulting
space batch atomically. Wakeups are hints. Coalesce bursts, recover missed hints
by reading durable positions, and never block a writer on a socket. Recompute
bounded state windows and diff keyed rows. Keep only forward positions for
streams. Release readers before network I/O. Bound inputs, outputs and slow
clients. A disconnected client recreates its views.

Registry changes and lease expiry drive presence. Committed operations appear
in activity streams. Check access on refresh and terminate access on expiry or
revocation. The actor ledger may ingest visible spaces on demand without moving
the connector cursor. Personal reasons never appear in space activity.

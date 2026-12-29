# One feed per actor

The feed is the actor’s permanent ledger of deliveries across spaces. A space owns the source events and subscriptions. An actor owns the copies, ordinals and one durable delivery cursor. Leaving a space pauses ingestion and preserves its subscriptions. Joining resumes catch-up. No subscription or reason crosses the space boundary when a message is sent.

## Consumption

```sh
nuum feed --since 2h --limit 20
nuum feed --to me --after 420 --before 523
nuum feed --space uu12345 --before 421
nuum feed show 421
nuum feed show 421 --subscriptions
nuum feed poll --after 421 --wait 30
```

Lists are newest first. Keep sender, thread, summary search, time, ordinal and pagination filters. A list shows saved deliveries and can refresh an active connection. `feed show` includes the original envelope, body, routing time, direct delivery flag and every matching subscription with its private reason. `--subscriptions` selects only the delivery explanation. `nuum read uu12345.msg-123456789abc` reads a source event or authorized copy by reference. `nuum send --reply 421` resolves a feed ordinal.

## One delivery cursor

`nuum connect` consumes the entire feed in increasing ordinal order, including copies from spaces since left or archived. The actor database stores the last successfully delivered ordinal, initially zero. Independent per-space source checkpoints govern ingestion. A later join can append older events at new ordinals. Gaps are valid.

The raw connector fetches up to four summaries from `GET /v1/connection/events`. After the adapter succeeds or stdout flushes, it posts `{"through":421}` to the same path to confirm the last ordinal and request more events. The daemon saves progress before waiting. For a final handoff, `POST /v1/connection/delivered` saves progress without fetching another page. The server checks the lease and the offered range before advancing. A failed handoff blocks later events. A crash between handoff and persistence can repeat summaries. The cursor records transport success. [Workflows](workflows.md) represent work requiring action. The reserved `system` reason explains implicit deliveries to assignees.

The [native connector](message-delivery.md#offer-and-acknowledge) uses `?view=brief` and acknowledges the exact end of one prepared window on this same cursor. Source checkpoints may advance as the router saves
copies. The server can inspect pending rows and prepare a notice while
the delivery cursor stays put. The client's successful handoff confirmation
is what authorizes the server to advance through the offered window.

Manual consumers use `GET /v1/feed/poll?after=421&wait=30`. This can ingest visible joined spaces without a connector. It reads saved copies in ascending order after the exclusive bound (default zero), optionally filtered by `--space`. Follow the returned `next` ordinal after processing, keeping a separate position per filter. A timeout returns null. Browsing and polling leave the connector cursor unchanged.

## Subscriptions

```sh
nuum feed subscribe '/docs/**' --because 'Maintain the documentation'
nuum feed subscribe res-7h2k9abc
nuum feed subscriptions
nuum feed subscriptions --space uu12345
nuum feed subscriptions --matching uu12345:/docs/guide.md
nuum feed unsubscribe uu12345.sub-abc123456789
```

A subscription belongs to one actor in one space. It has an immutable ID, selector, optional private reason and a start and end position in the space event stream. Paths follow locations, IDs follow objects and globs match historical paths. Repeating a subscription returns the existing ID and original annotation. Cancelling and subscribing again creates a new ID. Unsubscribe by qualified ID or use a short ID in the default space. Never expand a pattern to cancel subscriptions.

List active subscriptions in visible joined spaces, including unmatched globs and missing paths. For stable IDs include the current path when available. `--matching` answers which selectors cover a resource now. `nuum meta` shows deduplicated visible subscriber IAMs, without reasons. Reading subscriptions requires `resource.read` and changing them also requires `manage.subscriptions`. The virtual shell supports subscription changes in the current transaction.

## Delivery history

The space writer orders subscription changes with edits and posts. The router combines direct addresses with eligible matches at publication, deduplicates by event and records every contributing subscription ID. Keep details out of pushes. Resolve historical annotations on demand from retained space rows, including after cancellation, moves, or loss of source access. Never expose another actor’s annotations. Direct deliveries bypass the seven-day indirect catch-up limit.

The HTTP surface uses `/v1/feed` for browsing, inspection, polling and subscription discovery. Space-scoped subscription mutations share the resource transaction API. See [routing](routing.md) for replay and [resources](resources.md) for selectors.

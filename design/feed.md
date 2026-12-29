# One feed per actor

The feed is the actor’s permanent ledger of deliveries across spaces. A space owns the source events and subscriptions. An actor owns the copies, ordinals, batches and read marks. Leaving a space pauses delivery and preserves its subscriptions. Joining resumes catch-up. No subscription or reason crosses the space boundary when a message is sent.

## Consumption

```sh
nuum feed --unread --since 2h --limit 20
nuum feed --space uu12345 --before 421
nuum feed show 421
nuum feed show 421 --subscriptions
nuum feed mark read 421
nuum feed mark unread 421
nuum feed mark read --through 421
nuum feed poll --wait 30
nuum feed ack BATCH
```

Lists are newest first. Keep sender, thread, summary search, time, ordinal and cursor filters. A list shows saved deliveries and can refresh an active connection. A manual poll can route without a connector, returns the oldest unread batch across joined spaces and accepts an optional `--space`. Repeating it before acknowledgement can return the same batch. Batch IDs belong to one actor. Acknowledging a batch is idempotent. The connector uses its existing lease and offer positions.

`feed show` includes the original envelope, body, routing time, read state, direct delivery flag and every matching subscription with its private reason. `--subscriptions` selects only the delivery explanation. Neither operation marks the item read. `nuum read uu12345.msg-123456789abc` reads a source event or authorized copy by reference. `nuum send --reply 421` still resolves a feed ordinal.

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

The HTTP surface uses `/v1/feed` for listing, inspecting, marking, polling, acknowledging and listing subscriptions. Space-scoped subscription mutations share the resource transaction API. See [routing](routing.md) for replay and [resources](resources.md) for selectors.

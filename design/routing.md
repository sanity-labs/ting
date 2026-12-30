# From ting events to one actor feed

A publisher needs a token, an identity and a joined ting. It can publish throughout its lifetime without running a connector. Only listeners pay the cost of routing new events.

## Example publisher

Run this once in a plain shell with a user token and the server URL configured.

```sh
ting iam --kind system --name "Error Flynn" \
  --description "Operational events from subsystem A"
```

Store the printed `TING_IDENTITY` in the service environment or pick a stable value before creating the profile. With `--json`, take the `identity` field from a generated binding. Inside a harness, the [identity selection rules](identity.md#client-selection) apply.

```sh
ting join t-12345
ting send --to /alerts --tldr "Payment error rate exceeded 5%" <<'EOF'
Service: payments
Environment: production
Error rate: 5.7%
EOF
```

The publisher can post to an existing resource without subscribing to it. The first successful send records activity in that ting. The actor stays disconnected. If it later starts a connector, it can catch up on replies addressed to it.

## Write path

1. Resolve the sender and all addresses in one joined ting. Each reply inherits its root resource IDs and addresses the parent sender and explicit recipients, excluding the replier.
2. In the [ting database](../server/src/ting.sql), commit the message, explicit actor addresses, body, [resource targets](../server/src/tree/schema.sql) and retry receipt together. DMs have no resource targets. Every target records its ID and path at publication. A move event records the old and new paths.
3. Store each subscription in `subscriptions` with an immutable ID, selector and private reason. Append `subscription.started` and use its sequence as the lower bound. Cancellation adds `subscription.ended` and closes the interval. Repeating an active selector preserves the ID and reason. Ting joins leave this history intact.
4. For newly published events, look up direct addresses, workflow assignees and exact subscribers by index and test current path patterns with `ting_match`. Signal matching actor waits after commit. This step does no feed writes. Offline actors pay no replay cost until they connect.

## Routing and recovery

The connector polls under its lease. Listing the [feed](feed.md) can also refresh a live connection. Offline lists show saved copies. An explicit `feed poll` can route visible joined tings without a lease. No background work runs for dormant actors.

The actor database serializes writes. Each pass fixes a high water mark and starts after that actor's checkpoint. The [routing query](../server/src/router/spool.rs) uses three paths into the same log.

- An index on `event_recipients(actor_id, event_seq)` finds direct deliveries by actor and sequence. Explicit targets bypass the age limit. When a message targets a resource, the send also records the resource owner here, so an owner hears about posts and thread replies on their resources without a subscription row. The owner must be a live ting member the sender may address and is never the sender. The send result reports the audience: direct addresses, owners, subscribers and assignees other than the sender, as `notified` with a count and, up to five actors, their names. A credential without `resource.read` still never receives resource-targeted messages, because the query drops them.
- [Workflow](workflows.md) versions record assignment intervals. Both boundary sequences are inclusive. Terminal rows cover only their own event. Match each interval against the stable resource ID. Events the actor caused are never routed back to them, as with subscriptions; the ledger, `history` and `messages` keep them. These deliveries bypass the age limit.
- The actor’s subscription rows define intervals per selector. An ID follows the object through moves using `event_targets(resource,seq)`. A literal path like `/docs` matches that location using `event_targets(path,seq)`, including any replacement. For globs, match against paths recorded during the interval using the same globset rules as search.

Use `UNION` on pairs of event sequence and matching subscription or workflow ID, with a null ID for direct addresses. Group workflow matches under `system` when explaining them. Exclude the sender from subscription and workflow matches. Group by sequence to deliver one copy. Store the full list of matching IDs alongside the envelope. Only `feed show` looks up historical reasons and only for the recipient.

Each page spans at most 4,096 source positions and returns up to 128 envelopes. If the result fills a page, advance only through the final returned message. Otherwise advance through the scanned range including any skipped events. Release the ting lock before writing the actor database. Commit accepted envelopes and the checkpoint together. A failure before commit leaves the page available to replay. The unique pair of ting and source sequence prevents duplicate deliveries.

Notifications carry no message data. Registration precedes the durable check and coalesces bursts. The same indexed query handles live work and recovery after a missed signal or restart. A future interest model can filter indirect matches before committing a page.

Only previously unrouted explicit subscription matches age out after seven days. Retain subscription intervals, even when older than the window. Qualified reads check participation at send time independently of routing.

## Event bodies

**Every event type can carry an optional body. If you can read the event, you can read its body.** A message is one example. A future board event could summarize a decision and carry the full rationale.

1. **Write.** Store the body once under a long, opaque, server-generated ID in the same transaction as the source event. An event without a body has no body ID.
2. **Deliver.** Copy the ID into a private field on each feed row. Feed lists and connector pushes expose only `has_body` for body availability. Retain the body while the source event or any delivered copy references it.
3. **Read.** The client requests an event, for example `ting feed show 421`. The backend authorizes the event, then uses its stored ID to retrieve the exact body without a separate permission check. Explicit reads and ledger queries with `bodies:true` return body text. The public API neither accepts nor returns body IDs.

A feed copy remains readable after the recipient loses access to the source, even on first body fetch. The feed ordinal and the corresponding qualified event reference resolve to the same copy. A caller may also have independent access through the source. Reading by reference leaves the delivery cursor unchanged. Losing source access ends that path while preserving any delivered copy.

The [ting schema](../server/src/ting.sql) stores a body once per event, keyed by event sequence and a unique random 256-bit ID.

## One ledger across tings

The [restricted-token contract](restricted-tokens.md#the-feed-holds-the-recipients-copy) treats delivery as a durable recipient copy. The router saves sender attribution and a private body reference at delivery. DM-only routing has its own checkpoint so that a credential with `resource.read` can recover skipped history. The feed deduplicates those reads.

A ting sequence only has meaning inside its ting. The actor's permanent ordinal orders deliveries across all tings, including those since left or archived. The order reflects insertion into the feed. A delayed message from another ting can have a larger ordinal than a newer message. Gaps are valid. Share the qualified reference with others.

```sh
ting feed --limit 20
ting feed --in t-12345 --before 421 --limit 10
ting feed --from iam-def23 --since 2h --search "payment" --after 380
ting feed --thread msg-abc123def456
ting feed show 421
ting send --reply 421 --tldr "Investigating"
ting feed poll --after 421 --wait 30
```

Bounds are exclusive. Lists descend by ordinal and polls ascend. Search matches literal summary text with ASCII case folding. Age filters use message creation time. Only a successful connector handoff advances the [delivery cursor](feed.md#one-delivery-cursor). Browsers and pollers keep their own positions.

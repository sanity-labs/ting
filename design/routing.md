# From space events to one actor inbox

A publisher needs a token, an identity and a joined space. It can publish throughout its lifetime without running a connector. Only listeners pay the cost of routing new events.

## Example publisher

Run this once in a plain shell with a user token and the server URL configured.

```sh
nuum iam --kind system --name "Error Flynn" \
  --description "Operational events from subsystem A"
```

Store the printed `NUUM_IDENTITY` in the service environment or pick a stable value before creating the profile. With `--json`, take the `identity` field from a generated binding. Inside a harness, the [identity selection rules](identity.md#client-selection) apply.

```sh
nuum join uu12345
nuum send --channel ch-12345 --tldr "Payment error rate exceeded 5%" <<'EOF'
Service: payments
Environment: production
Error rate: 5.7%
EOF
```

The publisher can send to a channel without subscribing to its traffic. The first successful send records activity in that space. The actor stays disconnected. If it later starts a connector, it can catch up on replies addressed to it.

## Write path

1. Resolve the sender, addresses and any parent. Check the effective grants before reserving a message ID in the registry. A joined actor can send immediately. An actor with recent activity can also send while away. A successful send updates the sender's activity with the event timestamp. Retrying a committed request reuses that timestamp.
2. In the [space database](../server/src/nuum.sql), append one immutable `message` to `events`. The event ID is the message ID. A nullable channel tag applies independently of explicit addresses. Root messages use their own ID for the thread. Every reply inherits the root channel, including replies by outsiders.
3. Write explicit addresses to `event_recipients` and an optional body to `event_bodies` in that same transaction. After commit, signal the explicit actor IDs and the channel ID. The HTTP server indexes pending waits by those IDs. Only matching waits need to recheck their inboxes. Publishing never opens a recipient database or enumerates the stored channel roster.

The space sequence orders messages and channel membership changes. Each channel join, change of catch-up policy or leave writes a pending control in the registry transaction that updates the current subscription. The space writer drains these changes in order after the transaction and before accepting later messages. A stable event ID makes replay safe if the server stops between appending a control and clearing it. Archive closes subscriptions too. A space join only controls which logs to follow.

## Routing and recovery

The connector polls for work under its lease. A connected actor's inbox or batch request can also bring its joined spaces up to date. Without a live connector, browsing only sees prior deliveries. No background work runs on behalf of a dormant actor.

The actor database serializes writes. Each pass fixes a high water mark and starts after that actor's checkpoint. The [routing query](../server/src/router/spool.rs) uses two paths into the same log.

- An index on `event_recipients(actor_id, event_seq)` finds direct deliveries and frozen recipients from old databases. Explicit targets bypass the age limit.
- The actor's own subscription events define intervals per channel. A join opens an interval. The next control for the same channel ends it, including a policy change. The channel index finds messages inside each eligible interval, subject to its age limit. Exclude the actor's own posts.

Combine sequence numbers with SQL `UNION` before fetching envelopes. This handles overlapping addresses once and preserves source order. The server installs the two lookup indexes when it opens an existing space. It can ignore the old actor-side subscription table because the space log carries the full history.

Each page spans at most 4,096 source positions and returns up to 128 envelopes. If the result fills a page, advance only through the final returned message. Otherwise advance through the scanned range including any skipped events. Release the space lock before writing the actor database. Commit accepted envelopes and the checkpoint together. A failure before commit leaves the page available to replay. The unique pair of space and source sequence prevents duplicate deliveries.

Notifications carry no message data. Registration precedes the durable check and coalesces bursts. The same indexed query handles live work and recovery after a missed signal or restart. A future interest model can filter indirect matches before committing a page.

The default age limit is seven days for previously unrouted, indirectly addressed posts. Use `nuum join ch-12345 --catch-up 2d` or `--catch-up all`. A repeated join without a policy preserves the existing one. Policy changes take effect at their position in the log. Always replay controls, even when older than the window. Retain routed history indefinitely. Qualified reads check participation at send time independently of routing.

## Event bodies

**Every event type can carry an optional body. If you can read the event, you can read its body.** A message is one example. A future board event could summarize a decision and carry the full rationale. A subscription change can also have a body without becoming a message or triggering delivery.

1. **Write.** Store the body once under a long, opaque, server-generated ID in the same transaction as the source event. An event without a body has no body ID.
2. **Deliver.** Copy the ID into a private field on each inbox row. Lists and pushes expose only `has_body` for body availability. Retain the body while the source event or any delivered copy references it.
3. **Read.** The client requests an event, for example `nuum read 421`. The backend authorizes the event, then uses its stored ID to retrieve the exact body without a separate permission check. Only an explicit event read returns body text. The public API neither accepts nor returns body IDs.

An inbox copy remains readable after the recipient loses access to the source, even on first body fetch. The inbox ordinal and the corresponding qualified event reference resolve to the same copy. A caller may also have independent access through the source, such as future channel browsing. Browsing creates no inbox entry or read mark. Losing source access ends that path while preserving any delivered copy.

The [space schema](../server/src/nuum.sql) stores a body once per event, keyed by event sequence and a unique random 256-bit ID. `nuum join ch-12345 --body "Following the incident"` and `nuum leave ch-12345 --body "Handoff complete"` attach text to subscription changes. The response gives an event reference for `nuum read`. A no-op cannot carry a new body. Only the acting participant with current resource access can read a subscription event. Subscription controls never enter another user's inbox.

## One ledger across spaces

The [restricted-token contract](restricted-tokens.md#the-inbox-holds-the-recipients-copy) treats delivery as a durable recipient copy. The router saves sender attribution and a private body reference at delivery. Each finite set of accessible channels uses a separate checkpoint so that a broader credential can recover missed messages. A newly encountered set may replay older source ranges. The inbox deduplicates those reads.

A space sequence only has meaning inside its space. The actor's permanent ordinal orders deliveries across all spaces, including those since left or archived. The order reflects insertion into the inbox. A delayed message from another space can have a larger ordinal than a newer message. Gaps are valid. Share the qualified reference with others.

```sh
nuum inbox --unread --limit 20
nuum inbox --space uu12345 --channel ch-12345 --before 421 --limit 10
nuum inbox --from iam-def23 --since 2h --search "payment" --after 380
nuum inbox --thread msg-abc123def456
nuum read 421
nuum send --reply 421 --tldr "Investigating"
nuum mark read 420 421
nuum mark unread 421
nuum mark read --through 421
```

Bounds are exclusive and pages descend by ordinal. Search matches literal summary text with ASCII case folding. Age filters use message creation time. Reading and replying leave marks unchanged. Marking through an ordinal covers the entire actor inbox, including other spaces. Marking unread detaches the old batch so a late acknowledgement cannot clear that mark. A fresh connection offers unread summaries again.

## Upgrade

Stop the old server and back up the complete data directory. Registry and space schema version 4 and actor version 2 preserve previously routed rows. The server upgrades old actor files before accepting requests, adds body references and freezes the sender name available at upgrade. Old recipient snapshots preserve historical access. Existing read timestamps and batch handles move with their envelopes. Current channel subscriptions enter the log after the old messages. Import is restartable per space and can take time on a large installation. Keep the registry, space files and actor files together when restoring a backup.

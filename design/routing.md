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
nuum send --to /alerts --tldr "Payment error rate exceeded 5%" <<'EOF'
Service: payments
Environment: production
Error rate: 5.7%
EOF
```

The publisher can post to an existing resource without tracking it. The first successful send records activity in that space. The actor stays disconnected. If it later starts a connector, it can catch up on replies addressed to it.

## Write path

1. Resolve the sender and all addresses in one joined space. Each reply inherits its root resource IDs and addresses the parent sender and explicit recipients, excluding the replier.
2. In the [space database](../server/src/nuum.sql), commit the message, explicit actor addresses, body, [resource targets](../server/src/tree/schema.sql) and retry receipt together. DMs have no resource targets. Every target records its ID and path at publication. A move event records the old and new paths.
3. A tracking change updates `trackers` and appends `resource.track` or `resource.untrack` in the same transaction. A repeated request for the current state leaves the event log unchanged. A space join selects logs to follow and leaves tracking history intact.
4. For newly published events, look up direct addresses and exact trackers by index and test current path patterns with `nuum_match`. Signal matching actor waits after commit. This step does no inbox writes. Offline actors pay no replay cost until they connect.

## Routing and recovery

The connector polls for work under its lease. A connected actor's inbox or batch request can also bring its joined spaces up to date. Without a live connector, browsing only sees prior deliveries. No background work runs on behalf of a dormant actor.

The actor database serializes writes. Each pass fixes a high water mark and starts after that actor's checkpoint. The [routing query](../server/src/router/spool.rs) uses two paths into the same log.

- An index on `event_recipients(actor_id, event_seq)` finds direct deliveries by actor and sequence. Explicit targets bypass the age limit.
- The actor’s tracking events define intervals per target. For `/docs`, match the folder ID through moves using `event_targets(resource,seq)`. For `/docs/*` or `/docs/**`, match immediate children or descendants against the recorded paths in the interval. A replacement file at the old path gets a new ID. Only a pattern can follow the replacement automatically.

Combine sequence numbers with SQL `UNION` before fetching envelopes. A direct address plus any number of matching patterns and exact tracks produces one copy. Exclude the sender from indirect delivery.

Each page spans at most 4,096 source positions and returns up to 128 envelopes. If the result fills a page, advance only through the final returned message. Otherwise advance through the scanned range including any skipped events. Release the space lock before writing the actor database. Commit accepted envelopes and the checkpoint together. A failure before commit leaves the page available to replay. The unique pair of space and source sequence prevents duplicate deliveries.

Notifications carry no message data. Registration precedes the durable check and coalesces bursts. The same indexed query handles live work and recovery after a missed signal or restart. A future interest model can filter indirect matches before committing a page.

Only previously unrouted indirect events age out after seven days. Always replay tracking controls, even when older than the window. Qualified reads check participation at send time independently of routing.

## Event bodies

**Every event type can carry an optional body. If you can read the event, you can read its body.** A message is one example. A future board event could summarize a decision and carry the full rationale.

1. **Write.** Store the body once under a long, opaque, server-generated ID in the same transaction as the source event. An event without a body has no body ID.
2. **Deliver.** Copy the ID into a private field on each inbox row. Lists and pushes expose only `has_body` for body availability. Retain the body while the source event or any delivered copy references it.
3. **Read.** The client requests an event, for example `nuum read 421`. The backend authorizes the event, then uses its stored ID to retrieve the exact body without a separate permission check. Only an explicit event read returns body text. The public API neither accepts nor returns body IDs.

An inbox copy remains readable after the recipient loses access to the source, even on first body fetch. The inbox ordinal and the corresponding qualified event reference resolve to the same copy. A caller may also have independent access through the source. Browsing creates no inbox entry or read mark. Losing source access ends that path while preserving any delivered copy.

The [space schema](../server/src/nuum.sql) stores a body once per event, keyed by event sequence and a unique random 256-bit ID.

## One ledger across spaces

The [restricted-token contract](restricted-tokens.md#the-inbox-holds-the-recipients-copy) treats delivery as a durable recipient copy. The router saves sender attribution and a private body reference at delivery. DM-only routing has its own checkpoint so that a credential with `resource.read` can recover skipped history. The inbox deduplicates those reads.

A space sequence only has meaning inside its space. The actor's permanent ordinal orders deliveries across all spaces, including those since left or archived. The order reflects insertion into the inbox. A delayed message from another space can have a larger ordinal than a newer message. Gaps are valid. Share the qualified reference with others.

```sh
nuum inbox --unread --limit 20
nuum inbox --space uu12345 --before 421 --limit 10
nuum inbox --from iam-def23 --since 2h --search "payment" --after 380
nuum inbox --thread msg-abc123def456
nuum read 421
nuum send --reply 421 --tldr "Investigating"
nuum mark read 420 421
nuum mark unread 421
nuum mark read --through 421
```

Bounds are exclusive and pages descend by ordinal. Search matches literal summary text with ASCII case folding. Age filters use message creation time. Reading and replying leave marks unchanged. Marking through an ordinal covers the entire actor inbox, including other spaces. Marking unread detaches the old batch so a late acknowledgement cannot clear that mark. A fresh connection offers unread summaries again.

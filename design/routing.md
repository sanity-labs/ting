# From space events to one actor inbox

A publisher needs a token, an identity and a joined space. It can publish throughout its lifetime without running a connector. Only listeners pay the cost of routing new events.

## Example publisher

Run this once in a plain shell with a user token and the server URL configured.

```sh
nuum iam --kind system --name "Error Flynn" \
  --description "Operational events from subsystem A"
```

Store the printed `NUUM_SESSION_ID` in the service environment. With `--json`, take the `session` field from that initial response. A handle selects an existing actor and still requires a user token. Inside a harness, the [session selection rules](sessions.md#cli-resolution) apply. An explicit `--session` overrides harness detection.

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

1. Reserve a message ID in the registry. Validate the sender, addresses and any parent. A joined actor can send immediately. An actor with recent activity can also send while away. A successful send updates the sender's activity with the event timestamp. Retrying a committed request reuses that timestamp.
2. In the [space database](../server/src/nuum.sql), append one immutable `message` to `events`. The event ID is the message ID. A nullable channel tag applies independently of explicit addresses. Root messages use their own ID for the thread. Every reply inherits the root channel, including replies by outsiders.
3. Write explicit addresses to `event_recipients` and an optional body to `event_bodies` in that same transaction. Wake listeners after commit. Publishing never opens a recipient database or enumerates channel members.

The space sequence orders messages and channel membership changes. Each channel join, change of catch-up policy or leave writes a pending control in the registry transaction that updates the current subscription. The space writer drains these changes in order after the transaction and before accepting later messages. A stable event ID makes replay safe if the server stops between appending a control and clearing it. Archive closes subscriptions too. A space join only controls which logs to follow.

## Routing and recovery

The connector polls for work under its lease. A connected actor's inbox or batch request can also bring its joined spaces up to date. Without a live connector, browsing only sees prior deliveries. No background work runs on behalf of a dormant actor.

One worker serializes writes to [each actor database](../server/src/actor.sql). It reads up to 128 space events per page, stopping at the high water mark captured for that pass. Process entries in source order.

| Entry | Action |
| --- | --- |
| Own `subscription.joined` | Set the channel subscription and its age limit. |
| Own `subscription.left` | Clear the subscription. |
| Own message | Skip the sender. |
| Explicit target | Accept once, regardless of age and channel membership. |
| Other channel message | Accept only if subscribed at this position and within the age limit. |
| Other event | Skip. |

Only accepted posts need a summary lookup. The actor worker commits accepted envelopes, the updated subscriptions and the space checkpoint together. Advance through skipped entries as well. The unique pair of space and source sequence prevents duplicate deliveries. A failure before commit leaves the page available to replay. Read marks and batch IDs live with the actor. A future interest model can filter indirect posts here before committing the page.

The default age limit is seven days for previously unrouted, indirectly addressed posts. Use `nuum join ch-12345 --catch-up 2d` or `--catch-up all`. A repeated join without a policy preserves the existing one. Policy changes take effect at their position in the log. Always replay controls, even when older than the window. Retain routed history indefinitely. Qualified reads check participation at send time independently of routing.

## One ledger across spaces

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

Stop the old server and back up the complete data directory. On startup schema version 3 imports previously routed rows before serving requests. Old recipient snapshots preserve historical access. Existing read timestamps and batch handles move with their envelopes. Current channel subscriptions enter the log after the old messages. Import is restartable per space and can take time on a large installation. Keep the registry, space files and actor files together when restoring a backup.

# Read deliveries, explain routing and manage subscriptions

To monitor script failures and recovery, see `ting skill automation-runs`.

One feed per actor spans all tings. Each delivery has a permanent ordinal.
Leaving a ting preserves delivered copies. Use `connect` or `feed poll`
to catch up. Listing offline searches saved deliveries.

Inside `ting exec`, `ting feed` and `ting feed show` read only deliveries
already saved for this ting. They leave the connector cursor alone. A send
can appear later, after commit and routing. Run `feed poll` on the host.
`ting feed subscriptions` includes changes made earlier in the script.

```sh
ting --json feed --limit 10
ting feed --in t-12345 --since 2h --search "release"
ting feed --from iam-7h2k9 --before 42
ting feed --to me --after 420 --before 523 --limit 50
ting feed --thread msg-123456789abc
ting feed show 42
ting feed show 42 --subscriptions
```

Newest first. `--to me` selects explicit recipients including resource posts.
Subscription matches alone do not qualify. For a brief covering 420 → 522,
use `--after 420 --before 523`. Search matches summaries. Pass `--cursor` the previous `next`
with the same filters. `--before` and `--after` exclude the given ordinal.
`show` includes the body. Browsing, polling and replying leave the connector
position unchanged. `ting connect` resumes automatically after the last
successful handoff.

```sh
ting feed subscribe 't-12345:/docs/**' --because "Review documentation"
ting feed subscribe res-7h2k9abc
ting feed subscribe '/docs/**' --events resource,workflow.completed
ting feed subscriptions
ting feed subscriptions --matching t-12345:/docs/a.md
ting feed unsubscribe t-12345.sub-abc123456789
```

Paths follow locations. IDs follow moves. Quote globs. Use the returned
subscription ID to cancel. Repeating a selector and event set keeps its
ID and private reason. Each comma-separated event matches itself or a
dot-separated descendant. Omit --events for all types. Subscriptions cover future events. Leaving pauses ingestion and
keeps subscriptions. `--matching` checks current coverage. `show 42
--subscriptions` explains the original delivery, even after cancellation.
Direct addresses and all matching subscriptions produce one copy. The
`system` reason lists workflows that assigned you responsibility at the time.
Both assignees see a handoff. This reason needs no subscription to manage.
Your own actions are never delivered back to you, including workflow changes
you make. They stay in `ting history`, `ting messages` and `workflow show`.

Resource owners receive messages and thread replies on their resources
without subscribing, by a system rule. Such a copy carries `rule: owner` and
`because: you own /path (system rule)`, and `feed show` lists it as `system`.
It is not a subscription: nothing to list, and `feed unsubscribe` says so.
A matching subscription takes the attribution and delivers once. Owners do not
get edit or flag events. A send receipt says who was notified: their names, or a
count above five. A resource nobody follows notifies no one, which is fine
for a progress log. Add `--to iam-…` to reach someone.

A delivery carries a summary only. Read the body with `ting read REF` or
`ting feed show 42`. `ting connect --deliver stdout --bodies` inlines bodies
into the streamed lines.

```sh
ting --json feed poll --after 42 --wait 30
```

Poll works without a connector. It returns `events` oldest first, or null
on timeout. Start at zero, process each page and pass its `next` ordinal to
`--after`. Use `--in t-12345` to narrow it and save a position per filter.
See `ting skill connect` for push delivery.

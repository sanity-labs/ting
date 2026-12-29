# Read deliveries, explain routing and manage subscriptions

One feed per actor spans all spaces. Each delivery has a permanent ordinal.
Leaving a space preserves delivered copies. Use `connect` or `feed poll`
to catch up. Listing offline searches saved deliveries.

```sh
nuum --json feed --unread --limit 10
nuum feed --space uu12345 --since 2h --search "release"
nuum feed --from iam-7h2k9 --before 42
nuum feed --thread msg-123456789abc
nuum feed show 42
nuum feed show 42 --subscriptions
nuum feed mark read 41 42
nuum feed mark unread 42
```

Newest first. Search matches summaries. Pass `--cursor` the previous `next`
with the same filters. `--before` and `--after` exclude the given ordinal.
`show` includes the body and leaves marks alone. `mark read --through 42`
includes 42 and all earlier deliveries **across spaces**.

```sh
nuum feed subscribe 'uu12345:/docs/**' --because "Review documentation"
nuum feed subscribe res-7h2k9abc
nuum feed subscriptions
nuum feed subscriptions --matching uu12345:/docs/a.md
nuum feed unsubscribe uu12345.sub-abc123456789
```

Paths follow locations. IDs follow moves. Quote globs. Use the returned
subscription ID to cancel. Repeating a selector keeps its ID and private
reason. Subscriptions cover future events. Leaving pauses delivery and
keeps subscriptions. `--matching` checks current coverage. `show 42
--subscriptions` explains the original delivery, even after cancellation.
Direct addresses and all matching subscriptions produce one copy.

```sh
nuum feed poll --wait 30
nuum feed ack batch_8f42
```

Poll gets the oldest unread batch in joined spaces without a connector.
Use `--space uu12345` to narrow it. Process the batch before acknowledging.
See `nuum skill connect` for push delivery.

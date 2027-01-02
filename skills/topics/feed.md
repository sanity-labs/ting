# Subscribe to events and diagnose missing deliveries

Check `ting status`, then compare the published message with your routed copy. Use the same actor throughout. Each actor has one feed across tings. Feed ordinals are local to that actor.

```sh
ting messages --in t-12345 --to /docs/a.md
ting feed subscriptions --matching t-12345:/docs/a.md
ting feed --in t-12345 --since 2h --search "release"
ting feed show 42 --subscriptions
```

## Explain who got a post

- Check the sender's receipt for notified names or a count above five. A resource post can notify nobody. Add `--to iam-…` for explicit delivery. Your own actions never return to your feed.
- `--matching` shows current subscriptions. `show 42 --subscriptions` explains the original delivery even after cancellation. Direct addresses and overlapping matches yield one copy.
- System rules cover assigned work, including both sides of a handoff. Resource owners get messages and thread replies, not edits or flags by ownership alone. Look for `rule: owner`. A matching subscription takes attribution. System rules have no unsubscribe ID.

## Follow future events

```sh
ting feed subscribe 't-12345:/docs/**' --because "Review documentation"
ting feed subscribe res-7h2k9abc
ting feed subscribe '/docs/**' --events resource,workflow.completed
ting feed subscriptions
ting feed unsubscribe t-12345.sub-abc123456789
```

Paths track locations. IDs follow moves. Quote globs. Each event filter includes dot-separated descendants. Omit `--events` for all. Monitor a script with `--events automation.failed,automation.recovered`. Repeating a selector and filter preserves its ID and private reason. Leaving pauses ingestion and keeps subscriptions and saved copies.

## Catch up without moving the connector

```sh
ting --json feed --limit 10
ting feed --from iam-7h2k9 --before 42
ting feed --to me --after 420 --before 523 --limit 50
ting feed --thread msg-123456789abc
ting feed show 42
ting --json feed poll --after 42 --wait 30
```

Listings search saved summaries newest first. Use `show` for bodies. Bounds are exclusive. Pass `next` as `--cursor` with unchanged filters. `--to me` selects explicit addresses, including those on resource posts.

For polling start at zero. Process `events` oldest first and save `next` per filter for the next `--after`. Null means timeout. Run poll on the host. Inside `ting exec`, feed reads see saved copies for this ting and subscription listings include staged changes. New sends arrive after commit and routing.

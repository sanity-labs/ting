# Delegate a narrow role to a worker

Use a regular token. Start with a fresh identity if the worker must have no
history. An identity grant includes its existing feed and bodies.

```sh
ting --identity app:reviewer join t-12345 --name Bea
ting --identity app:reviewer feed subscribe t-12345:/checks
ting restricted --identity app:reviewer --ting subscribed --action resource.read --users iam-7h2k9 --action message.send --expires 24h -- claude
```

A fixed `--ting` accepts a slug or ID. Slugs resolve to permanent IDs when issuing the token.

The worker runs `ting connect` to resume the joins you manage. This grant
allows reading the entire joined tree and posting to its resources. Repeat
`--users` for each IAM the worker may address directly. The child gets a replacement `TING_TOKEN`. Isolate other
credentials separately. Omit the child command to print the secret once.

```sh
ting restricted --manifest '{"identity":"app:reviewer","tings":["t-12345"],"users":["iam-7h2k9"],"actions":["message.send"]}'
ting restricted --manifest - < role.json
```

Omitted permissions grant nothing. Quote `'*'` to allow all in one field.
`--identity '*'` allows selecting any open identity. Profile locks must match
stored values. Catalog management, subscription management and content access
are separate grants. Only regular tokens can issue restricted tokens.

Resource commands require a joined identity, ting visibility and
`resource.read`. This also grants ledger access, including direct messages
from visible senders. Add `resource.write` to edit text or metadata, `message.send`
to publish and `--manage-subscriptions` to change subscriptions. A script's
`--read-only` flag further forbids every persistent action.

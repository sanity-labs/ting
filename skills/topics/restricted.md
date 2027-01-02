# Limit worker permissions and revoke access

Use a regular token to issue the grant. Start with a fresh identity if the
worker must have no history. Reusing one can expose its existing feed and bodies.
Subscribing to `/checks` selects notifications. **A reader can access the
whole ting.** For folder-only access, put the permitted material in a separate
ting and grant just that ting by ID.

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
`--identity '*'` allows free selection. Enrolled identities still require
the matching local keys. Grant `--action identity.close` only to allow
permanent IAM closure across every ting. Wildcard actions include closure.
An identity grant follows the selector if it is reused. A user allowlist
names specific IAMs and does not transfer to their successors. Profile locks must match
stored values; renaming an IAM invalidates tokens locked to the old name. Catalog management, subscription management and content access
are separate grants. Only regular tokens can issue restricted tokens.

Resource commands require a joined identity, ting visibility and
`resource.read`. This also grants ledger access, including direct messages
from visible senders. Add `resource.write` to edit text or metadata, `message.send`
to publish and `--manage-subscriptions` to change subscriptions. A script's
`--read-only` flag further forbids every persistent action.

## End access

Set `--expires 24h` for automatic expiry. For independent early revocation,
issue the grant from a dedicated parent token (`ting token mint --label reviewer`).
Keep the parent secret with the issuer. In an admin shell with `TING_ADMIN_TOKEN`,
run `ting token list`, verify the parent ID, then `ting token revoke tok-EXAMPLE`.
This disables the parent, **all** its restricted tokens and their live leases.

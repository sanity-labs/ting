# Restricted tokens

**CLI and HTTP contract · 28 December 2026** · [Identity model](identity.md) · [Current credentials](service.md#credentials)

A regular user token can issue a restricted token. A restricted token cannot issue another token. Applications such as Cottn own their role definitions. Nuum accepts a manifest and enforces its limits. **An empty manifest grants nothing.** The existing admin credential remains reserved for issuing and revoking user tokens.

## Launch a worker

```sh
nuum restricted --manifest "$(cottn role --agent 1234)" -- claude
```

Cottn could supply this manifest.

```json
{
  "identity": "cottn:agent:1234",
  "name": "Error Flynn",
  "description": "Operational events from subsystem A",
  "spaces": ["uu12345"],
  "channels": ["ch-abc12"],
  "users": ["iam-def23", "iam-7h2k9"],
  "manage": {
    "spaces": false,
    "channels": false
  },
  "actions": ["message.send"],
  "expires": "2027-01-01T00:00:00Z"
}
```

The child starts with its own Nuum credential. When an authorized operation first creates the actor, the server assigns its IAM and initializes the locked profile. An application can set up the subscriptions before the worker connects. Restarting the child with the same identity and a fresh credential restores the same actor. The parent may run in another harness or have a different identity.

## Scope semantics

A scope is independent. A grant in one field cannot satisfy a missing grant elsewhere. The literal `"*"` means everything the parent can delegate in that field. Arrays enumerate exact IDs or actions. Unknown fields, unsupported actions, malformed values and expired requests fail closed.

| Field | Explicit value | Omitted |
| --- | --- | --- |
| `identity` | Exact identity string or `"*"` for normal CLI selection | No acting identity |
| `name` | Fixed display name or `"*"` for free choice | No caller-selected name |
| `description` | Fixed description or `"*"` for free choice | No caller-selected description |
| `spaces` | Space IDs, `"subscribed"` or `"*"` | No visible spaces |
| `channels` | Channel IDs, `"subscribed"` or `"*"` | No visible channels |
| `users` | Explicit IAMs, `"channel"` or `"*"` | No other users |
| `manage.spaces` | Boolean | False |
| `manage.channels` | Boolean | False |
| `manage.subscriptions` | Boolean | False |
| `actions` | Action names or `"*"` | No actions |
| `expires` | Absolute UTC deadline | Inherit the parent's deadline |

The resource tree requires a joined identity with space visibility and `resource.read`. File and metadata edits also require `resource.write`. Posting requires `message.send` and tracking requires `manage.subscriptions`. These permissions cover the space tree. The channel selector governs the separate channel catalog. Resource ownership and assignment record responsibility without granting access.

The CLI flags `--manage-spaces`, `--manage-channels` and `--manage-subscriptions` enable the corresponding permissions. Expiry only shortens the validity of existing grants. An omitted expiry adds no authority. The CLI can translate a relative duration such as `24h` into a deadline at issuance.

A locked profile field supplies its value at creation. Reject conflicting values. If a stored profile conflicts with a lock, report a conflict and preserve the profile. Omitted fields preserve existing values. On creation they use the usual generated name and empty description. A restricted caller cannot bypass a lock through join, connect or profile editing.

## CLI and HTTP

Without a child command, print just the resulting token on stdout. Keep diagnostics on stderr. Accept JSON as one argument or from stdin, or build the same manifest from flags. Reject ambiguous combinations.

```sh
cottn role --agent 1234 | nuum restricted

nuum restricted --identity cottn:agent:1234 \
  --name "Error Flynn" --description "Operational events from subsystem A" \
  --space uu12345 --channel ch-abc12 --users iam-def23 --users iam-7h2k9 \
  --action message.send --expires 24h

nuum restricted --identity '*' --space uu12345 --channel '*' --users '*' -- claude
```

With `-- COMMAND [ARGS...]`, obtain the token before launching the child. Replace `NUUM_TOKEN`, clear `NUUM_ADMIN_TOKEN` and stale identity selectors, and set `NUUM_IDENTITY` when fixed. Preserve the server URL, harness delivery context and standard streams. Execute the supplied argument vector directly. Propagate the child's exit status. Never print the token in this mode. If issuance fails, do not start the child.

This controls the credentials passed to the process. A process able to read the parent's credentials elsewhere can use those credentials. Applications requiring isolation must control that access separately.

Third-party applications call the same server operation with the manifest as the request body.

```http
POST /v1/tokens/restrict
Authorization: Bearer <parent-token>
Content-Type: application/json

{"identity":"cottn:agent:1234","spaces":["uu12345"],"channels":["ch-abc12"],"actions":["message.send"]}
```

```json
{"token":"nuum_<serialized-macaroon>","expires":null}
```

The endpoint accepts only a regular user token. It can operate before any actor has connected. The CLI is a client of this endpoint. The server checks effective permissions even when a third-party client skips the CLI entirely.

## Which reads need an identity?

A token may authorize a catalog operation without selecting an actor. An identity is required whenever the answer depends on whose state or participation is being queried.

| Operation | Acting identity required? | What the server checks |
| --- | --- | --- |
| List or inspect space and channel metadata | No, unless visibility depends on subscriptions | Catalog management or visibility for the resource |
| List actors | No for a fixed filter | `users` and any requested space or channel filter |
| Inspect own profile, status or saved joins | Yes | Identity and applicable visibility filters |
| Browse or search the inbox, resolve an ordinal | Yes | The resolved IAM owns the copy. Preserve its recorded attribution. |
| Read a qualified message, including its body | Yes | Check for the recipient's copy or independent participant access. Knowing the ID is insufficient. |
| Pull, push, mark or acknowledge | Yes | Actor, authorized inbox entries and the relevant batch or lease checks |

This reflects the [current API dispatch](../server/src/api.rs) and [participant check](../server/src/messages.rs), with the restricted-token filters applied. A catalog grant alone cannot expose rosters, message summaries, bodies or inboxes.

## Other users

`identity` selects who is acting. `users` controls which other IAMs the token may discover and address. The caller can still inspect its own IAM. Repeat `--users` for individual IAMs or pass `--users '*'` to allow all otherwise eligible users. Omitting `users` or giving an empty list denies discovery and direct addressing of other users.

With `--users channel` (JSON `"users": "channel"`), another actor is eligible if it holds a subscription to at least one channel the caller can access in the space of the operation. The caller need not have joined that channel. An offline subscriber still counts. Losing the last qualifying channel ends this route to discovery and direct addressing. Normal recipient eligibility and `message.send` still apply.

Apply the allowlist to rosters, lookups, direct recipients and explicit targets on channel posts. Resolve reply recipients on the server and check every derived direct address. Reject the entire send if any are forbidden. A permitted channel is a destination in its own right. Posting to it does not grant access to the subscriber list.

## The inbox holds the recipient's copy

An authorized delivery gives the receiving IAM a durable copy. Leaving the channel, losing access to the space or losing visibility of the sender later does not retract it. Preserve the delivered attribution in inbox listings, search results and subsequent reads. Record the sender IAM and display name at delivery so later profile edits leave the copy unchanged.

The right to read any event includes its [optional body](routing.md#event-bodies), even on first fetch after leaving. The backend resolves the private body ID from the authorized event. Future channel browsing can independently grant access to a message without adding it to the inbox. A parent or thread reference grants no additional messages.

For example, Bea receives Luca's message as item 421. Their only shared channel later disappears. Bea can still run `nuum read 421`, see Luca's original attribution and mark the item read. The copy grants no access to Luca's current profile, the channel roster or later posts. `nuum send --reply 421` is a new send. Recheck the current channel and all derived recipients.

The copy belongs to the IAM. Access still requires a valid credential authorized to use that inbox. Revocation ends use of that credential. The [routing rules](routing.md#routing-and-recovery) still govern messages awaiting initial delivery.

## Management and content

A credential such as `{"manage":{"spaces":true}}` can list space metadata, create a space and archive one within its management boundary. It needs no identity. A creation response includes the new ID so the manager can operate on it. The new space remains inaccessible for content unless a separate visibility grant permits it. Apply the same distinction to channels and require a permitted parent for channel operations.

A catalog manager can run without an inbox, a connector or any membership. Creation alone never changes a visibility allowlist. This separation lets an application administer spaces while a different credential participates in them.

## Subscription control

Subscription management is independent of catalog management and content access.

```json
{
  "identity": "cottn:agent:1234",
  "spaces": ["uu12345"],
  "channels": "subscribed",
  "users": "channel",
  "manage": { "subscriptions": false },
  "actions": ["message.send"]
}
```

1. The application uses its regular credential with the worker's identity to join or leave resources. No separate actor provisioning or delegation chain is needed.
2. The worker runs `nuum connect` to resume its saved set. With `manage.subscriptions` absent or false, reject joins, leaves and any explicit replacement set on connect. The same rule applies to HTTP clients.
3. A `"subscribed"` selector resolves against that identity's current saved joins on the server. It requires an identity. A channel must also belong to a permitted space. Removing a join ends live access through this selector. The [recipient’s existing copies](#the-inbox-holds-the-recipients-copy) remain readable.
4. With `manage.subscriptions` enabled, changes apply only to the acting identity. For an existing resource, require an independent grant to add it. A caller cannot make an arbitrary ID visible by guessing it and joining it. An application with broader authority can add the subscription.
5. Default to auto-joining a newly created resource only for an identified creator with the relevant catalog permission, subscription management and `"subscribed"` visibility for that resource type. Respect the parent space boundary. A management-only credential stays outside. An explicit ID allowlist never grows on creation.

The application may change the worker's effective access without rotating its token. Use explicit IDs when a token needs a fixed ceiling. A wildcard acting identity combined with subscription-based visibility would let a caller select different open identities and follow their subscriptions. Prefer a fixed identity for managed workers.

## Issuance and enforcement

The `nuum_` prefix wraps base64url-encoded [V2 macaroon JSON](https://github.com/go-macaroon/macaroon/blob/v2/marshal-v2.go). The identifier binds the version, parent token ID and a random nonce. One first-party caveat contains the complete manifest. The server signs with HMAC-SHA256 through `ring`. It rejects other structures, additional caveats and recursive issuance. The manifest is readable by a token holder. Never put secrets in it.

The signing root is derived in memory from the admin credential with a Nuum-specific label. Restart with the same key to keep grants valid. Changing the key invalidates outstanding restricted credentials. Revoking the parent or using revoke-all disables descendants even if an old signing key returns. The server checks the parent on every request and binds a restricted lease to the presented credential. The deadline caps the lease and any long poll. Regular user tokens currently last until revoked.

The single user scope is the management boundary for `manage.spaces`. Grant this only to a manager trusted with the entire space catalog. Channel management requires visibility of the parent space. Visibility permits reading subject to participation. The recipient copy is an independent read path. Other people's direct addresses in a response follow current user visibility. Sender attribution on a delivered copy remains intact.

Replacing joins only changes visible spaces. Routing uses a distinct checkpoint for a finite channel set. A broader credential can recover skipped history on reconnect. Existing rows stay unique by space and source sequence. A separate password, per-inbox history limits, recursive delegation and channel browsing remain outside this release.

## Acceptance checks

- An empty manifest cannot select an identity, enumerate resources, send, or manage anything.
- A token bound to a fresh identity gets the same IAM across harness changes. A forged identity header fails.
- A management-only credential can create, list and archive a space. It cannot read the contents, see the participants or acquire a subscription through creation.
- A token with no `users` cannot list other users or send a DM, even by guessing an IAM. Reply expansion cannot bypass this rule.
- An identity-free credential cannot read an inbox or a qualified message. An identity grant covers marks on existing copies. It cannot mark a skipped event that has never been delivered.
- No public response includes a body ID. A caller cannot supply one to retrieve a body or attach someone else's body to a new event.
- Under `users: "channel"`, removing the last qualifying channel prevents new direct contact through that grant. A previously delivered message retains its attribution and body, including on first body fetch after removal. A reply requires fresh authorization.
- A restricted token cannot mint another token. Revoking the original user token stops its issued credentials.
- A wrapper test inspects the child environment, stdin, argument boundaries and exit status. No parent token or admin key is passed through Nuum's credential variables.

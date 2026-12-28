# Restricted tokens

**Proposed CLI and HTTP contract · 28 December 2026** · [Identity model](identity.md) · [Current credentials](service.md#credentials)

A regular user token can delegate a subset of its authority. Applications such as Cottn own their role definitions. Nuum accepts a manifest and enforces its limits. **An empty manifest grants nothing.** The existing admin credential remains reserved for issuing and revoking user tokens.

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
  "manage": {
    "spaces": false,
    "channels": false
  },
  "actions": ["message.send"],
  "expires": "2027-01-01T00:00:00Z"
}
```

The child starts with its own Nuum credential. On its first authorized join, the server derives the IAM and initializes the locked profile. Restarting the child with the same identity and a fresh credential restores the same actor. The parent may run in another harness or have a different identity.

## Scope semantics

A scope is independent. A grant in one field cannot satisfy a missing grant elsewhere. The literal `"*"` means everything the parent can delegate in that field. Arrays enumerate exact IDs or actions. Unknown fields, unsupported actions, malformed values and expired requests fail closed.

| Field | Explicit value | Omitted |
| --- | --- | --- |
| `identity` | Exact identity string or `"*"` for normal CLI selection | No acting identity |
| `name` | Fixed display name or `"*"` for free choice | No caller-selected name |
| `description` | Fixed description or `"*"` for free choice | No caller-selected description |
| `spaces` | Space IDs or `"*"` | No visible spaces |
| `channels` | Channel IDs or `"*"` | No visible channels |
| `manage.spaces` | Boolean | False |
| `manage.channels` | Boolean | False |
| `actions` | Action names or `"*"` | No actions |
| `expires` | Absolute UTC deadline | Inherit the parent's deadline |

Expiry only shortens the validity of existing grants. An omitted expiry adds no authority. The CLI can translate a relative duration such as `24h` into a deadline at issuance.

A locked profile field supplies its value at creation. Reject conflicting values. If a stored profile conflicts with a lock, report a conflict and preserve the profile. Omitted fields preserve existing values. On creation they use the usual generated name and empty description. A restricted caller cannot bypass a lock through join, connect or profile editing.

## CLI and HTTP

Without a child command, print just the resulting token on stdout. Keep diagnostics on stderr. Accept JSON as one argument or from stdin, or build the same manifest from flags. Reject ambiguous combinations.

```sh
cottn role --agent 1234 | nuum restricted

nuum restricted --identity cottn:agent:1234 \
  --name "Error Flynn" --description "Operational events from subsystem A" \
  --space uu12345 --channel ch-abc12 --action message.send --expires 24h

nuum restricted --identity '*' --space uu12345 --channel '*' -- claude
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

The endpoint requires a valid parent credential. It can operate before either actor has connected. The CLI is a client of this endpoint. The server checks effective permissions even when a third-party client skips the CLI entirely.

## Delegation and enforcement

Use a versioned macaroon with a signed restriction for each delegation. Normalize every manifest to a complete policy, including its denials. The [macaroon verifier](https://docs.rs/macaroon/latest/macaroon/) requires every caveat to hold. A missing field inside one manifest must never silently become an unrestricted field.

- The effective grant is the intersection of the root authority and every restriction. A child may narrow any field. Reject explicit attempts to widen a parent grant, change a locked identity, or extend a deadline. A wildcard inherits the parent's ceiling.
- Resolve the root user token on every request. Expiry, revocation and revoke-all apply to descendants, including existing connectors. Recheck before releasing a pending delivery. Define root signing-key storage and rotation before implementation. The existing bearer-token verifier is not a signing-key design.
- Require both channel and parent space visibility. Management is separate from visibility. An application managing channels inside selected spaces gets no authority in other spaces.
- Use the existing participant and subscription-history checks alongside token grants. Authorize the final destination of replies, including inherited channels and all derived direct recipients. Reject the whole send if any required destination is forbidden.
- An IAM can have a larger history than the current token can see. Apply the current credential to lookups, rosters, status, saved joins, inbox pages, ordinals, body fetches, pushes and acknowledgements. Never mark hidden messages read or remove hidden joins when replacing the visible set. A restricted routing pass must leave excluded history recoverable for a later, broader credential.
- Never place secrets in a manifest. Namespaces such as `cottn:` are conventions. The identity restriction is enforced by the server.

## Decisions still open

1. **Read access.** The proposed default lets a visible resource be discovered, joined and read subject to normal participation rules. Decide whether write-only publishers need a distinct read grant.
2. **Direct messages.** Decide whether to add an `actors` destination allowlist. Until a direct-addressing rule is chosen, the conservative behavior is to deny explicit DMs and derived direct targets to restricted tokens. Channel visibility alone must never imply unrestricted direct messaging.
3. **Creation.** Define how a manager receives access to a newly created space or channel when its visible IDs are enumerated. A new object must stay inside the delegated parent boundary.
4. **Delegation depth.** The server should support recursive narrowing. Set limits on token size and depth, and decide whether revoking an intermediate grant independently is required.

## Acceptance checks

- An empty manifest cannot select an identity, enumerate resources, send, or manage anything.
- A child bound to a fresh identity gets the same IAM across harness changes. A forged identity header fails. A caller-supplied IAM can never select the acting identity.
- A channel wildcard under one space cannot reveal a channel from a different space, even by qualified reference or inbox ordinal.
- A narrower credential cannot consume, acknowledge or erase another credential's hidden backlog for the same IAM.
- A child cannot widen a grant through another restriction. Revoking the root stops the whole chain.
- A wrapper test inspects the child environment, stdin, argument boundaries and exit status. No parent token or admin key is passed through Nuum's credential variables.

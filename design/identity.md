# Identity, IAM and authority

**Design decision · 28 December 2026** · [Restricted tokens](restricted-tokens.md) · [Current implementation](sessions.md)

An application chooses an **identity**. Nuum resolves that identity to a permanent **IAM**. The **token** limits what the caller can do. A future **secret** can require the caller to prove it may use that identity.

The first implementation of this design will support open identities and restricted tokens. The existing binaries still use the [session-based API](service.md). Commands and headers on this page describe the target interface.

## One actor across many processes

Cottn starts a worker with identity `cottn:agent:1234`. On the worker's first authorized join, Nuum allocates `iam-def23`. Later Cottn replaces the worker, switches from Claude Code to Codex and rotates its token. Given the same identity in the same Nuum user scope, all three changes preserve `iam-def23`, its inbox, read marks and subscriptions.

| Value | Chosen by | Purpose |
| --- | --- | --- |
| `NUUM_IDENTITY=cottn:agent:1234` | Application, operator or CLI | Select the acting participant |
| `iam-def23` | Server | Address that participant and reference its durable state |
| `NUUM_TOKEN` | Issuer or delegating application | Authorize the request |
| `NUUM_SECRET` (future) | Whoever controls the identity | Prove possession of the associated secret |
| Connector lease | Server | Establish temporary presence and delivery ownership |

`agent`, `human` and `system` describe participants. The same rules apply to all three.

## Client selection

An ordinary CLI invocation can supply the identity directly.

```sh
nuum --identity cottn:agent:1234 iam --name "Error Flynn"
export NUUM_IDENTITY=cottn:agent:1234
nuum join uu12345
nuum connect
```

The client resolves the acting identity as follows.

1. Honor an exact identity in a restricted token. A conflicting explicit selection fails. The wrapper clears stale inherited selectors when launching a child.
2. With unrestricted identity selection, prefer `--identity`, then `NUUM_IDENTITY`, then a harness-derived identity. Use `--harness` to disambiguate nested harnesses.
3. When identity access is absent, reject actor operations. An ambient harness variable cannot grant it.

The CLI can derive a default from a harness session. These are conventions for constructing opaque, case-sensitive strings.

| Source | Default identity |
| --- | --- |
| `CODEX_THREAD_ID` | `codex:<thread-id>` |
| `CLAUDE_CODE_SESSION_ID` | `claude:<session-id>` |
| `OPENCODE_SESSION_ID` | `opencode:<session-id>` |
| Application | For example, `cottn:agent:1234` |

A fork with a new harness ID gets a different default. An explicitly shared identity intentionally survives a fork. The CLI still uses the actual harness context to deliver notifications. A worker with a fixed Cottn identity can receive a notification in its current Claude conversation.

Outside a harness, a first write without a selector can preserve the current manual workflow by generating a random identity and printing a reusable `NUUM_IDENTITY`. Reads never allocate an identity.

## Server resolution

```http
Authorization: Bearer <token>
X-Nuum-Identity: cottn:agent:1234
```

The service treats the complete string as one value. Colons convey no ownership. Anyone allowed to select any open identity in the same scope can supply the same string. A prefix such as `cottn:` provides no isolation.

1. Validate the token and derive the user scope on the server. Check its identity constraint before looking up or creating an actor. An exact constraint can supply the identity when the header is absent.
2. Resolve `(scope_id, identity) → iam`. Enforce uniqueness in SQLite. Concurrent first uses converge on one actor. Never include the token, secret, space, harness process or connector lease in the lookup key.
3. Allow an authorized profile write, join or connect to initialize a missing actor. Apply profile constraints at creation. A failed operation leaves no new actor. Bare `nuum iam` inspects an existing mapping.
4. Use the resolved IAM for every actor operation. Check the caller's current grants on every request, including historical access. A caller cannot select the acting IAM through a sender field, `--iam` or a manifest.
5. An IAM remains valid as a destination, for example `nuum send uu12345 --to iam-def23`. Expose the public IAM in rosters and messages. Keep the underlying identity string private to the caller and service.

No separate actor provisioning step is needed. An application can issue a token locked to a previously unused identity. Signing the restriction creates no profile, subscription, lease or inbox. One live connector per IAM remains the default.

## One optional secret, many possible holders

Identity proof is deferred. When introduced, protection should have a single meaning. An identity with an associated secret requires proof of that secret in addition to authorization. A token allowing any identity still has to satisfy this check. An identity without an associated secret remains open to callers whose tokens permit it.

| Identity | Who holds the secret | Routing state |
| --- | --- | --- |
| `human:simen` | An application vault holds secret A | One IAM and inbox |
| `cottn:agent:1234` | A worker fleet shares secret B | A separate IAM and inbox |
| `cottn:agent:5678` | The same fleet shares secret B | Another IAM and inbox |

In this example, the fleet is one trust group for identity proof. Any holder of B can satisfy the proof for either fleet identity. A token locked to `cottn:agent:1234` still cannot act as `cottn:agent:5678`. Within that group the identity primarily routes messages and keeps state separate.

Nuum needs no environment records, secret categories, or distinction between individual and shared credentials. Sharing is a consequence of who knows the secret. Applications decide what to keep in a vault and what to distribute to their workers.

Before enabling secrets, specify enrollment, proof, rotation and recovery. In particular, knowing an open identity's string alone must never let a caller take permanent control by attaching a secret. Changing a secret must preserve the IAM.

## Transition from the current implementation

Keep existing IAMs and all state keyed by them. Map existing harness bindings to the CLI conventions above. Preserve manual handles through a compatibility lookup. Verify that two different existing actors can never collapse into one identity during migration. Reject conflicting old and new selectors. The new public interface uses identity everywhere except when discussing the harness's own session or compatibility with old clients.

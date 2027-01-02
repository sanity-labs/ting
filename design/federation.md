# Link a ting to another installation

A ting has one home. An IAM has one home. They need not be the same `tingd`.
A link adds an entry to the IAM home's catalog, not a second copy of the
resource tree. The [service boundary](service-boundary.md) is the same for a
local ting and a linked ting. Only the latter needs a network and a peer proof.
There is still one server executable, one client configuration and one connector
per active IAM. [OpenSSH transport](ssh-federation.md) is an alternative to
HTTPS for reaching the same peer endpoint.

## Share a ting

On the installation that owns the ting (the **origin**):

```sh
ting invite engineering
```

Give the other operator the origin URL and the opaque, single-use invitation
through a private channel. On their installation (the **home** of the joining
IAM):

```sh
ting link https://ting.example.org --invite "$invite" --as acme
ting join acme
ting exec --in acme 'ls /'
ting list actors --in acme
ting feed poll
```

Omit `--as` to keep the offered slug. A ting without a slug is addressable by
ID. No `--remote`, per-agent login or per-agent invitation. The URL is for the
home daemon to reach, not the CLI. Prefer `--invite -` and stdin where command
arguments are visible to other users. Invitations are bearer secrets. Never
include one in a URL, log, error, catalog response or link listing.

A link does not join an IAM. In particular, installing a link must not run the
local creation trigger that enrolls everyone with a saved join-all preference.
Do not silently export identities during first-enrollment onboarding to a local
`main`. A join conveys the public actor profile to the origin. Joining a linked
ting uses the same identity and effective grants as joining a local one.

The origin's `t-xxxxx` is also the home catalog ID. Preserve absolute message,
resource and workflow references. Reserve aliases under the existing permanent
slug rules. A renamed origin slug does not move a local alias. On collision
ask for another `--as`; never silently suffix a name. Reject a canonical ID
already owned by a different ting, even if its link has gone away. A saved
copy must never resolve against a new publisher. No self-links or links to
links.

The link management calls use the normal client API and credential:

| Command | Request under `/v1/` | Result |
| --- | --- | --- |
| `invite TING` | `POST tings/TING/invitations` | `invite` (printed once), `expires_ms` |
| `link URL --invite SECRET [--as SLUG]` | `POST links` with `url`, `invite`, optional `slug` | Catalog entry with `id`, `slug`, `link` |
| `links --in TING` | `GET tings/TING/links` | `items` with link `id`, `peer`, `revoked_ms` |
| `revoke-link LINK_ID` | `DELETE links/LINK_ID` | `id`, `revoked_ms` |
| `unlink TING` | `DELETE tings/TING/link` | `id` of the unlinked ting |

## One trust decision

**Inviting an installation lets it vouch for its own actors in this ting.**
There is no second approval list. A compromised home can act as its actors or
introduce new ones in the shared ting. It cannot take over an existing IAM,
exercise installation administration, or use that link for another ting.
This is delegation, not an end-to-end signature from the IAM to the origin.

* Each installation keeps a stable Ed25519 signing identity in its private
  data directory, independent of any one link. Back it up with the registry.
  Do not run two installations as the same identity. Local operations need
  neither peer signing nor a peer listener on another port.
* The origin stores a verifier of a random, expiring invitation secret against
  the **ID**, not the slug. Redemption proves possession of the home's key.
  Atomically bind the invitation to that home and create a revocable link for
  this one ting. A retry after a lost response or alias conflict may recover
  the same result for the same proven home, never mint another link or change
  the binding. Revocation must not be undone by a retry.
* Pin the origin identity, canonical ID, endpoint and link ID at home. Verify
  TLS certificates or SSH host keys; allow cleartext only on loopback. Do
  not follow redirects, accept URL passwords or forward local HTTP headers.
  A link ID identifies a grant; knowing the ID is not proof of possession.
* Establishing trust is different from exercising it. Only unrestricted user
  credentials can delegate the installation's authority by issuing or accepting
  an invitation. A [restricted token](restricted-tokens.md) must not be able to
  turn a narrow read grant into a full-strength link. The admin key remains
  exclusively for credential administration.

## One operation across the boundary

For example, `ting exec --in acme 'cat /notes'` follows this path:

1. Home verifies the ordinary [request proof](identity.md#request-proof),
   credential, selector, actor liveness and local alias. Resolve dynamic
   visibility such as `subscribed` now, not against the origin's joins. Project
   the effective actions, user selector, management rights and expiry onto
   **one** canonical ting. Do not send a bearer token, client proof, private
   key, harness, session, identity selector or the rest of the catalog.
2. Send one authenticated operation, not individual file lookups. Cover the
   protocol version, destination, link, ting, operation and parameters, caller,
   grant, time and fresh nonce with the installation proof. Include the
   original operation's retry key and conditions when relevant. Reject expired,
   replayed, malformed, misdirected and out-of-scope assertions. Bound request
   size, concurrency, response size and wait time. Authenticate replies against
   the linked origin; a peer change is not a transparent redirect.
3. Origin verifies the live link and its scope before dispatch. Accept only
   defined single-ting operations. Never expose a general HTTP proxy, even
   with a valid signature. Check every nested target as well as the outer ID.
   Bind a guest IAM permanently to its home key and enrolled public keys. An
   existing local IAM, different home, different keys or closed IAM is not an
   enrollment opportunity. Keep guests out of ordinary local login and session
   selection. Mutable display names do not establish identity.
4. Execute the normal ting operation at the origin. Enforce the forwarded grant,
   membership and actor checks there, including final recipients of replies
   and any work staged by the shell. Recheck origin-controlled authority before
   commit. A guest must not be able to read the origin's personal feeds,
   secrets or unrelated catalog through an embedded command. An automation's
   own IAM belongs to the installation running it.
5. Home rechecks current local authority before accepting results. A revoked
   credential stops new assertions. It cannot recall a mutation already
   accepted by an independent origin. Local requests retain their stronger
   existing in-process commit checks. An ambiguous network failure is not
   evidence of rollback; reuse an existing operation receipt where supported,
   otherwise report uncertainty rather than replay a write blindly.

## What crosses the link

The two daemons use `POST /v1/peer` on the existing server port. Configure a
bare HTTPS origin (no path prefix or redirects) or an `ssh://` destination.
With SSH, the remote delegate makes the POST over loopback. For local tests
the URL can use HTTP with a literal loopback address. Keep clocks synchronized. The
first invitation or link creates the installation key in `registry.sqlite` and
raises the registry version to 17. Back up **before** enabling federation:
older daemons cannot safely interpret linked catalog rows. An installation
that never enables links keeps its existing version-16 compatibility.

Use a keyed IAM and join first. The peer protocol covers single-ting execution,
resource and workflow changes, messages and replies, subscriptions, actor and
service discovery, event reads, one-off queries and delivery. Catalog title,
description and welcome are snapshots taken on link; edit them at the origin.
Change the local alias on the home installation. A guest has no connector at
the origin, so its roster there is not a view of the home connector's status.

Some operations remain local. Raw file streams and transfer sessions, cross-ting
copies across this boundary, automation administration and calls to an origin's
model providers are not peer operations. Run personal feed commands on the home,
not as nested commands in a visiting shell. Live personal feeds can include a
link; use one-off queries rather than live resource or ledger windows for a
linked ting. Ordinary peer frames allow 2 MiB per request and 8 MiB per reply. A lost
or oversized reply to a write can mean the write committed; check the origin
state rather than issuing a new mutation blindly.

## One lazy feed

The origin calculates [eligibility](routing.md); it does not create a guest
actor database or advance a guest cursor. Home owns saved copies, ordinals,
connector leases, confirmations and all source positions.

On an eligible refresh, home asks for a bounded page after the saved position.
The origin fixes a high water mark, evaluates the same event, subscription,
owner and assignment intervals as for a local source, and returns matching
publications plus **through**, the last position fully examined. For example,
a scan after 572 can return events 601 and 643 and advance through 684. An
empty page can also advance. A truncated page must never skip the next match.
Keep DM-only and full-resource checkpoints separate. Never treat a failed
fetch as an empty page.

For a remote source, include immutable body data, attribution and the private
explanations needed by the recipient. A remote body ID alone would make the
first `feed show` after unlink fail. Local copies continue to use cheap private
references. Do not freeze live flags or grant continued ledger access by
copying a publication. Home validates source IDs, event references and the
structure of explanations before import. In particular an ordinal reply gets
its destination from the saved source, never a peer-selected prefix.

An individual delivery can exceed 8 MiB after JSON escaping and adding
subscription reasons. For this read-only case the home can request one copy
on a fresh, authorized scan. The origin signs its length and SHA-256 digest
bound to that request and streams the copy on the same connection. Anonymous
temporary files bound staging to the request lifetime; allow up to 256 MiB
per exceptional transfer and 30 seconds rather than the usual 3-second scan.
The home verifies the whole response before parsing it. A disconnect, failed
check or restart discards the stage without advancing the checkpoint.

Fetch without holding a registry lock, ting transaction or actor database
worker across the network. Before importing, check the link, join epoch,
current grant, applicable lease and starting checkpoint again. In one actor
transaction append new copies, deduplicate by `(ting, source_seq)` and advance
the checkpoint. A stale page cannot rewind a checkpoint or import into a new
join. Both `feed show ORDINAL` and a qualified event read can use a saved copy
after leave, unlink, revocation or an outage. Confirmation advances only the
home cursor. Late deliveries get new ordinals, never a position behind an
already confirmed one.

A waiting consumer needs a wakeup, not eager distribution. An active watch or
bounded recheck can prompt another scan. Coalesce hints for active consumers;
recover from missed changes by checking the ledger. Dormant IAMs cause no
background routing. A slow peer must not hold up local delivery or turn a
local command into a network call. Direct operations on an unavailable ting
fail explicitly. A combined feed can continue with reachable sources and
catch up later. A manual poll targeting just one linked ting returns saved rows
first, or the refresh error if no saved rows answer it. Native delivery briefs
summarize assignments from imported workflow events, so they still work
offline. Use `ting status` for live task state.

## Ending access

Actor service slugs are installation-local. A join projects the IAM's name,
description, kind, declared commands and dismissal state. Home sends subsequent
profile, dismissal and recall changes to joined origins; these can lag during
an outage. Local dismissal stops the home connector immediately. Direct
addressing stops at each origin when it receives the update. A home recall
does not override a separate dismissal by the origin operator.

`leave` removes participation, not past copies or subscription history. Home
keeps the saved join and origin keeps authoritative membership; update the two
sides idempotently and make an interrupted change recoverable. A stale remote
membership alone never authorizes a request. Closure stops new assertions at
home immediately. Preserve the identity binding and propagate closure and
outstanding responsibility cleanup to the origin, including previously left
tings. A failed join or leave can be retried with the same command. An interrupted
bulk change can have committed locally or at some origins; repeat the desired
membership change to converge. A `cleanup_pending` error on close means the IAM
is already closed locally. The home retries outstanding releases on startup and
periodically while running. Do not turn a temporary network error into a
successful remote cleanup. Keep the original peer key, grant and URL for
this purpose, even across unlink and relink. A revoked grant can still accept
the permanent retirement of its own bound IAM; that notification cannot read
or write ting content or enroll a new actor.

`ting unlink acme` disables the local route and ends its saved joins without
archiving the origin. The origin can inspect links with `ting links --in
engineering` and withdraw one with `ting revoke-link LINK_ID` without
cooperation from home. Unlink also requests withdrawal at the origin, but
cannot guarantee that when the origin is offline. In that case the origin
operator should revoke the old grant before issuing a new invitation.
Revocation stops new origin operations and routing,
not access to copies already delivered. Neither operation makes the old
canonical ID or historical aliases available for a different ting.

## Acceptance checks

Run the same join, resource, message, workflow, subscription and feed scenarios
first over the in-process boundary with independent data directories, then
with two real daemons. Restart both. Exercise collision, restricted caller,
wrong peer, expired/reused invitation, revoked link, offline origin, interrupted
page and retry cases. Inspect storage: no shadow ting database at home and no
guest feed database at the origin. Also run the existing local suites and
[benchmark](../research/load-optimized.md) against the unchanged baseline.
A linked-ting feature must not require an agent migration or a second process.

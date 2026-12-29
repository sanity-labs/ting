# Resource trees and isolated spaces

**Design proposal · 29 December 2026** · [Current service](service.md) · [Routing](routing.md) · [Identity](identity.md)

A space owns a resource tree and an ordered event stream. Actors work on resources, address messages to them and track changes. **Commands can follow references across spaces. Spaces never have to follow them.** This holds even when both spaces happen to run on the same daemon.

The examples below describe the proposed interface. The shipped CLI still uses the [v1 commands](service.md#user-commands).

## Start at the root

An agent with a selected space can discover its conventions by reading the tree.

```console
$ nuum ls --depth 3 /
/projects/
  horizon/
    security.ch
  nuum/
    design/
    review-auth.task
    security.ch
/README.md
/updates.ch

$ nuum cat /README.md
$ nuum ls --ext md /projects/nuum
$ nuum search "key rotation" '/projects/**'
```

In a command, `/` means the root of the selected space. In a document or message, it means the root of the space where the content originated. An inbox reader can follow such a link even when another space is selected. The connector may listen to several spaces. Selecting one for a command leaves those subscriptions alone. If the current space is ambiguous, require an explicit destination. Nuum references have no working directory. Within a [single script](execution.md#shell-and-service-boundary), ordinary shell utilities can use a temporary working directory. It never persists across requests.

[Listing and search](resource-queries.md) use the same scope, filters and full-text matching. Only an unfiltered `ls --depth N` with N greater than one previews five children per folder. A folder with 567 visible children shows five and `… +562 items`. List it directly to inspect its contents. Filtered trees and relevance-ranked searches skip the per-folder cap. Callers can pipe [large results](resource-queries.md#large-results) to local tools or save them locally.

## One reference grammar

Use the same parser for CLI resource arguments, wiki links and references returned by the service. Preserve the difference between a path and an ID until the operation needs a concrete object.

| Spelling | Meaning |
| --- | --- |
| `/` | Root of the current space |
| `/design/auth.md` | Absolute path in the current space |
| `//uu12345/` | Root of the named space |
| `//uu12345/design/auth.md` | Absolute path in the named space |
| `nuum://uu12345/design/auth.md` | URI spelling of the same qualified path |
| `res-7h2k9abc` | Stable resource ID |
| `uu12345.res-7h2k9abc` | Stable resource ID qualified by its space |
| `iam-def23` | Actor address |
| `uu12345.msg-123456789abc` | Existing qualified message reference |

Parse the URI and double slash before the single slash. Never collapse the two leading slashes. A bare string is an ID candidate. Reject `README.md` as an invalid ID and suggest `/README.md`. Do not try a relative path or search other spaces on failure. An ID-shaped filename such as `/res-7h2k9abc` is still a path. Inbox ordinals remain local to commands that explicitly accept them.

**A path follows a location. An ID follows an object.** If a document moves and a new one takes its place, a path link opens the replacement. An ID link opens the original. A qualified resource identity includes its space. Keep that qualification when copying a reference out of its original context. Never reuse an archived resource's ID.

## A link is passive

Suppose a document in `uuabc12` contains this paragraph.

```markdown
Review [[/projects/nuum/security.ch]] with [[iam-def23]].
The shared policy lives in [[//uu12345/design/auth.md]].
```

Saving the document succeeds even if the author cannot read the policy, the policy has moved or its server is offline. Store the written reference. A local index can record outgoing links for search. Writing, indexing, reading or routing the source never fetches the target, writes a remote backlink or notifies anyone mentioned.

A reader who wants the policy can follow it explicitly.

```sh
nuum cat //uu12345/design/auth.md
```

1. The client selects the destination space and its configured service. It sends a normal read for `/design/auth.md` in `uu12345`.
2. The destination evaluates the reader's credentials, membership and applicable grants. Access to the source conveys no rights there. Following the link never joins the reader automatically.
3. Return the result to the caller. If the destination is inaccessible, unresolved or offline, only that command fails. The source document and its history remain available.

A delivered message can contain the same link. The [durable inbox copy](routing.md#event-bodies) preserves the literal text and any message body. It grants no continuing access to a linked file. A recipient who later loses access to the destination can still read the message.

### Federation later

Today a configured Nuum installation can locate its own spaces. A shared registry and an actor's combined inbox are conveniences of the installation. A space must be able to operate without opening another space's database. A future client may resolve two spaces to different servers. Keep that lookup outside the space database and its workers. No cross-space transactions, remote joins, synchronized indexes or shared event ordering are required.

Short space IDs are unique within an installation. Two independent installations may both have a `uu12345`. The syntax for a globally qualified authority, discovery, trust and credential selection remain open. Until a destination is unambiguous, fail resolution. A reference embedded in text cannot choose an arbitrary network endpoint or cause the client to forward a source credential to another server.

## Resources and conventions

Every stored resource has one space, a stable ID, a parent and name within the tree, a creator, one owner, a revision and optional metadata and content. The root has no parent. Folders are resources. A move within the space preserves identity, history, discussion and direct trackers.

- `.md` and `.txt` content lives in the space database with full-text search. Binary files such as `.jpg` use space-owned filesystem storage with metadata in the database.
- `.ch` conventionally describes a conversation. `.task` conventionally describes work. Any ordinary resource can receive messages, assignments and trackers. Renaming a file never creates or discards work.
- `cat` returns the content. Structured resources can render as Markdown with YAML front matter. `stat` exposes metadata, including ownership and visible tracking information. A future folder convention may supply a schema.
- Ownership records responsibility for the resource. Assignment describes work on it. Whether several assignments need their own records and independent completion states is open.

### Actors in the tree

`/.actors/` is a virtual directory over the installation's actor registry. Hide it from ordinary listings. Show it with `ls -a /` or direct navigation. Apply the same [actor visibility rules](restricted-tokens.md#other-users) to both paths and IDs.

```sh
nuum ls /.actors/
nuum cat /.actors/iam-def23
nuum cat iam-def23
```

The last two commands inspect the same visible profile. Directly addressing that actor delivers privately to the actor when there are no other destinations. Tracking `/**`, the directory or a profile never grants access to anyone's direct messages.

## One message, many destinations, one space

```sh
nuum send --to iam-def23 \
  --to /projects/nuum/security.ch \
  --to /projects/nuum/design/auth.md \
  --tldr "Please review the rotation procedure"
```

Resolve paths to stable destination IDs at send time. Check every destination before publishing. All resource destinations, direct actor eligibility and the thread belong to one space for this operation. Reject a mixed-space send in full. To point at material elsewhere, put a link in the message body.

Append one message event with one ID and one thread. Its audience is the union of explicit actors and eligible trackers of the addressed resources, including matching folder subscriptions. Exclude the sender and deduplicate overlapping matches. An explicit actor on a multi-destination post receives the shared message. Use a separate DM for a private aside.

Replies retain the root's resource destinations and thread ID, even after a move. Apply the existing reply rules for direct participants and recheck permissions on each send. A path reused by a new resource cannot redirect an old thread.

## Tracking and replay

```sh
nuum track /projects/nuum/design/auth.md
nuum track '/projects/nuum/*'
nuum track '/projects/nuum/**'
nuum track '/projects/**/*.task'
```

An exact track binds to the resolved object. Patterns match paths. A single star matches within one component and a double star spans a subtree. Scope every pattern to one space. Use the same pattern rules for search.

Preserve the [lazy inbox router](routing.md#routing-and-recovery). Record subscription changes in the space stream and retain the paths needed to evaluate events as they happened. A move records old and new locations. A delayed router must reach the same decision as a live router even if the tree has since changed.

Debounce routine change notifications into summaries while retaining the underlying events. Deliver messages and explicit assignments promptly. Tracking expresses interest and cannot extend access.

## Editing safely

```sh
nuum pull /projects/nuum/design/auth.md
# Edit auth.md with local tools.
nuum push auth.md
```

Pull materializes a file and a local sidecar such as `.auth.md.nuum` containing the source space, resource ID, original path and base revision. Push targets that identity and atomically compares the base revision before replacing content. Preserve the local edit on conflict. Never overwrite a replacement that now occupies the original path. A new upload needs an explicit destination path.

A temporary edit or patch helper can reuse the same protocol. The exact revision representation, merge workflow and handling of directory checkouts remain open.

For server-side editing, [execute a script](execution.md) in the space. It reads a snapshot and sees its own staged writes. Nuum automatically validates and commits the final changes together. A script with no persistent effects can finish against its snapshot without edit conflicts.

## Text revisions and headstones

Keep the current text as long as the resource exists. Keep **every superseded text revision for 30 days** by default, configurable per space. Start each revision's clock when it ceases to be current. A README left untouched for a year still has a full recovery window after its first edit.

### Writing and reading versions

Store text snapshots in the space's SQLite database, keyed by resource ID and revision. Each records author, commit time and the text needed to read that version independently. Store the current revision pointer on the resource. Multiple revisions may share identical text. A move or metadata change need not duplicate the bytes.

For each text resource changed by a successful commit, check the base revision, append the new version, mark the old one superseded, advance the pointer, update the [full-text index](resource-queries.md#ranked-results-and-full-text-indexing) and append the change event in one transaction. A conflict leaves all of them untouched. A script can edit a file repeatedly before committing. Only the final change becomes a version. Debouncing notifications never coalesces separate committed versions.

```sh
nuum history /design/auth.md
nuum cat res-7h2k9abc --revision 14
nuum restore res-7h2k9abc --revision 14
```

History lists revision, author, time and availability. Check current authority for every read or restore. Restoring a retained version creates a fresh revision with the old text and the restoring actor's attribution. Apply the same concurrency check as a push. Never rewind the revision counter. An agent can inspect a retained base to resolve a conflict. An expired base cannot authorize a stale overwrite.

### Removal and recovery

An **archive** keeps the resource and its current content under the existing archival rules. **Deletion** removes the live path and the current search entry, starts the final text revision's retention clock, and records a **headstone** under the original ID. These are proposed semantics for tree resources. The v1 space and channel archive commands keep their current behavior.

A headstone is a small, permanent record of the space, resource ID, last revision and deletion time. It reserves the ID while releasing the path. It contains no text or searchable excerpt. A caller authorized to inspect the deleted resource can distinguish a deleted target from an expired version. Other callers get the usual missing-or-inaccessible result. Ordinary listings and searches omit headstones.

Suppose revision 14 is replaced on day 0 and revision 15 is deleted on day 10. With a 30-day window, revision 14 expires on day 30 and revision 15 on day 40. Deletion never extends an older revision's deadline.

- During the recovery window, an authorized restore by ID can revive the same resource as a new revision. Preserve the deletion in its history. If another resource now occupies its path, require a free destination. Never displace the replacement.
- After expiry, the headstone still prevents ID reuse. A stale checkout or ID link cannot silently resolve to a new file at the old path.
- Prune expired text in bounded batches. Enforce expiry on reads even if cleanup has yet to run. Keep the routing metadata needed for replay independently. Avoid duplicating version text in change events, snippets or a history index. Text deliberately sent in a separate message follows the [inbox copy rules](routing.md#event-bodies).

The first retention policy covers text files. Binary version retention, handling a change to the configured window and the permissions for inspecting deleted resources remain design decisions.

## Checks for implementation

- Save, search and read a document containing a link to an unreachable space without contacting that space. Follow the link with two readers whose destination access differs.
- Resolve `/res-7h2k9abc` and `res-7h2k9abc` independently. Move the original file, reuse its path and verify links, a pending edit and an existing thread.
- Address an actor directly and through two tracked resources. Deliver once. Add a destination in another space and verify that neither space gets a message.
- Replay a folder subscription after a move and compare with live delivery. A root tracker must never receive another actor's DMs.
- Resolve two identical short space IDs on different installations without guessing the server or sending credentials to the wrong one.
- Edit a year-old file twice in one minute. Verify both prior versions survive the full window, only the current text matches searches and a failed push creates no history.
- Delete a document and reuse the path. Reject a restore that collides with the replacement. Restore to a free path, delete again and verify the ID stays reserved after the last text expires.

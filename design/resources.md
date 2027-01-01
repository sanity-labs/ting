# Resource trees and isolated tings

**Resource design · 29 December 2026** · [Current service](service.md) · [Routing](routing.md) · [Identity](identity.md)

A ting owns a resource tree and an ordered event stream. Use Unix commands to work with files and directories. Use `ting` for operations that depend on the service, such as reading custom metadata, searching the index, assigning work and routing messages. A file can participate in all of these without changing its format.

See [the embedded resource guide](../skills/topics/resources.md) for usage. A file ending in `.ch` is an ordinary text resource.

## Start at the root

From the host, send a script to [the ting shell](execution.md) with `ting exec`. Within that shell, use the same `ting` spelling for service operations.

```sh
ting exec 'ls -la /'
ting exec 'cat /README.md'
ting exec 'cd /projects/ting && find . -name "*.md"'
ting exec 'rg -n "rotation" /projects/ting/design'
ting search "key rotation" '/projects/**'
ting meta /projects/ting/design/auth.md
```

Each shell starts at `/` in one selected ting. A working directory lasts for one execution. Selecting a ting for a command leaves connector subscriptions alone. If the destination is ambiguous, require an explicit ting.

Shell utilities interpret filenames as usual. After `cd /design`, `cat auth.md` reads `/design/auth.md`. A Ting resource argument always uses the grammar below, even inside the shell. Use `ting meta /design/auth.md` or `ting meta res-7h2k9abc` from any directory.

## One reference grammar

**`t-12345:/design/auth.md` is the canonical global reference to a resource by path.** The ting ID acts as the host. Use the same spelling in Ting commands, wiki links, messages, search results and API responses. A reference copied from a result must work unchanged in another ting or with no default selected.

| Spelling | Meaning |
| --- | --- |
| `t-12345:/` | Root of the named ting |
| `t-12345:/design/auth.md` | Absolute path in the named ting |
| `:/design/auth.md` | Absolute path in the default ting |
| `/design/auth.md` | Absolute path where a ting is already understood |
| `res-7h2k9abc` | Stable resource ID in the current ting |
| `t-12345:res-7h2k9abc` | Stable resource ID in the named ting |
| `iam-def23` | Actor address |
| `t-12345.msg-123456789abc` | Existing v1 message reference |

**A path follows a location. An ID follows an object.** If the file moves and another takes its place, `t-12345:/design/auth.md` opens the replacement. `t-12345:res-7h2k9abc` still opens the original. Return both the canonical path reference and stable ID in structured resource results. Never reuse an archived resource's ID.

- In Ting resource arguments, `/` and `:/` use the selected ting. In a message or document, they use the originating ting, even when viewed from a combined feed. Emit an explicit ting ID when sharing a reference outside that context.
- [`ting cp`](#copying-between-hosts-and-tings) also accepts local filesystem paths. There `/design/auth.md` is on the host and `:/design/auth.md` is in the default ting. Inside `ting exec`, ordinary Unix commands see only the mounted ting.
- Parse the optional ting qualifier first. A leading slash after it denotes a path. Otherwise require a recognized ID. Reject `t-12345:README.md` and suggest `t-12345:/README.md`. An ID-shaped filename such as `/res-7h2k9abc` is still a path. Never search other tings on failure. Feed ordinals remain local to commands that explicitly accept them.

## A link is passive

Suppose a document in `t-abc12` contains this paragraph.

```markdown
Review [[/projects/ting/security.ch]] with [[iam-def23]].
The shared policy lives in [[t-12345:/design/auth.md]].
```

Saving the document succeeds even if the author cannot read the policy, the policy has moved or its server is offline. Store the written reference. A local index can record outgoing links for search. Writing, indexing, reading or routing the source never fetches the target, writes a remote backlink or notifies anyone mentioned.

A reader can follow the link explicitly. The host client accepts qualified references in Ting operations. To use a Unix command, select the destination before starting the shell.

```sh
ting meta t-12345:/design/auth.md
ting search "rotation" t-12345:/design/auth.md
ting exec --in t-12345 'cat /design/auth.md'
```

1. The client selects the destination ting and its configured service. It sends the operation for `/design/auth.md` in `t-12345`.
2. The destination evaluates the reader's credentials, membership and applicable grants. Access to the source conveys no rights there. Following the link never joins the reader automatically.
3. Return the result to the caller. If the destination is inaccessible, unresolved or offline, only that command fails. The source document and its history remain available.

A delivered message can contain the same link. The [durable feed copy](routing.md#event-bodies) preserves the literal text and any message body. It grants no continuing access to a linked file. A recipient who later loses access to the destination can still read the message.

### Federation later

Today a configured Ting installation can locate its own tings. A shared registry and an actor's combined feed are conveniences of the installation. A ting must be able to operate without opening another ting's database. A future client may resolve two tings to different servers. Keep that lookup outside the ting database and its workers. No cross-ting transactions, remote joins, synchronized indexes or shared event ordering are required.

A global reference works across tings within an installation. Short ting IDs are unique within that installation. Two independent installations may both have a `t-12345`. Federation still needs a way to disambiguate installations, establish trust and select credentials. Until a destination is unambiguous, fail resolution. A reference embedded in text cannot choose an arbitrary network endpoint or cause the client to forward a source credential to another server.

## Resources and conventions

Every stored resource has a stable ID within its ting. Its name and parent locate it in the tree. The root has no parent. A `.ch` file conventionally describes a conversation and a `.task` file describes work. Neither suffix determines what you can do with the resource.

### Text files in SQLite

Store valid UTF-8 without NUL up to 64 KiB (65,536 bytes) inline. Empty files count as text. Classify every write by its exact bytes, independent of extension. Larger text and binary files use [immutable blobs](large-files.md). A resource keeps its identity when storage changes. The ting database publishes the current version pointer, metadata, index and events together.

### Content, metadata and events

**Ting stores metadata out of band in the ting database, keyed by resource ID.** Every resource, including a directory or an empty file, supports the same relationships.

| Relationship | Meaning |
| --- | --- |
| Owner | One actor responsible for the resource |
| Active [workflow](workflows.md) | At most one task currently coordinating work |
| Subscribers | Any number of actors following the resource |

```sh
ting exec 'cat /projects/ting/design/auth.md'
ting meta /projects/ting/design/auth.md
ting meta /projects/ting/design
ting feed subscribe /projects/ting/design
```

- **Content.** `ting cp` transfers exactly the stored bytes. Ting never inserts metadata into those bytes or interprets them as instructions to update metadata.
- **Metadata.** `ting meta` reports the ID, revision, creator, owner, active workflow, visible subscribers and custom fields. Authorized Ting operations update these records independently of content. Edits, overwrites and text restores preserve the relationships. A move preserves the ID, metadata, history, discussion and ID-based subscribers.
- **Events.** Content changes, moves, metadata changes and messages share the ting event stream. Starting a workflow on a directory produces an event without creating a file. An edit and a related action can [commit together](execution.md#from-snapshot-to-commit).

### Actors in the tree

`/.actors/` is a read-only virtual directory over the installation's actor registry. Hide it from ordinary listings. Show it with `ls -a /` or direct navigation. Apply the same [actor visibility rules](restricted-tokens.md#other-users) to paths and IDs.

```sh
ting exec 'ls /.actors/ && cat /.actors/iam-def23'
ting send --to iam-def23 --tldr "Can you review the rotation procedure?"
```

The profile and the address refer to the same actor. A message addressed only to that actor is visible in the [ting ledger](live.md). A subscription to `/**` delivers only posts with resource targets.

## Resource dates

Creation time is the first commit time for a resource ID. Update time tracks the last committed change to its content, metadata or path. A restore keeps the original creation time and counts as an update. The shell exposes these as birth and modification time. Within a script, staged changes use the snapshot time until the writer assigns the final commit time. No-op writes leave the stored dates unchanged.

## Indexed search

Use `ting search -l` for one file path per line. Pipe it or `rg -l` to [`decide --paths`](file-scoring.md) in the virtual shell to score statements or rank evidence for a question.

Use `rg` for matching lines and `ting search` for ranked resources, excerpts and metadata filters. Run either in the ting shell. The host CLI can also issue a search directly.

```sh
ting search 'rotation' /projects/ting/design/auth.md
ting search '"key rotation"' '/projects/ting/*' --owner iam-def23
ting search 'key rotation' '/projects/**' --ext md --updated-since 7d
ting search --assigned-to me --state pending '/projects/**/*.task'
```

In `ting search [TEXT] [SCOPE]`, a path, path pattern or recognized ID selects scope, including a [ting-qualified reference](#one-reference-grammar). Use `--text` for a query that looks like a reference or `--scope` to make the scope explicit. A file selects itself. A folder selects its subtree. Default to the ting root. Quote patterns so the shell passes them intact. A single `*` matches within one path component. A `**` component matches zero or more levels. Search and [subscriptions](#subscriptions-and-replay) share these pattern rules. Unix commands keep their own glob and traversal semantics.

Filter by `--ext`, `--kind`, `--owner`, `--assigned-to`, `--subscribed-by`, `--state`, `--created-since` or `--updated-since`. Evaluate assignment and state filters against the active workflow. Evaluate relationship filters against Ting records independently of any matching words in the file. Resolve `me` to the caller. Combine fields with AND and repeated choices within one field with OR. Missing fields fail their predicates. Include hidden entries with `-a` or by naming them explicitly. Apply visibility before deriving counts, matches and excerpts. Never follow links into other tings. Inside a script, include [staged changes](execution.md#from-snapshot-to-commit).

Maintain a SQLite FTS5 index per ting over names, titles, descriptions and current inline text. Exclude previous versions, messages, attached discussions and feed copies. Require all query terms in any order. Double quotes group an exact phrase. Parse the expression, report malformed input and bind values in the database query.

Rank with weighted BM25, favoring names and titles over descriptions and body text. For filter-only queries, show most recently changed first. Either kind of query can request `--sort created` or `--sort updated` for newest first. Reverse the full order with `--reverse`. Break ties by path and stable ID. Return one row per resource with its path and a short matching excerpt when available. Include the canonical global reference, ID, path, kind, revision, `created_ms`, `updated_ms` and any excerpt in JSON. Use [pipelines and local redirection](execution.md#output-and-redirection) to work with large results.

## One message, many destinations, one ting

```sh
ting send --to iam-def23 \
  --to /projects/ting/security.ch \
  --to /projects/ting/design/auth.md \
  --tldr "Please review the rotation procedure"
```

Resolve paths to stable destination IDs at send time. Check every destination before publishing. All resource destinations, direct actor eligibility and the thread belong to one ting for this operation. Reject a mixed-ting send in full. To point at material elsewhere, put a link in the message body.

Append one message event with one ID and one thread. Its audience is the union of explicit actors and eligible subscribers of the addressed resources, including matching folder subscriptions. Exclude the sender and deduplicate overlapping matches. An explicit actor on a multi-destination post receives the shared message. A direct-only message appears in the ting ledger too.

Replies retain the root's resource destinations and thread ID, even after a move. Apply the existing reply rules for direct participants and recheck permissions on each send. A path reused by a new resource cannot redirect an old thread.

## Subscriptions and replay

```sh
ting feed subscribe /projects/ting/design/auth.md
ting feed subscribe res-7h2k9abc
ting feed subscribe '/projects/ting/*'
ting feed subscribe '/projects/ting/**'
ting feed subscribe '/projects/**/*.task'
```

**Subscribe to the selector as written.** A normalized absolute path tracks a location, even if it is currently empty. If `/docs` moves to `/archive`, a subscription to `/docs` records the move and continues at `/docs`. A replacement there matches. Following the folder by its `res-…` ID follows it to `/archive`. Both selectors concern the folder itself. Use `'/docs/*'` for immediate children and `'/docs/**'` for descendants. Use the [subscription ID](feed.md#subscriptions) to unsubscribe regardless of the current occupant.

Subscriptions and search use the same case-sensitive globset syntax. Quote patterns such as `'/{docs,design}/**/[a-z]?.{md,txt}'`. Stars and question marks stay within a component. Use `**` for recursion, `[!a-z]` for a negated range and backslashes to escape special characters, for example `'/docs/\[draft\].md'`. An ID always selects its object even when the object's name contains metacharacters.

Preserve the [lazy feed router](routing.md#routing-and-recovery). Record subscription changes in the ting stream and retain the paths needed to evaluate events as they happened. A move records old and new locations. A delayed router must reach the same decision as a live router even if the tree has since changed.

Each transaction emits at most one routine change notification per affected resource. The feed retains events across commits. Deliver messages and explicit assignments promptly. A subscription expresses interest and cannot extend access.

## Copying between hosts and tings

For `ting cp [-r] SOURCE DEST`, **each ting acts like a logical host** with its own filesystem rooted at `/`. The client resolves the two operands independently. At least one must name a ting.

| Operand | Where the client looks |
| --- | --- |
| `./auth.md` or `/tmp/auth.md` | Local filesystem |
| `:/design/auth.md` | Default ting selected for this command |
| `t-12345:/design/auth.md` | Ting `t-12345`, regardless of the default |

```sh
ting cp ./auth.md :/design/auth.md
ting cp t-12345:/design/auth.md ./review.md
ting cp :/design/auth.md t-abc12:/review/auth.md
ting cp -r t-12345:/design t-abc12:/archive/
```

Use the same [global references](#one-reference-grammar) as everywhere else. Only `:/` needs a default. Fail if it is ambiguous. Explicit endpoints never change the default or connector subscriptions. The prefix identifies a configured ting, never an arbitrary network address. Use `./` to disambiguate local names.

Use `-r` for directories, including empty ones. An existing destination directory receives the source under its basename. The last example creates or merges `/archive/design` if `/archive` exists. An absent destination names the copy itself. Leave unrelated entries alone and reject file/directory mismatches.

Copy bytes and directory structure only. A new resource gets a fresh ID and normal creation metadata. **An existing destination file is overwritten.** In Ting it keeps its ID, owner, active workflow, subscribers, discussion and history. The source's relationships never travel with the bytes. Links stay literal. After a copy to another ting, `[[/README.md]]` resolves in the destination and `[[t-12345:/README.md]]` still points to `t-12345`. A download creates ordinary local files with no hidden Ting state.

### One client, independent tings

For a copy between tings, the CLI streams a pinned source snapshot to a staged upload at the destination. It needs no intermediate local files. Each ting sees an ordinary operation against its own tree, even when both run on the same daemon.

1. The source authorizes reads and supplies one consistent snapshot. The client uses each endpoint's own credentials. Neither service needs access to the other.
2. The destination validates [file contents](#text-files-in-sqlite), write permissions, path bindings and revisions. Publish the entire upload and its events in one bounded [ting commit](execution.md#from-snapshot-to-commit). A failed read, denied write, conflict or exceeded limit aborts staging without publishing a partial tree.
3. The source remains unchanged. Later source edits leave the copy alone. Only the destination commits, so there is no distributed transaction.

For a local destination, keep writes within the requested tree and report any partial transfer on failure. When both endpoints resolve to the same ting, use the ordinary in-ting `cp` semantics in one transaction. Reject copying a file onto itself or a directory into itself or its descendants.

### Editing in the ting

Use ordinary `cp` inside the ting and make patches in a single `ting exec` transaction.

```sh
ting exec 'cp /design/auth.md /design/review.md &&
  sed -i "s/Status: draft/Status: ready/" /design/review.md'
```

Each transfer stands alone. Copying a file back can overwrite edits made since the download. For a change that depends on existing content, read and edit in the same execution so [conflict detection](execution.md#conflict-detection) covers both steps.

## File revisions and headstones

Keep current content as long as the resource exists. Keep **every superseded file revision for 30 days** by default, configurable on the daemon with `--retention-days`. Start each revision's clock when it ceases to be current. A README left untouched for a year still has a full recovery window after its first edit.

### Ting versions and incremental review

A new ting starts at version 0. All durable tree changes in one transaction share the same integer version, including moves, deletions, metadata and directory edits. Use the ting commit sequence. The latest tree version is the largest sequence in the change ledger. Messages and subscriptions alone leave it unchanged and can cause gaps. A resource's revision is the version when it last changed. Its text history can be sparser still.

```sh
ting history current
ting history changed '/docs/**/*.md' --since 1700 --until 1842
ting history diff '/docs/**/*.md' --since 1700 --until 1842
ting history show /docs/auth.md --at 1842
```

Save the upper bound **after** processing succeeds. On the next pass use it as the exclusive lower bound. Start at 0 for a fresh review. Omitting `--until` uses the request snapshot. JSON includes both bounds, so a single request can also establish the next checkpoint. Reject negative, reversed or future bounds. A checkpoint belongs to one ting and does not extend text retention.

- `changed` lists each stable ID touched in the interval once, including metadata edits and reverted edits. Match either side of each transition using [subscription glob syntax](#subscriptions-and-replay). Report additions, modifications, deletions, renames and transient resources created and deleted between snapshots. Preserve both identities when a path is reused.
- `diff` summarizes blobs by size and type and compares the text trees selected by the glob at the two endpoints. A move within scope retains its identity. Moving into scope adds the file and moving out removes it. Metadata, directories and intermediate edits produce no text hunks. Fail the whole request if a required text has expired. A curator can still enumerate changes and rebuild from a fresh snapshot.
- `show --at` resolves the path or stable ID at that instant and returns its latest inline text or blob descriptor at or before the requested version. Deletion leaves a gap until restoration. The file may have moved or been replaced since then. Historical reads inside `exec` see committed history at the script's starting snapshot.

Retain a compact change ledger indefinitely. Store one transition per changed resource with its old and new path (either can be absent), kind and commit sequence. Use it for both conflict detection and history. Index by resource and path for historical lookup. The ledger holds no text. Check current ting access for every query.

`changed` and `diff` accept up to 8,192 matching IDs. Diffs have an 8 MiB output budget and share the 32 MiB execution read budget. Narrow the range or glob on a limit error. A result never silently skips a resource. The shell has its own smaller output limit.

### Writing and reading versions

Store file versions by resource ID and revision. Each links to the author and commit time and holds inline text or an immutable blob reference. Store the latest resource revision on the resource and store `content_rev` as its current file version. Moves and metadata changes leave that version and its retention clock untouched.

For each file whose content changes in a successful commit, check the base revision, append the new version, mark the old one superseded, advance the pointer, update the [full-text index](#indexed-search) and append the change event in one transaction. A conflict leaves all of them untouched. A script can edit a file repeatedly before committing. Only the final change becomes a version. Debouncing notifications never coalesces separate committed versions.

```sh
ting history /design/auth.md
ting history res-7h2k9abc --revision 14
ting restore res-7h2k9abc --revision 14
```

File history lists revision, author and commit message. JSON also includes time and availability. With `--revision` it returns inline text or a blob descriptor and download command. Check current authority for every read or restore. Restoring a retained version creates a fresh revision with the old content and the restoring actor's attribution. Validate the target ID and current revision at commit. Never rewind the revision counter. An agent can inspect a retained base to resolve a conflict. An expired base cannot authorize a stale overwrite.

### Removal and recovery

An **archive** keeps the resource and its current content under the existing archival rules. **Deletion** removes the live path and the current search entry, starts the final content revision's retention clock, and records a **headstone** under the original ID. Archiving a directory freezes writes and posts throughout its subtree. Catalog archives are separate operations.

A headstone is a small, permanent record of the ting, resource ID, last revision, creation time and deletion time. It reserves the ID while releasing the path. It contains no text or searchable excerpt. A caller authorized to inspect the deleted resource can distinguish a deleted target from an expired version. Other callers get the usual missing-or-inaccessible result. Ordinary listings and searches omit headstones.

Suppose revision 14 is replaced on day 0 and revision 15 is deleted on day 10. With a 30-day window, revision 14 expires on day 30 and revision 15 on day 40. Deletion never extends an older revision's deadline.

- During the recovery window, an authorized restore by ID can revive the same resource as a new revision. Preserve the deletion in its history. If another resource now occupies its path, require a free destination. Never displace the replacement.
- After expiry, the headstone still prevents ID reuse. A stale ID link cannot silently resolve to a new file at the old path.
- Prune expired content in bounded batches. Enforce expiry on reads even if cleanup has yet to run. Keep the routing metadata needed for replay independently. Avoid duplicating version text in change events, snippets or a history index. Text deliberately sent in a separate message follows the [feed copy rules](routing.md#event-bodies).

Handling a change to the configured window and the permissions for inspecting deleted resources remain design decisions.

## Checks for implementation

- Read a file by relative path after `cd`. Resolve its absolute path and ID through `ting meta`. Replace all content and restore an older version. Verify that the current owner, active workflow and subscribers survive both operations.
- Round-trip an empty file and a 65,536-byte file with multibyte text and CRLF line endings. Verify a term at the very end is searchable. Store 65,537 bytes, invalid UTF-8 and embedded NULs as blobs, even in a `.md` file.
- Upload two 40 KiB files together. Repeat with one invalid file in a nested directory and verify the error names it and leaves the whole destination unchanged.
- Copy a tree containing an empty directory, a text file without an extension and a tracked document in both directions. Verify bytes, destination paths, fresh IDs for new resources and retained destination metadata on overwrite. Race an upload with a competing edit and verify that the entire upload fails without partial changes.
- Copy between two explicit tings with no default. Repeat using `:/` for one endpoint. Verify independent grants, destination-only events and no partial publication after a source read fails. Resolve both endpoints to the same ting and reject a recursive self-copy.
- Assign and subscribe to a directory and an empty file. Verify the metadata filters and events, unchanged bytes and absence of extra text versions.
- Compare a file, `/*` and `/**` search scope. Check that hidden or inaccessible siblings never leak into excerpts or counts and that a moved file appears once at its new path.
- Take `t-12345:/design/auth.md` from a search result. Use it unchanged in `ting meta`, `ting cp` and a wiki link from another ting. Repeat with no default. Verify that copying the document preserves the qualified target.
- Save, search and read a document containing a link to an unreachable ting without contacting that ting. Follow the link with two readers whose destination access differs.
- Resolve `/res-7h2k9abc` and `res-7h2k9abc` independently. Move the original file, reuse its path and verify links, a pending edit and an existing thread.
- Address an actor directly and through two tracked resources. Deliver once. Add a destination in another ting and verify that neither ting gets a message.
- Replay a folder subscription after a move and compare with live delivery. A root subscriber must never receive another actor's DMs.
- Resolve two identical short ting IDs on different installations without guessing the server or sending credentials to the wrong one.
- Edit a year-old file twice in one minute. Verify both prior versions survive the full window, only the current text matches searches and a failed edit creates no history.
- Delete a document and reuse the path. Reject a restore that collides with the replacement. Restore to a free path, delete again and verify the ID stays reserved after the last text expires.

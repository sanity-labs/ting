# Binary and large files

**Storage and transfer protocol** · [Resource model](resources.md) · [Execution](execution.md) · [Grants](restricted-tokens.md)

A 12 GiB video is one ordinary file. It has a path, ID, owner, history, discussion, subscriptions and one slot for an active workflow. A move, same-ting copy, restore or metadata edit must cost roughly the same as for a 12 KiB document. Only an operation that consumes or supplies bytes should pay for their size.

Message attachments are separate future work.

## Using files

```sh
ting cp recording.mp4 :/reviews/recording.mp4
ting cp -r ./captures :/reviews/
ting cp :/reviews/recording.mp4 ./copy.mp4
ting cp --at 1827 :/reviews/recording.mp4 ./original.mp4
ting cp :/reviews/recording.mp4 t-67890:/archive/
ting cp - :/reports/report.pdf < report.pdf
ting cp :/reports/report.pdf - | pdftotext - -
ting exec 'cp /reviews/recording.mp4 /reviews/working.mp4'
ting workflow start /reviews/working.mp4 --description "Review the intro"
```

Keep [copy and overwrite semantics](resources.md#copying-between-hosts-and-tings). A new copy has a fresh identity. An overwrite keeps the destination identity and relationships. Resolve `--at` on the source ting using the same historical path bindings as `history show`. A same-ting copy from history creates or updates a destination. Use `restore` to recover the original ID.

A lone `-` means stdin or stdout for one file. Require an explicit file path opposite stdin. Emit only raw bytes to stdout, with diagnostics on stderr. Reject conflicting options such as `-r` with a pipe. On a local download, verify a temporary file beside the destination before renaming it into place. A recursive download reports partial failure and leaves previously installed files in place. A pipe can expose a prefix before failure. EOF on stdin ends the input, so callers that require a successful producer should generate a local file first.

## One immutable version per content change

Store a descriptor for each content version in the ting database. Record exact byte length, BLAKE3 digest, text or binary classification, and either inline text or an immutable blob reference. A directory has no content version. Expiry clears the payload or reference while keeping history identifiable. The resource points at its current content version. Its own revision can advance independently on moves and metadata edits.

| Final bytes | Storage | Searchable content |
| --- | --- | --- |
| UTF-8 without NUL, 0 through 65,536 bytes | SQLite text | Full text |
| Larger UTF-8 without NUL | Ting blob | Metadata only |
| NUL or invalid UTF-8 at any size | Ting blob | Metadata only |

Classify on every write, independent of extension. Hash, count and validate incrementally, carrying any incomplete UTF-8 sequence across buffers. Hold at most the inline threshold plus a bounded I/O buffer before spilling to disk. Preserve bytes exactly. A file can cross either boundary in either direction. Replace its search entry in the same commit, including removal of stale indexed text. Names, titles, descriptions and relationship filters work for all files.

Keep the database at `tings/t-12345.sqlite`. Store immutable bytes at `tings/t-12345/blobs/<first-two-hex-digits>/<full-digest>`, with private staging on the same filesystem. Deduplicate within one ting. Only the daemon derives physical paths. BLAKE3 identifies content for versioning, addressing and reuse. Knowing a digest never authorizes an upload by reference or a download.

Carry descriptors through the tree overlay. Compare length and digest for unchanged content. A move retains the resource ID. A copy can share immutable bytes. Restoring a retained version creates a fresh revision referencing those bytes. Use the existing retention clock, 30 days by default from supersession or deletion. Enforce expiry even if another resource still uses identical bytes.

## One transfer, one publication

Keep the protocol independent of file size. Use checked 64-bit lengths and offsets throughout, including totals, HTTP ranges and disk accounting. Reject overflow before allocation or I/O. Support transfers exceeding 4 GiB from the start. Keep explicit limits for entry count, manifest size, inline data published per transaction, concurrent streams and disk usage. Never reserve RAM proportional to a declared length.

**Prepare.** Exchange a bounded manifest of relative paths, directories and ordered file lengths. A single stdin source may have unknown length. Apply the existing name, containment, symlink, virtual path and recursion checks. Keep the 8,192-entry and 8 MiB inline staging budgets for one commit. Blob lengths do not count against the inline budget. Fail atomically if the final classification exceeds a budget. Do not split one recursive upload into several commits.

- A source ting resolves the entire selection in one short snapshot. Capture the inline bytes and pin the exact blob versions before releasing the reader. Later edits, moves and path reuse cannot change the stream.
- A destination ting resolves the target before receiving data. Save the observed path bindings, absences and resource revisions needed for normal commit validation. A concurrent edit to a target during a long upload causes a conflict. An unrelated write need not interfere.
- Same-ting copies stay inside the tree transaction and bypass network transfer. Between tings the CLI relays a bounded stream with backpressure. Authorize each endpoint independently. A local source has no filesystem snapshot guarantee. Reject detected changes to file identity, length or modification time during reading.

**Stream.** Use the manifest order to concatenate file bytes without separators. The lengths frame each file, including empty ones. Directories contribute no bytes. A single-file stream is exactly the original file. This lets a folder of small files travel in one request and a huge file travel without one request per buffer. Keep each completed blob as a separate immutable file. Avoid building a second on-disk archive.

**Publish.** Require a successful end of input and matching per-file counts and digests from the sender. Make staged blob data durable, install without replacing existing files and sync the affected directories before committing a reference. Pin installations through publication. Take the ting writer only for the usual short validation and commit. Recheck authority, destination dependencies, quotas and archive state. Publish the whole tree, history, search changes, events and idempotency receipt in one SQLite transaction. Wake routers after commit. No feed event or version for transfer progress, retries or abandoned bytes.

## HTTP and recovery

Endpoints under `/v1/tings/{ting}/transfers`. A transfer ID is private, short-lived and bound to its ting, direction, actor and credential. Check normal [tree permissions](restricted-tokens.md) on every request. Check expiry and revocation during long streams at bounded intervals and again at publication. Stop on lost authority.

| Request | Result |
| --- | --- |
| `POST` | Return the ID, idle timeout and, for downloads, the manifest |
| `PATCH /{id}/data` | Stream raw bytes at the required `Upload-Offset` |
| `HEAD /{id}/data` | Report the next accepted offset for an upload |
| `GET /{id}/data` | Stream the pinned snapshot, optionally one HTTP byte range |
| `POST /{id}/commit` | Verify the final lengths and digests, then publish once |
| `DELETE /{id}` | Cancel uncommitted work or release a download |

Use a [dedicated streaming route](../server/src/tree/stream.rs) alongside the [buffered JSON handler](../server/src/api.rs). Keep JSON limits on control requests. Bound data as it arrives, including requests without Content-Length. Use bounded buffers and await downstream capacity before reading more. Limit live transfers to 8 per actor, 64 per user token and 256 globally (cross-ting copies use two slots: one download and one upload), each idle for at most 15 minutes, clearing expired entries on demand before returning HTTP 429 `busy`. Each upload accepts up to 1 TiB. Streams time out after 90 seconds without I/O progress. Never hold a registry lock, SQLite transaction, worker slot or dispatch permit while waiting for network bytes. Use connect and idle-progress timeouts in place of the client's current 40-second total deadline. A reverse proxy must allow streaming in both directions.

Allow one appender per upload. A stale offset gets a conflict with the accepted position. After a disconnect a seekable source can query that position and continue the same transfer. Keep incremental hashing state with the accepted prefix. Verify the whole file at the end, including before a resumed download replaces a local file. Bind ranges to the prepared snapshot. Never resume against a newly resolved path. Fail clearly for non-replayable input or output. A failed relay must never commit a partial prefix as a complete file.

The CLI can retry interrupted file transfers within the same invocation. When resuming a local upload it rereads the prefix to rebuild the digest and sends only the remainder. Expire idle transfers and discard unfinished staging after daemon restart. Committed receipts survive restart. Retry commit with the same idempotency key and manifest digest, checking the receipt before requiring live staging. Persisting partial uploads across process restarts can be added separately.

## Reclamation and recovery

SQLite determines reachability. Index live blob references in the version table. Prune expired references in bounded batches even in quiet tings. A crash before SQLite commit can leave an unreferenced file. A committed reference must always resolve.

Coordinate collection with the single daemon that owns the data directory. Protect snapshot acquisition through pin registration, and blob installation through registration, against concurrent removal. Cover shell snapshots too, including lazy reads of older versions. The collector checks every five minutes. Each active tree snapshot or transfer pins its entire ting, so a busy ting may retain unreachable files longer. A collector can enumerate candidates outside the critical section. Before unlinking, exclude new pins and installations for that candidate, check existing pins and recheck references in a fresh database view. A stale scan alone never justifies deletion. Release pins on completion, cancellation, failure or expiry. Sweep abandoned staging separately. Keep slow filesystem operations outside the ting writer.

Account for partial uploads, retained history and orphaned bytes. Check a 64 MiB free-space reserve while writing, including unknown-length streams. The periodic check allows for some variation in free space. Concurrent writers can still run out of space. Fail cleanly on disk-full or sync errors. A missing or corrupt referenced blob is a storage error. Never substitute an empty file. A backup needs a consistent database snapshot and every blob reachable from it, pinned until copied.

## Shell, search and history

- `ls`, `stat`, `find`, `mv`, `cp`, `rm`, metadata, workflows and subscriptions work without fetching blob content. Keep the same conflict checks as for inline files.
- The [Bashkit fork](https://github.com/sanity-labs/bashkit/blob/047276771fb4fc8af447a0f088dafc9e00c3293d/crates/bashkit/docs/streaming.md#seekable-file-inputs) opens text through the [filesystem adapter](../server/src/tree/vfs.rs). Opening observes the path once and pins that version. Staged changes are visible to subsequent opens. Each open of inline or staged text gets its own cursor over shared bytes. For a stored blob, check length at open and read the trusted immutable file outside the tree lock without rehashing it. A missing blob, premature EOF or I/O failure prevents publication.
- `head` scans forward and `tail` seeks from the end for suffixes. `tail -c 1 /log` reads one byte. `tail -n 10 < /log` scans backwards in blocks of up to 64 KiB. A pipe cannot seek, so `cat /log | tail` consumes the entire input. Ordinary `rg` and `grep` scan records, and `-q` can stop on an early match. `wc`, `cat`, `cut`, `uniq` and compatible single-file `sed` modes also support segmented input. Indexed `ting search` still searches only metadata for blobs.
- Each script can read 32 MiB in total, including rereads. Bashkit separately limits cumulative input (including pipeline data) and live intermediate storage to 32 MiB each. Even with segmented input, long records and buffered results must fit. Complex searches, `sort`, `diff` and `jq` can require the entire input. Exceeding a budget aborts the transaction even if the script catches a command failure. Use `ting cp` for larger scans and binary data.
- Replacing text with `>` preserves the destination ID without loading the old content. Shell writes share an 8 MiB staging limit. Appends still stage the full result and check its size before fetching the old bytes. In-place edits must fit both the read and staging budgets. Apply the same storage decision to final bytes, including edits that cross 64 KiB.
- `meta` and history expose byte size, classification and content revision. `history changed` covers every resource. `history diff` gives ordinary hunks for inline text. If either endpoint is a blob, summarize changed content with path, type and old/new sizes, without opening it. `history show` for a blob gives its descriptor and an exact historical download command. Respect historical access and expiry throughout.

The [embedded API guide](../skills/topics/api.md) gives the manifest and commit shapes. For measured streaming checks, build release binaries and run `TING_BIN=target/release python3 -B tests/large_files.py`. The default run needs 17 GiB of free space, samples client and daemon RSS during each transfer and checks shell previews and replacement above 4 GiB.

## Acceptance checks

1. Round-trip empty files, split UTF-8 sequences, NUL, malformed UTF-8 and 65,535 / 65,536 / 65,537 byte files. Overwrite across both boundaries and restore. Verify identity, search, workflow and feed behavior.
2. Stream deterministic data beyond 4 GiB through upload, download and cross-ting relay. Compare digests and peak client and daemon memory at several sizes. Interrupt just before and after 4 GiB, resume and verify exact bytes. Check idle clients and backpressure.
3. Copy and restore a multi-GiB file in one ting. Check that file data I/O and stored bytes stay constant. Run message delivery during a throttled transfer and measure push latency and writer availability.
4. Race moves, replacement, token revocation, expiration, collection and concurrent identical uploads. Inject disk exhaustion, sync failure and crashes before and after publication. Verify no partial tree, dangling reference, duplicate event or lost committed receipt.

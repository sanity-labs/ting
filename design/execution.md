# Executing commands in a space

**Design proposal · 29 December 2026** · [Resource trees](resources.md) · [Queries and results](resource-queries.md) · [Current service](service.md)

**Run a script against one consistent view. Commit automatically if it has persistent effects.** An execution that only reads can finish against its snapshot even if every file it saw has since changed.

These examples describe a proposed server interface. The current binaries do not yet implement `exec`.

## One command, one space

```sh
nuum exec 'rg -n "rotation" /design'
nuum exec 'sed -i "s/Status: draft/Status: approved/" /design/auth.md'
nuum exec --read-only 'sed -n "40,80p" /design/auth.md'
```

There is no `--write` flag or manual commit step. The actor's grants always apply. Optional `--read-only` further restricts an execution, so a caller can run a script with a guarantee that it cannot change space state or send messages.

Use a quoted heredoc to keep expansion on the server. The caller can select a space explicitly when several are joined.

```sh
nuum exec --space uu12345 --message "Publish the review" <<'BASH'
set -e -o pipefail
sed -i 's/Status: draft/Status: ready/' /design/review.md
rg -n 'Status:' /design/review.md |
  nuum send --to /design/review.md --to iam-def23 --tldr "Review ready"
BASH
```

The recipient gets the line from the edited document as the message body. The edit and the message become visible together. If a concurrent edit invalidates the script, neither is published.

## Shell and service boundary

Run a fresh [Bashkit](https://github.com/everruns/bashkit) interpreter in `nuumd` for each request. The lightweight client sends a script and receives a result. Direct CLI and API operations remain available. They call the same Rust service functions as the shell.

- Mount the selected space at `/` through a permission-aware virtual filesystem. Read SQLite text and immutable blob content on demand. Never materialize the whole tree for a script.
- Use familiar shell commands for traversal, pipes, redirection, line selection and editing. Commands such as `rg` and `sed` use Bashkit's supported syntax. Nuum's indexed `search` returns ranked documents and excerpts.
- Register domain operations as [Clap builtins](https://github.com/everruns/bashkit/blob/6c40e6727a9df1724fa8e8a92f6ca245fa2afbc0/crates/bashkit/docs/clap-builtins.md). Share argument definitions, help and [embedded guides](../skills/README.md) with the CLI. Expose a virtual `nuum` with commands such as `send`, `assign` and `track`. Short names can call the same handlers. Pass data through virtual stdin and stdout.
- Bind the space, actor and credential outside the interpreter. Do not expose credentials, identity overrides, admin operations, subprocesses, host files or network access. A shell path cannot select a different space. Resolve [cross-space references](resources.md#a-link-is-passive) in the client before starting a separate request.
- Give each script a private writable `/tmp`, including in read-only executions. Discard it on exit. It creates no revisions or events. Callers can [save output locally](resource-queries.md#large-results) for later use.

### Allow only commands needed for space work

Keep one explicit allowlist in Nuum. A Bashkit upgrade must never silently expose a new command. Apply the same list to ordinary and read-only executions. A token or execution option can only reduce the available authority.

| Purpose | Examples to enable |
| --- | --- |
| Inspect resources | `ls`, `tree`, `find`, `stat`, `cat`, `head`, `tail`, `wc` |
| Process text and pipelines | `rg`, `sed`, `jq`, `sort`, `uniq`, `cut`, `printf`, `read`, `test` |
| Edit the virtual tree | `mkdir`, `cp`, `mv`, `rm` and redirection through the staged filesystem |
| Nuum operations | Approved subcommands of `nuum` and their explicit aliases, subject to the same commit rules |

Enable Bashkit's optional `jq` feature in the daemon and allow the virtual `jq` builtin. Use it to filter JSON inside the space before returning results to the client. For example, list the slugs of available guides.

```sh
nuum skill --json | jq -r '.items[].topic'
```

Exclude unrelated commands even when they have virtual implementations. This includes `curl`, `wget`, `git`, `ssh`, package managers, database consoles and extra language runtimes. Leave optional integrations disabled at build time. Never fall back to a host command or a general host callback.

Bashkit 0.25.0 provides [`builtin_filter` and `shell_features`](https://docs.rs/bashkit/0.25.0/bashkit/struct.BashBuilder.html#method.builtin_filter). The filter covers default builtins. Register custom commands and extensions explicitly, review interpreter-special commands separately and disable unneeded language features. Enforce the allowlist at dispatch, including indirect calls and nested evaluation. If a dispatch path cannot enforce the policy, disable it before exposing scripts. Static script analysis alone cannot enforce this.

Compare the effective command inventory with the reviewed list on upgrades. Generate shell help from that inventory. Test direct and indirect invocation, plus allowed commands with side effects such as `sed -i`. Keep filesystem and domain authorization independent of command names.

### Permissions and limits

Enforce read-only access at the filesystem and service boundaries. Reject changes to space resources through redirection, `sed -i`, renames and domain actions such as `send` even if the script would later undo them. Checking the final diff alone cannot enforce this guarantee.

Bound execution time, commands, memory, filesystem reads, staged bytes, result bytes and concurrent executions. Keep those limits in the Nuum filesystem adapter too. Bashkit's [configuration guide](https://github.com/everruns/bashkit/blob/main/docs/configuration.md) describes the limits a custom filesystem must supply.

## From snapshot to commit

1. **Read.** Borrow a reader connection. Begin a deferred read transaction and read the space's tree revision to establish the snapshot. Keep this view for all resource reads during the script. Record which files, paths and query results the script observes.
2. **Stage.** Put writes in a private copy-on-write overlay. Record intentional moves and domain actions separately. Later commands see earlier changes, including directory listings, glob expansion and searches. Merge staged content with index results so an overwritten or removed file cannot match on its old text.
3. **Finish the script.** On a nonzero final shell status, execution error, cancellation or exceeded limit, discard pending effects. Ordinary shell control flow still works. A non-match handled by an `if` is not a failed script. Use `set -e -o pipefail` when an unhandled command or pipeline failure should stop execution.
4. **Reduce.** Compare the final state of touched resources with their original state. Capture the resulting changes and dependencies, then release the reader. If there are no durable changes or actions, return the output immediately. No writer, revision comparison or edit conflict is needed.
5. **Validate.** For persistent effects, acquire the space writer and start a short `BEGIN IMMEDIATE` transaction. Check the current credential, identity, space state, grants and destination eligibility. Validate the observations below against the current state while holding the writer. A conflict or authorization failure aborts the whole commit.
6. **Publish.** Apply resource changes, revision history, index updates, staged actions and events in the space database. Give them one commit ID, actor, time and optional `--message`. Commit once, then wake [routers](routing.md#routing-and-recovery). Return success only after commit.

The caller receives a successful result, a failure or a conflict. Keep shell output separate from the commit outcome. A printed success line inside a script is provisional. Never automatically rerun a conflicting script. Use a request ID and a durable commit receipt to resolve a lost response without publishing twice.

### Which changes count?

| Script activity | Durable result |
| --- | --- |
| Read a file or write scratch data | None |
| Rewrite a file, then restore the original bytes and metadata | None |
| Create and remove a temporary file or directory | None |
| Rewrite one document twenty times | One new revision if the final content changed |
| Rename a resource with `mv` | A move preserving its ID, history and trackers |
| Send two messages without changing any files | Two distinct messages in one commit |

A tool's internal file operations can obscure its intent. Bashkit's [in-place sed implementation](https://github.com/everruns/bashkit/blob/6c40e6727a9df1724fa8e8a92f6ca245fa2afbc0/crates/bashkit/src/builtins/sed/mod.rs) replaces a file through a temporary rename. An in-place edit must preserve the original resource ID and produce no temporary resources, headstones or intermediate events. A deliberate delete and recreation at the same path changes identity. Record the distinction in the adapter or command handler. A comparison of paths and bytes alone cannot recover it.

A staged send resolves its targets to IDs in the script's view. Preserve the order of distinct domain actions. If a target disappears before publication, reject the operation rather than silently retargeting it to another object at that path.

## Conflict detection

Validate dependencies **only when committing persistent effects**. A send or assignment counts even when the filesystem diff is empty. A read can still fail for an ordinary reason such as lost authority or a timeout.

```sh
nuum exec 'if rg -q "^Status: approved$" /design/auth.md; then
  nuum complete /tasks/review.task
fi'
```

If approval is withdrawn while the script runs, the task must stay open. The changed document matters even though the script only wrote to the task. If the condition was false and nothing was staged, return normally.

Use a monotonically increasing resource-tree revision per space as a fast check. Advance it for committed tree changes. Ordinary messages do not advance it. An unchanged revision skips tree comparisons. Always check permissions and any dependencies outside that counter. A changed counter alone is insufficient evidence of a conflict.

| Observation | Validate before committing |
| --- | --- |
| Existing resource read or overwritten | Original ID and revision, including a write that never read the old bytes |
| Path lookup | The binding between path and ID, including moves of ancestors and replacement at the same path |
| Missing path or new destination | The observed absence still holds |
| Listing, glob, `find`, `rg` or ranked search | Relevant membership, content, ordering and counts, including newly matching resources |
| Domain operation | Relevant state, destination IDs and eligibility under current grants |

Record base observations separately from the script's own writes. For a query, retain enough scope and predicate information to detect a matching insertion even if the original result was empty. Compare against the same staged view and fixed time cutoff. Use directory revisions or changed paths to narrow rechecks. If a broad observation cannot be validated within budget, fail closed and identify the affected scope. Unrelated edits should normally proceed.

Report all detected conflicts the caller may still inspect, in one response. Include the path, kind of change, expected and actual revisions, and actor and time when visible. Return machine-readable details alongside a compact diagnostic. Never disclose newly inaccessible resources.

```text
Conflict. No changes committed.
  /design/auth.md       modified   r14 → r15   Luca
  /tasks/review.task    moved      → /tasks/archive/review.task
Discarded 1 edit and 1 message.
```

## SQLite and storage boundaries

The [current pool](../server/src/workers.rs) serializes jobs on a single connection per database. Keep one writer per space and add a bounded set of independent readers. [SQLite WAL](https://www.sqlite.org/wal.html) allows a writer to commit while readers use older snapshots. Limit reader lifetimes so long scripts cannot indefinitely delay checkpointing. Release the read transaction before opening the write transaction to avoid [stale snapshot promotion](https://www.sqlite.org/isolation.html).

The atomic boundary is one space database. Prepare immutable binary content before publication, pin content needed by live snapshots and reclaim unreferenced blobs after failed commits. Use the database transaction to publish references. The shared registry, actor inboxes and remote servers are outside that transaction.

Initially expose only mutations that can commit in this boundary. Registry-backed operations such as today's subscription changes require a durable coordination design before they can join a script. Do not call a separately committing HTTP endpoint from a builtin. Coordinate live authorization checks with revocation through the commit boundary.

## Evidence and implementation checks

A disposable Bashkit 0.25.0 probe used an in-memory filesystem and a mock Clap command. An in-place edit followed by `rg` piped the updated line into the command. A failed script retained writes in a plain virtual filesystem. Repeating the experiment with an [overlay](https://github.com/everruns/bashkit/blob/6c40e6727a9df1724fa8e8a92f6ca245fa2afbc0/crates/bashkit/src/fs/overlay.rs) isolated the edit and a move from the base. The probe did not implement a Nuum commit.

Before enabling mutations, test these cases against real space storage.

- Hold a reader open across another commit. Its two reads agree and it returns without a conflict. Repeat with a net-zero edit.
- Race two independent edits and then two edits to the same file. Both independent edits succeed. Only one competing edit succeeds.
- Change two files read by a script that only sends a message. Report both conflicts and deliver nothing. Repeat with a newly matching file in a formerly empty glob.
- Run `sed -i` and an explicit move, then force a failure. Repeat successfully and verify stable IDs, one revision per changed file and no temporary events.
- Check that `curl`, `git` and an unlisted builtin are unavailable directly, through a computed command name and inside a pipeline. Confirm that a newly added upstream command remains disabled.
- Verify read-only enforcement for redirection and domain actions. Revoke a token before commit and check that no effect escapes.
- Lose a successful response and retry the same request ID. Verify a single commit and one delivery per intended message and recipient.

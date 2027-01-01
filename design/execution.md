# Executing commands in a ting

**Execution design · 29 December 2026** · [Resource trees](resources.md) · [Indexed search](resources.md#indexed-search) · [Current service](service.md)

**Run a script against one consistent view. Commit automatically if it has persistent effects.** An execution that only reads can finish against its snapshot even if every file it saw has since changed.

See [the embedded guide](../skills/topics/resources.md) for runnable examples. The daemon pins the [Sanity Labs Bashkit fork](https://github.com/sanity-labs/bashkit/tree/047276771fb4fc8af447a0f088dafc9e00c3293d) for segmented file reads. It allows five seconds and 2,000 commands per script, with 1 MiB stdout and 128 KiB stderr limits.

For [automation handlers](automation/execution.md), this transaction applies to one local step. A Decision or custodian call ends that step. Each tool invocation and resumed Python step gets a fresh view. Manual shell scripts remain synchronous.

## One execution, one ting

```sh
ting exec 'rg -n "rotation" /design'
ting exec 'sed -i "s/Status: draft/Status: approved/" /design/auth.md'
ting exec --read-only 'sed -n "40,80p" /design/auth.md'
```

There is no `--write` flag or manual commit step. The actor's grants always apply. Optional `--read-only` further restricts an execution, so a caller can run a script with a guarantee that it cannot change ting state or send messages.

Use a quoted heredoc to keep expansion on the server. The caller can select a ting explicitly when several are joined.

```sh
ting exec --in t-12345 --message "Publish the review" <<'BASH'
set -e -o pipefail
sed -i 's/Status: draft/Status: ready/' /design/review.md
rg -n 'Status:' /design/review.md |
  ting send --to /design/review.md --to iam-def23 --tldr "Review ready"
BASH
```

The recipient gets the line from the edited document as the message body. The edit and the message become visible together. If a concurrent edit invalidates the script, neither is published.

## Shell and service boundary

Run a fresh [Bashkit](https://github.com/everruns/bashkit) interpreter in `tingd` for each request. The lightweight client sends a script and receives a result. Inside the script, use Unix commands for files and a single virtual `ting` command for service operations.

```sh
ting exec --read-only <<'BASH'
cd /design || exit 1
ls -la
sed -n '40,80p' auth.md
ting meta /design/auth.md
ting search 'rotation' '/design/**'
BASH
```

- Mount the selected ting at `/` through a permission-aware virtual filesystem. Read [text files](resources.md#text-files-in-sqlite) from the ting database on demand. Never materialize the whole tree for a script.
- Let each Unix utility handle its own arguments, traversal and output using Bashkit's supported syntax. Use `find` for names, `rg` for matching lines and [`ting search`](resources.md#indexed-search) for indexed content and metadata.
- Register `ting` as a [Clap builtin](https://github.com/everruns/bashkit/blob/6c40e6727a9df1724fa8e8a92f6ca245fa2afbc0/crates/bashkit/docs/clap-builtins.md). Keep service verbs under `ting`, including `ting send` and `ting workflow start`. Share argument definitions, help and [embedded guides](../skills/README.md) with the host CLI. Shell `ting --help` lists only available subcommands. Direct CLI, API and shell operations call the same Rust service functions.
- Bind the ting, actor and credential outside the interpreter. Neither shell paths nor virtual `ting` arguments can switch tings. Resolve [cross-ting references](resources.md#a-link-is-passive) on the host before starting a separate request.
- Keep connector control, [client transfers with `ting cp`](resources.md#copying-between-hosts-and-tings), token administration and nested `ting exec` outside the shell. Never expose credentials, identity overrides, subprocesses, host files or network access.

Add new `ting` commands to [`Shared`](../skills/src/command.rs) by default. Both dispatchers match that enum, so the compiler checks that each handles the new command. Use [`Cmd`](../client/src/cli.rs) for host-only operations and `Builtin` for exec-only operations. Record exceptions in the `command_availability` test. For a command with different capabilities, share the common arguments. For example, both forms of `feed` use `Subscription`, while only the host can poll the actor's feed across tings.

Connected services use the host CLI for `ting commands`, `ting run` and `ting lookup`.
Calling an external program can start work outside the shell transaction.
The caller and provider guides remain readable through `ting skill` in either context.

### What a script can observe

Use the existing tree and its SQLite read transaction for service reads. Resource lookups, search, workflow filters, subscriptions and model role previews include earlier edits in the script. A new subscription has no creation time until commit. History, messages, message counts and events cover committed activity only. A provisional send receipt can be used in the script before its message appears in the ledger.

The actor registry, provider catalogue and delivery database are separate from the tree snapshot. `status` and `list actors` describe the current ting. A direct `exec` can read the actor's saved deliveries for this ting without routing, waiting or advancing a cursor. Delivery can lag publication. Model tool shells cannot read the caller's personal feed or private subscription list. Provider refresh, feed polling and cross-ting queries belong on the host.

### Output and redirection

Send results to stdout and diagnostics to stderr. The location of a redirect determines where the bytes go.

```sh
# Save the result on the host for later turns.
ting search 'rotation' '/projects/**' > findings.txt
sed -n '80,120p' findings.txt

# Limit output before it crosses the network.
ting exec --read-only 'tree -L 2 /projects | head -n 40'

# Stage an ordinary file in the ting.
ting exec 'ting search "rotation" /projects > /reports/rotation.txt'
```

Within a script, `/tmp` is private, writable scratch ting even in read-only mode. Discard it on exit without revisions or events. Redirecting to an ordinary ting path requires write access and stages an edit. Defer server-managed `/.tmp` results until clients need reuse across requests.

Keep pipelines and redirected output free of display cutoffs and preview banners. If a hard limit interrupts a result, report incomplete output on stderr and return a nonzero status. The [feed](routing.md#one-ledger-across-tings) keeps its own paging contract.

### Allow only commands needed for ting work

Keep one explicit allowlist in Ting. A Bashkit upgrade must never silently expose a new command. Apply the same list to ordinary and read-only executions. A token or execution option can only reduce the available authority.

| Purpose | Examples to enable |
| --- | --- |
| Inspect resources | `ls`, `tree`, `find`, `stat`, `cat`, `head`, `tail`, `wc` |
| Process text and pipelines | `rg`, `sed`, `jq`, `sort`, `uniq`, `cut`, `printf`, `read`, `test` |
| Edit the virtual tree | `mkdir`, `cp`, `mv`, `rm` and redirection through the staged filesystem |
| Python subset | `monty` for scripts, `python` and `python3` for guidance only |
| Ting operations | Approved subcommands of `ting`, subject to the same commit rules |

Enable Bashkit's optional `jq` feature in the daemon and allow the virtual `jq` builtin. Use it to filter JSON inside the ting before returning results to the client. For example, list the slugs of available guides.

```sh
ting skill --json | jq -r '.items[].topic'
```

Enable the pinned fork's experimental `python` feature and register its interpreter as [`monty`](../skills/topics/monty.md). The daemon opts into in-process execution when it builds the shell. Install Bashkit's metered allocator and set a 32 MiB budget per invocation within the shell deadline. Use the shell filesystem and exported shell variables. Keep filesystem imports disabled. A typed callback supplies file arguments as `argv`. Only [automations](automations.md) expose the scoped event and action bindings. Both `python` and `python3` point to `monty` on stderr and exit 127 without running code.

Exclude unrelated commands even when they have virtual implementations. This includes `curl`, `wget`, `git`, `ssh`, package managers, database consoles and extra language runtimes. Leave optional integrations disabled at build time. Never fall back to a host command or a general host callback.

Bashkit provides [`builtin_filter` and `shell_features`](https://github.com/sanity-labs/bashkit/blob/047276771fb4fc8af447a0f088dafc9e00c3293d/crates/bashkit/src/lib.rs). The filter covers default builtins. Register custom commands and extensions explicitly, review interpreter-special commands separately and disable unneeded language features. Enforce the allowlist at dispatch, including indirect calls and nested evaluation. If a dispatch path cannot enforce the policy, disable it before exposing scripts. Static script analysis alone cannot enforce this.

Compare the effective command inventory with the reviewed list on upgrades. Generate shell help from that inventory. Test direct and indirect invocation, plus allowed commands with side effects such as `sed -i`. Keep filesystem and domain authorization independent of command names.

### Permissions and limits

Enforce read-only access at the filesystem and service boundaries. Reject changes to ting resources through redirection, `sed -i`, renames and domain actions such as `ting send` even if the script would later undo them. Checking the final diff alone cannot enforce this guarantee.

Bound execution time, commands, memory, filesystem reads, staged bytes, result bytes and concurrent executions. Keep those limits in the Ting filesystem adapter too. Bashkit's [configuration guide](https://github.com/everruns/bashkit/blob/main/docs/configuration.md) describes the limits a custom filesystem must supply.

The [large file layer](large-files.md#shell-search-and-history) keeps these execution budgets. Tree operations can use immutable content references while raw transfers stream outside the interpreter.

## From snapshot to commit

1. **Read.** Borrow a reader connection. Begin a deferred read transaction and read the ting's tree revision to establish the snapshot. Keep this view for all resource reads during the script. Record which files, paths and query results the script observes.
2. **Stage.** Put writes in a private copy-on-write overlay. Record intentional moves and domain actions separately. Later commands see earlier changes, including directory listings, glob expansion and searches. Merge staged content with index results so an overwritten or removed file cannot match on its old text.
3. **Finish the script.** On a nonzero final shell status, execution error, cancellation or exceeded limit, discard pending effects. Ordinary shell control flow still works. A non-match handled by an `if` is not a failed script. Use `set -e -o pipefail` when an unhandled command or pipeline failure should stop execution.
4. **Reduce.** Compare the final state of touched resources with their original state. Apply the [inline storage threshold](resources.md#text-files-in-sqlite) on the final bytes of every new or changed persistent file, including appends, redirects and moves from scratch. Capture the resulting changes and dependencies, then release the reader. If there are no durable changes or actions, return the output immediately. No writer, revision comparison or edit conflict is needed.
5. **Validate.** For persistent effects, acquire the ting writer and start a short `BEGIN IMMEDIATE` transaction. Check the current credential, identity, ting state, grants and destination eligibility. Validate the observations below against the current state while holding the writer. A conflict or authorization failure aborts the whole commit.
6. **Publish.** Apply resource changes, revision history, index updates, staged actions and events in the ting database. Give them one commit ID, actor, time and optional `--message`. Return the [ting version](resources.md#ting-versions-and-incremental-review) as `version` for durable tree changes. Within the script, staged resources have a null `revision` until the writer assigns it. Commit once, then wake [routers](routing.md#routing-and-recovery). Return success only after commit.

The caller receives a successful result, a failure or a conflict. Keep shell output separate from the commit outcome. A printed success line inside a script is provisional. Never automatically rerun a conflicting script. Use a request ID and a durable commit receipt to resolve a lost response without publishing twice.

### Which changes count?

| Script activity | Durable result |
| --- | --- |
| Read a file or write scratch data | None |
| Rewrite a file, then restore the original bytes with no other actions | None |
| Create and remove a temporary file or directory | None |
| Rewrite one document twenty times | One new revision if the final content changed |
| Copy with `cp` to a new path | A fresh resource with its own ID and metadata |
| Copy with `cp` over an existing file | Update destination content while preserving its ID and metadata |
| Rename a resource with `mv` | A move preserving its ID, metadata, history and direct subscribers |
| Assign a file or directory with `ting workflow start` | A [workflow](workflows.md) and an event, with no content write |
| Send two messages without changing any files | Two distinct messages in one commit |

A tool's internal file operations can obscure its intent. Bashkit's [in-place sed implementation](https://github.com/everruns/bashkit/blob/6c40e6727a9df1724fa8e8a92f6ca245fa2afbc0/crates/bashkit/src/builtins/sed/mod.rs) replaces a file through a temporary rename. An in-place edit must preserve the original resource ID and produce no temporary resources, headstones or intermediate events. A deliberate delete and recreation at the same path changes identity. The adapter uses Bashkit's direct-replacement fallback for its reserved sed temporary names. A comparison of paths and bytes alone cannot recover it.

A staged send resolves its targets to IDs in the script's view. Preserve the order of distinct domain actions. If a target disappears before publication, reject the operation rather than silently retargeting it to another object at that path.

## Conflict detection

Validate dependencies **only when committing persistent effects**. A send or assignment counts even when the filesystem diff is empty. A read can still fail for an ordinary reason such as lost authority or a timeout.

```sh
ting exec 'if rg -q "^Status: approved$" /design/auth.md; then
  ting workflow update wf-abc123xy --state in-progress:completed
fi'
```

If approval is withdrawn while the script runs, the task must stay open. The changed document matters even though the script only wrote to the task. If the condition was false and nothing was staged, return normally.

Use a monotonically increasing resource-tree revision per ting as a fast check. Advance it for committed tree changes. Ordinary messages do not advance it. An unchanged revision skips tree comparisons. Always check permissions and any dependencies outside that counter. A changed counter alone is insufficient evidence of a conflict.

| Observation | Validate before committing |
| --- | --- |
| Existing resource read or overwritten | Original ID and revision, including a write that never read the old bytes |
| Path lookup | The binding between path and ID, including moves of ancestors and replacement at the same path |
| Missing path or new destination | The observed absence still holds |
| Listing, glob, `find`, `rg` or ranked search | Relevant membership, content, ordering and counts, including newly matching resources |
| Domain operation | Relevant state, destination IDs and eligibility under current grants |

Record base observations separately from the script's own writes. For a query, retain enough scope and predicate information to detect a matching insertion even if the original result was empty. Compare against the same staged view and fixed time cutoff. Use directory revisions or changed paths to narrow rechecks. If a broad observation cannot be validated within budget, fail closed and identify the affected scope. Direct file edits validate only their dependencies. Search currently validates its whole scope conservatively. An unrelated change inside that scope can cause a conflict. Reads of subscription metadata also validate the ting subscription sequence. Matching by stable ID observes its path. History queries observe the entire tree. Message and event queries and message counts conservatively validate the ting's event sequence, so even an unrelated new event can require a retry.

Report all detected conflicts the caller may still inspect, in one response. Include the path, kind of change, expected and actual revisions, and actor and time when visible. Return machine-readable details alongside a compact diagnostic. Never disclose newly inaccessible resources.

```text
Conflict. No changes committed.
  /design/auth.md       modified   r14 → r15   Luca
  /tasks/review.task    moved      → /tasks/archive/review.task
Discarded 1 edit and 1 message.
```

## SQLite and storage boundaries

The [writer pool](../server/src/workers.rs) serializes commits per ting. Executions open independent read-only connections within the server's dispatch limit. [SQLite WAL](https://www.sqlite.org/wal.html) allows a writer to commit while readers use older snapshots. Limit reader lifetimes so long scripts cannot indefinitely delay checkpointing. Release the read transaction before opening the write transaction to avoid [stale snapshot promotion](https://www.sqlite.org/isolation.html).

The atomic boundary is one ting database. The same SQLite transaction publishes inline bytes and durable blob references, revisions, metadata, index entries and events. The shared registry, actor feeds and remote servers are outside that transaction.

Stage resource subscriptions in the ting database alongside edits and sends. Keep registry-backed changes such as joining and leaving a ting on the host. Do not call a separately committing HTTP endpoint from a builtin. Coordinate live authorization checks with revocation through the commit boundary.

## Evidence and implementation checks

A disposable Bashkit 0.25.0 probe used an in-memory filesystem and a mock Clap command. An in-place edit followed by `rg` piped the updated line into the command. A failed script retained writes in a plain virtual filesystem. Repeating the experiment with an [overlay](https://github.com/everruns/bashkit/blob/6c40e6727a9df1724fa8e8a92f6ca245fa2afbc0/crates/bashkit/src/fs/overlay.rs) isolated the edit and a move from the base. The probe did not implement a Ting commit.

The [storage tests](../server/src/tree/tests.rs) and [end-to-end suite](../tests/e2e.py) cover the implementation. Keep checking these cases as the shell evolves.

- Compare a search run on the host with the same `ting search` inside the shell. Check that shell help lists only permitted operations and that a qualified reference cannot escape the selected ting.
- Redirect output locally, to scratch and to a ting path. Only the ting path creates a revision. Force an output limit and verify a nonzero status and no commit.
- Stage a message and append one byte to a 64 KiB file. Check that the file becomes a blob, the index drops its old content and the message commits. Exceed the read budget in a second script and verify rollback.
- Hold a reader open across another commit. Its two reads agree and it returns without a conflict. Repeat with a net-zero edit.
- Race two independent edits and then two edits to the same file. Both independent edits succeed. Only one competing edit succeeds.
- Change two files read by a script that only sends a message. Report both conflicts and deliver nothing. Repeat with a newly matching file in a formerly empty glob.
- Run `sed -i` and an explicit move, then force a failure. Repeat successfully and verify stable IDs, one revision per changed file and no temporary events.
- Check that `curl`, `git` and an unlisted builtin are unavailable directly, through a computed command name and inside a pipeline. Confirm that a newly added upstream command remains disabled.
- Verify read-only enforcement for redirection and domain actions. Revoke a token before commit and check that no effect escapes.
- Lose a successful response and retry the same request ID. Verify a single commit and one delivery per intended message and recipient.

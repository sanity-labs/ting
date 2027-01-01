# Durable execution for scripts

Draft · [Overview](README.md) · [Current snapshot model](../execution.md) · [Custodian recovery](custodians.md)

**Every async operation ends the current transaction.** This rule applies to all scripts. A manual script, scheduled handler and event handler use the same semantics. It covers Decisions, custodians and any future HTTP operation, even when a cached answer is available.

A run is one invocation. A step is the stretch of local execution between two async calls, or between an endpoint of the run and the nearest call. A script with no async calls is a single step.

## An observable example

```python
from pathlib import Path
from ting import decision

notice = Path("/notice.md").read_text()
Path("/review/input").write_text("ready")
answer = decision(
    questions={"clear": {"type": "binary", "instructions": "Is the notice unambiguous?"}},
    state=notice,
)
Path("/review/result").write_text(str(answer.answers["clear"].probability))
raise RuntimeError("failed after the decision")
```

Assume the notice and review folder exist. The first file becomes visible before the model receives the request. The second write rolls back. The decision and the first commit remain in history. A caller seeing the failure can tell which effects survived.

## From a call to a return

1. **Reach the call.** Evaluate arguments locally and validate the request. An invalid call fails before dispatch. Capture the suspended interpreter, immutable arguments, run identity and current call position.
2. **Commit the boundary.** Validate reads, authority, engine interval where applicable, and approved code. Publish staged effects, a checkpoint and a pending operation together in one ting transaction. If saving the interpreter fails, publish nothing from this step.
3. **Release the worker.** Drop the reader, writer, execution slot and in-memory interpreter. Schedule the operation independently. Dispatch only a committed request, after rechecking authority.
4. **Record the outcome.** Attach one result or exception to the operation and mark its parent ready in the same transaction. Accept a completion only for the current attempt. Retain late outcomes for diagnosis without reactivating cancelled work.
5. **Resume.** Load trusted interpreter state, validate the actor and authorization again, open a fresh snapshot and supply the recorded value or exception. The next successful boundary or final commit advances progress exactly once. Retain the previous checkpoint until then.

The script's ordinary Python locals survive. An earlier read describes the old world. Recheck relevant resource revisions explicitly before a later edit. Reopen files after suspension. Reject suspension with unsupported live handles or uncheckpointable host state before committing. Define scratch files, shell variables and pending output as part of the enclosing execution contract.

## Failure and recovery

| Interruption | Recovery |
| --- | --- |
| Before the boundary commits | No operation exists. Reattempt only the current step under the caller's retry policy |
| After commit, before dispatch | Claim the recorded pending operation |
| Inference failed transiently | Persist the next attempt time and yield the worker. Recheck authorization and eligibility before every attempt |
| Inference reply lost during restart | Repeat inference from the checkpoint. A provider may bill twice. Only a saved reply can issue tools |
| Provider might have accepted an irreversible request | Resolve by request ID or provider receipt where possible. Otherwise show an uncertain outcome and require an explicit retry decision for irreversible effects |
| After recording a result, before the next commit | Replay local execution from the checkpoint with that same result |
| A concurrent edit invalidates a resumed step | Discard that step. Retry from its starting checkpoint if allowed. Earlier missions do not run again |
| Authorization changes or the engine stops | Block further dispatch and commits, record interrupted work and leave earlier effects visible |
| An upgrade cannot load the interpreter | Keep the checkpoint, explain the version mismatch and offer recovery with a compatible runtime |

Give each call a durable key within its run, based on the committed step position. Two calls on the same line in a loop are distinct. Use leases with attempt identifiers to reject stale worker writes. An exactly-once Ting commit cannot guarantee exactly-once provider billing. Record transport attempts and any uncertainty.

For a manually started run, retain the original caller and credential reference across checkpoints. Enforce its expiry, restrictions and membership on every dispatch and commit. Resolve and pin the prompt revision and [eligible model routes](models.md) for a manual call at its boundary. Once a route starts a mission, restore that same route on resume. A provider change requires an explicit recovery choice.

Keep today's automatic conflict retries for local automation work, scoped to each step. Manual scripts retain explicit conflict reporting. Report the last committed step and a stable run reference. Distinguish resumable provider outages from a final error delivered to Python. A final unhandled exception ends the run.

## Host requirements

[Monty's dump format](https://github.com/sanity-labs/bashkit/blob/047276771fb4fc8af447a0f088dafc9e00c3293d/crates/bashkit-monty/src/dump_format.rs) can store suspended interpreter state. [Bashkit's current adapter](https://github.com/sanity-labs/bashkit/blob/047276771fb4fc8af447a0f088dafc9e00c3293d/crates/bashkit/src/builtins/python.rs#L691) waits inline under the Python deadline. Expose the suspension to Ting. Store versioned checkpoints in protected internal storage and load only server-produced state. Include upgrade compatibility and restore tests in release planning.

Monty's dump alone cannot resume an enclosing Bashkit pipeline. For a first implementation, support handlers and standalone manual Monty calls. Reject async calls inside unsupported command compositions before the first boundary, with a specific error. Keep designing toward resumable enclosing scripts. A local shell command remains atomic. An async shell command such as `decide` requires the entire invocation to be read-only with respect to shared state. Reject staged changes and recognizable literal writes before dispatch. For dynamic commands, cancel Bashkit on the first attempted shared effect. Report the name of the async command and tell the caller to use a separate exec for changes. Release the snapshot during the wait and check for intervening edits before resuming. Keep shared writes disabled for the rest of the invocation. Private scratch space remains available. A read-only custodian invocation records only the observation and checkpoint. Dry runs use fixtures or stop at the pending call and describe it.

For manual execution, we propose returning a stable run reference at the first suspension. A CLI can follow until completion or reconnect later. Use an initial request ID so a lost reply never requires blind resubmission. Disconnecting a viewer does not cancel work.

### Interpreter choices on this branch

Ting registers a Bashkit builtin backed by the exact Monty revision in Bashkit. The builtin yields to the scheduler at the external call and returns a versioned dump. Resume imports the stored answer or exception directly at the saved Python frame, including when a loop invokes the same line repeatedly. Only the server may supply these bytes. Before upgrading Monty, test restore against a dump from the previous release.

Monty's process-wide metering hooks accept one driver. Shell scripts and handlers therefore share the driver in `server/src/tree/monty.rs`. Bashkit still supplies shell budgets, command isolation, the current directory and the scoped virtual filesystem. The server forwards allocations to the system allocator and counts live bytes on the executing thread during synchronous Monty work. The accounting window closes before an asynchronous filesystem call. Each step has a five-second deadline and a 32 MiB interpreter allowance. The operation request is limited to 1 MiB before resolving attachments, and a checkpoint to 32 MiB.

A new step has a fresh scratch directory, output buffer and snapshot. A Monty file handle records a virtual path, mode and offset. It holds no database reader or host file descriptor. Close handles before suspending, then reopen and recheck content before writing. The transaction clock remains fixed within a step. Python locals retain values from earlier steps.

The adapter currently accepts suspension from handler invocations. A shell without a durable run rejects an async call and invalidates the whole transaction, even when the shell catches the failed command. Supporting standalone manual invocation also requires durable caller and credential records.

## Accounting

Meter active local execution separately from time waiting. Each tool call obeys ordinary shell budgets. Measure model usage, cumulative work, queue time, elapsed time and compactions per mission and run. Keep a small protected recovery record independent of expiring diagnostics. Finished runs release interpreter state. Retain receipts and causal links as required for deduplication and attribution.

An operation belongs to its parent run. A continuation, model turn or tool call consumes work but does not create a new triggering event by itself. Real published effects can trigger downstream runs under the same causal root. See [bulk edits](custodians.md) for the resulting pressure on today's loop protection.

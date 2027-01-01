# Give Decision providers time to answer

Proposal based on `main` at `944200b` · [File scoring contract](file-scoring.md) · [Shell discovery and editing](shell.md)

**Keep five seconds for active shell execution. Account for time waiting on asynchronous operations separately.** Start with `decide`. Make the mechanism reusable by future read-only host calls.

## Implementation and judgment calls

The implementation keeps the pinned Bashkit and parks its interpreter on a private current-thread Tokio runtime during provider waits. No sibling pipeline stage can run there while it is parked. A server-side watchdog signals cooperative cancellation during active execution. The driver also checks the remaining cumulative budget at every boundary. Bashkit retains a finite wall-clock guard covering the caller's full allowance. Durable Monty handlers keep their existing limits.

- Manual exec counts admission time against the exchange. The CLI sends its current timeout in `X-Ting-Exec-Timeout-Ms`. The server reserves five seconds for completion and caps the exchange at the existing 40 seconds. Older clients get the same default. A disconnect stops pending provider work.
- Answers stop research at the original deadline and retain the reporting grace. Background scoring uses the existing 90-second HTTP attempt limit. The outer guard allows each of 64 sequential scores its four attempts and three backoffs. A longer requested backoff than one request timeout is surfaced to the agent.
- Four manual scans can be pending. Admission is immediate or returns a tool error. This leaves capacity in the eight-shell pool for other work. The caller still owns a blocking task, connection and permit. Releasing and reacquiring permits would require a separate scheduler and is deferred. Background missions keep their existing independent worker limit.
- A rolling window of four stores each answer at its original index. Retries recheck authority and run per score. A periodic recheck during slow calls detects revocation or stop. The custodian tool receipt records active and waiting milliseconds, planned and received scores and total attempts. Failed scans return no fabricated probabilities.

The following diagnosis describes the original baseline and proposal.

## What times out

In the historian replay, 106 of the 205 failed tool calls were Decision timeouts. A file and a statement are one binary request. Relevance adds another request per file. [The dispatcher](../server/src/tree/decide_shell.rs) sends groups of at most four. The slowest member of a group gates the next group. Retries and subsequent `decide` invocations spend the same five seconds.

The historian example selected three paths and two statements. That is six requests. Of 63 calls requesting a three-line slice and two statements, 18 timed out. Three of 63 requesting the same width and one statement timed out. Those are observational counts. Payloads and load varied. The receipts do not distinguish provider queuing, generation, transport and retry latency.

### Controlled reproduction

A disposable loopback provider delayed each answer by 2.65 seconds. The same three tiny files were scored through the real HTTP exec endpoint. No external inference was involved.

| Shell timer | Ting timer | Scores | Result |
| --- | --- | ---: | --- |
| 5 s | 5 s | 3 | Success in 2.70 s |
| 5 s | 5 s | 6 | Decision timeout at 5.07 s |
| 5 s | 15 s | 6 | Bashkit had invalidated the pending host call when Ting resumed at 5.38 s |
| 15 s | 15 s | 6 | Six scores in 5.38 s |

The six requests arrived in two waves, four around 0.07 seconds and two around 2.72 seconds. The 15-second variants are diagnostic controls only. A blanket increase would also extend local shell execution.

## Current boundaries

- [Ting](../server/src/tree/shell/host.rs) starts an absolute five-second deadline before the first command. [Bashkit](../server/src/tree/shell.rs) has an independent five-second execution budget. Its host-call driver deliberately counts suspended time. Changing only one timer cannot work.
- Before dispatch, Ting rejects conflicting persistent effects, marks the entire exec read-only, copies the evidence and closes the SQLite read transaction with `ROLLBACK`. The tree mutex is released before inference. The session still owns its connection, buffers, execution state and a blocking task. At resume, `BEGIN` and a head check reject intervening tree changes. A concurrent edit completed in 35 ms while the provider waited. A separate unrelated write also completed and invalidated the pending result.
- Manual exec currently occupies one of eight shell permits and one of 32 dispatch permits throughout the request. Custodian operations use a separate pool of eight. A long provider wait still competes for capacity. [Answer](../server/src/tree/automation/calls/answer.rs) has a caller budget plus a 15-second reporting grace period. Its current inference cancellation does not automatically wrap a blocking tool execution.
- The [Decision transport](../server/src/tree/automation/calls/decision.rs) already allows 90 seconds per request. The CLI normally caps one JSON exchange at 40 seconds within a 95-second one-shot retry budget. Chat's 30-minute timeout does not control scoring. Monty's typed `decision()` already uses a separate durable path.
- [Input limits](../decide/src/lib.rs) are 16 globs, 32 files per command, 64 KiB per file, eight scores per file and 64 scores per exec. These bound resource use and disclosure. Three replay errors hit the score cap. Two hit the old single-command guard which main has since removed.

## Proposed contract

1. **Separate active time and waiting time.** Add an opt-in mode in the Bashkit fork for a host to exclude a suspended wait from the active clock. Reuse its existing terminal input-wait accounting across both the execution watchdog and internal elapsed-time checks. A custom timer alone misses those checks. Preserve today's default behavior for other users. Exclude only intervals when the interpreter is genuinely waiting. Parallel pipeline stages doing local work must keep consuming budget. A second host call must never reset the active budget.
2. **Use the caller's deadline.** For background custodians honor the existing 90-second Decision request timeout per attempt and bounded transient retry policy. Let a progressing multi-group scan finish. Keep the total number of requests bounded and respond to stop, shutdown and revocation. For foreground `ting answer`, pass the remaining research time and disconnect signal into the tool so it can finish reporting within grace. For manual `ting exec`, pass a deadline that fits the CLI's actual remaining exchange budget, with time for the response. Keep compatibility with existing clients. A longer explicit wait must extend the client and server together. Never restart a whole scan automatically because a tool failed.
3. **Bound occupancy.** Start with a bounded Decision admission pool and instrument admission time. For longer waits, park the in-process shell handle in an async task. Release ordinary execution capacity while parked and reacquire it before resuming. Preserve the order of admission and avoid holding a scarce permit while queued for another. Cover manual exec, the answer agent and the custodian separately. Keep a cap on suspended session memory. The shell continuation is process-local. A crash during an unacknowledged pipeline must preserve the interruption marker and surface the uncertain outcome to the agent.
4. **Keep transaction and authority checks.** Preserve whole-exec read-only enforcement, the existing read-set guard, pinned destinations, checks before dispatch and retry, and final authorization. Reject a stale tree on resume. Measure how often unrelated edits cause conflicts before considering more granular validation. Do not combine stale reads with a new snapshot silently.
5. **Improve throughput after measuring.** Compare group barriers with a rolling window of four independent requests. Preserve output order by original index. Recheck authority before starting more work and keep retries local to the failed score. Validate against a slow outlier and short requests. Keep one question per score until model equivalence is established. Do not change the file, byte or score limits in the timing experiment.
6. **Make results actionable.** Record elapsed local time, provider wait, queue time, number of planned and returned scores, attempt count and timeout cause without recording evidence text or credentials in diagnostics. Distinguish shell exhaustion, caller cancellation, provider timeout and stale snapshot. A timed-out request may already have reached the provider. Missing scores are unknown, never zero. Return errors to the agent for recovery.

## Tests before rollout

- Delay a single response beyond five seconds and test six scores in two waves. Both should finish for a custodian. Exercise two sequential commands and an ordinary local script that exhausts the active budget.
- Ensure a second command cannot obtain a new five seconds of local work. Check local progress concurrent with a waiting pipeline. Stop a mission during a wait and verify prompt release of capacity.
- Retain the concurrent edit, read-only block, interrupted second command, per-score retry, grant revocation and answer deadline tests. A crash must never replay an uncertain tool automatically.
- Saturate pending scans, verify independent interactive requests and delivery continue, then check for leaked permits. Run the repository benchmark on an idle host for changes to server routing, authorization, storage or delivery.
- Compare completion, latency and conflicts against identical synthetic workloads and a fixed subset of the historian. Change one variable at a time. Avoid trading timeouts for stale reads or repeated provider calls.

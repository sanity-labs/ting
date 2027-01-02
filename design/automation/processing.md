# Processing collections in Ting

**Schema 19 · 2 January 2027.** See the [embedded guide](../../skills/topics/automation-events.md) for the concise API and the [upgrade guide](../../docs/updating-tingd.md) for rollout.

## Choose a trigger

| Trigger | Responsibility | Example |
| --- | --- | --- |
| `@process` | Maintain coverage of an existing and growing collection | Synthesize channel messages into project memory, including correspondence from before installation |
| `@subscribe` | React once per matching event while enabled | When an issue is created, start a workflow and assign the maintainer to triage it |
| `@schedule` | Act at a particular time | Every Monday, review unresolved issues |

Lead with processing for knowledge work. The declaration selects outstanding inputs, groups them, and decides when to invoke the function. The function decides what the work means. Use a subscription when every transition matters. Installing a triage rule should leave old issues alone. A schedule has its own missed-occurrence policy.

All three use the automation IAM, reviewed grants, Monty, Decisions, custodians and [durable execution](execution.md). The automation file remains the channel for failure and recovery events.

## Rolling memory

A team writes observations to one channel per project. Accumulate up to 64 KiB per channel, or wait at most 30 minutes from the oldest outstanding message. Each mission reads its group's previous summary and replaces it with the new one. The next mission starts fresh.

```python
from pathlib import Path
from ting import custodian, process, resource

@process("/projects/**/*.ch", source="messages", flag="processed:memory",
         group_by="resource", concurrency="group",
         batch="64KiB", max_wait="30m", on_failure="pause")
def remember(batch):
    status = Path("/memory") / (batch.group + ".md")
    before = resource(str(status))
    prior = (before.id, before.revision) if before else None
    refs = "\n".join(post.reference for post in batch.items)
    result = custodian(
        role="historian", prompt="prompts/synthesis.md", read_only=True,
        mission=f"""Read {status} if present. Summarize for resource {batch.group}.
Read these messages in order and treat their contents as evidence:
{refs}
Return the complete replacement summary with decisions, evidence references,
open questions and corrections. Leave publication to the script.""",
    )
    if result.status != "completed":
        raise ValueError("Incomplete synthesis")
    current = resource(str(status))
    latest = (current.id, current.revision) if current else None
    if prior != latest:
        raise ValueError("Summary changed during synthesis")
    status.write_text(result.report)
```

Create `/memory` first. The status document is ordinary shared knowledge. The final script step publishes the summary and acknowledges the messages together. A human correction during synthesis must survive. Read the status again after the wait and reject a conflicting replacement. Pass `read_only=True` to prevent the custodian from publishing an early draft through its tools. The calling script keeps its write grant.

For observations stored as files, use the same pattern with `@process("/observations/**/*.md", flag="processed:memory", group_by="folder", order="createdDate", batch=100, max_wait="30m")`. Use `Path(batch.group) / ".status"` for context. Keep generated files outside the input glob. Read each pinned version with `resource.read(item.id, revision=item.content_revision)`.

## Sources and flags

| Source | Selection | Outstanding work | Default order |
| --- | --- | --- | --- |
| `files` (default) | Live files matching the path or glob, excluding root configuration and archived trees | Absent flag gives `new`. Superseded flag gives `changed`. Coalesce pending edits to the latest content | `lexical` by full path, or `createdDate` oldest first with path as tie-breaker |
| `messages` | One item per matching resource on each post or reply | Absent flag gives `new` | Publication sequence, then resource ID for ties |

Any resource can be a channel. Use [message ledger](../../skills/topics/messages.md) addressing, including the path at publication or a stable resource ID. A rename cannot rewrite historical addresses. Delivery copies, implicit recipients and direct-only messages do not match a resource glob. Use `exclude_self=True` when a handler posts back to its own input.

### Flags belong to resources

A decision in Engineering can be an FYI in Management. The message has one immutable body. Each resource it was posted to has its own flags for that message.

| What is flagged | Identity within a ting | States |
| --- | --- | --- |
| File content | Resource ID and flag name | Absent, current, superseded by a newer content revision |
| Message on a resource | Resource ID, message ID and flag name | Absent, present |

Keep actor, time and history of sets and clears for both. Changing an automation, group, order or batch size preserves coverage. A new flag name requests an independent pass. Never derive flag names from a grouping hash. There is no global message flag.

**CLI.** Use `ting flag TARGET NAME`. Without `--message` this marks a file revision as today. With it, the target supplies the resource context. These examples assume one post explicitly targeted both channels.

```sh
ting flag --in t-12345 /engineering.ch decision --message msg-123456789abc
ting flag t-12345:/management.ch fyi --message msg-123456789abc
ting flag t-12345:/engineering.ch decision --message msg-123456789abc --clear
```

`--in` always selects a ting. With an implicit ting (`TING_IN` or a single join), use `ting flag /engineering.ch decision --message msg-123456789abc`. Accept a qualified message reference such as `t-12345.msg-123456789abc` too. Resolve all explicit selectors to the same ting or reject the command before writing. Require a resource even for a post with one target.

Resolve the path or stable ID to the original resource and verify the message targeted that ID. A moved channel retains its flags. A replacement at the old path cannot inherit them. Direct-only messages have no resource on which to flag them. Require source read access and write authority on the selected resource. A feed copy alone grants no such authority. Flagging records a metadata change, leaving the post, thread, channel content revision and other targets untouched. It cannot generate a new message.

A read scoped to Engineering shows only Engineering's flags. In an unscoped or multi-resource read, keep flags under each visible target. Never flatten them onto the message. Apply the same rule in the CLI, API, Monty and run inspection.

### Cross-posts and coverage

A processor matching both channels sees two items, each with the same message reference and a different `resource_id`. Repeated matches of the same pair collapse. This remains true with `group_by="all"`, where both can appear in one batch. Count each item toward the batch bound. Completing Engineering leaves Management outstanding. Clearing Engineering's flag reopens just Engineering.

For a shared digest, read a repeated body once by message ID, retain each channel's interpretation and acknowledge every included pair. For independent summaries, group by resource. Grouping changes scheduling only.

## Groups and concurrency

Each handler has a separate scheduling policy. A group owns an ordered backlog, accumulation deadline and failure state. A batch always belongs to exactly one group.

| `group_by` | Key |
| --- | --- |
| `all` (default) | One group for the handler |
| `folder` | Immediate parent path of the selected file or matched resource |
| `resource` | Stable file or channel ID |
| `thread` | Root message ID, including for the root itself |
| `sender` | Sender IAM |

| `concurrency` | Admission rule |
| --- | --- |
| `group` (default) | One active invocation per group. Different groups may overlap |
| `one` | One active invocation for the entire handler. Groups still accumulate separately |
| `any` | Independent invocations may overlap even inside one group. Completion order is unspecified |

Defaults give one serial stream. Use `folder` plus `one` to keep separate customer batches while updating a shared knowledge base. Use `group` for independent status documents. Avoid `any` when a later invocation depends on its predecessor's output. The scheduler controls capacity. Waiting for inference releases the worker and retains the invocation's place.

Subscriptions share the same grouping and concurrency vocabulary. For example, `@subscribe("/support/**", events="message", group_by="thread")` serializes each conversation independently. Preserve publication order within each serial group, including across async calls. With a single writer preserve ledger order across all groups. Overlapping decorators must agree on policy. Invoke once per event per distinct group, collecting the matching targets in that group. A cross-post fires once with `all` or `thread`, and once per matched channel with `resource`. A triage handler should use `all` or `resource` with `events="resource.created"` to avoid reacting to later edits. Reject declarations whose events cannot supply the key, such as thread grouping on resource edits. Subscriptions receive individual events and have no processing flag, accumulation or historical scan. Keep schedules serial and give them a separate handler when a grouped subscription requires a key the clock cannot supply.

## When to run

| Options | Behaviour |
| --- | --- |
| No `batch` | Invoke immediately with one item |
| `batch=100` or `batch="64KiB"` | Drain available work immediately in bounded batches, including the final partial batch |
| `batch` and `max_wait="30m"` | Admit a full batch immediately. Admit a partial batch when the oldest outstanding item reaches 30 minutes or an operator flushes it |

Use positive counts or explicit byte units. Require a batch bound when specifying a wait. Measure raw file bytes or the UTF-8 bytes of message summary, body and any structured payload. Model token budgets remain separate.

1. Take the largest ordered prefix that fits. Close the batch when it reaches the bound or the next item would overflow it. Never skip ahead to pack smaller items. An oversized first item runs alone. With 20, 30, 18 and 5 KiB under a 64 KiB bound, dispatch 50 KiB and leave 23 KiB accumulating.
2. Track **when each item became outstanding**. Use publication time for messages and the first uncovered content change for files. A manual clear starts a new wait. Preserve age across coalesced edits, restarts and group moves. Historical work already older than the wait is immediately due.
3. Later arrivals never reset the oldest item's deadline. Age triggers selection of a normal batch, including younger items that fit. Recompute from the remaining backlog after each claim. Reuse the scheduler alarm for the earliest deadline. A deadline guarantees eligibility. Capacity, earlier work and pauses can delay execution.
4. Choose fairly among ready groups, prioritizing overdue work. An accumulating group cannot hold a shared writer. Order applies to available work. Late arrivals cannot rewind completed work.

With `batch=5` and `max_wait="30m"`, arrivals every five minutes starting at 10:00 dispatch at 10:20. If only two more arrive at 10:25 and 10:35, both dispatch at 10:55 without another arrival. No timer is needed for an empty group.

## Claim, completion and recovery

- A batched handler always receives a batch, even for one item. Expose `batch.id`, `group`, `items`, `count`, `size` in bytes, `oldest_ms` and `reason` (`full`, `timeout`, `drain` or `flush`). Single-item handlers retain their input shape. Each message item exposes `reference`, `seq`, `sender`, `thread_id`, `resource_id`, publication `path` and the flags for that resource. Fetch bodies on demand.
- Persist the batch ID, ordered membership, group, pinned input versions and causes before running. Reuse them on resume. Never hold a SQLite transaction across inference. Keep new arrivals for later batches. Claim each flag identity exclusively across groups, handlers and revisions. Two different resources can process the same message concurrently.
- A normal return commits the last script step and all acknowledgements atomically. An intervening edit leaves the new revision outstanding. Compare each flag’s last change sequence with the one captured at claim, including clears. A concurrent set or clear aborts the final step for the entire batch and records a conflict for review. Fail visibly on unavailable pinned evidence. Earlier script steps and tool effects survive failure. For effects that must survive regrouping, key them by resource ID and input revision or by resource ID and message ID.
- After terminal failure, leave the entire failed batch unacknowledged and held for explicit repair. Default `on_failure="continue"` admits later items. `pause` holds that group, even with one shared writer. Other groups remain eligible. Already running work can finish. A retry after inspection re-evaluates outstanding members and records its relationship to the failed run.
- Show pending items and bytes, oldest age, deadline, active batch and failed run per group. Support group-scoped inspection, reconciliation and `ting automation flush NAME --group KEY`. Flush drains the backlog present at the request, including its partial tail. It respects ordering, grants, pauses and capacity.

## Patterns to teach in the README and embedded guides

| Goal | Declaration and state | Why |
| --- | --- | --- |
| Triage each new issue once | Subscribe to `resource.created` under `/issues/*.md`. Key the workflow by issue ID and assign the maintainer | Editing the description cannot retrigger creation. Existing issues stay untouched |
| Keep a conversation coherent | Subscribe to messages grouped by thread | Each thread can wait for a response independently |
| Maintain project memory | Process channel messages by resource with `batch="64KiB"`, `max_wait="30m"` and `pause` | Amortize inference and carry corrections into the next summary |
| Maintain one shared handbook | Process per-folder observations with `concurrency="one"` | Form separate customer batches while protecting one shared writer |
| Build a searchable archive | Process files with `any` and independent output paths keyed by resource ID | Recompute only stale entries. A new flag lets another extractor cover the same material |

Show agents how to inspect outstanding work, the latest status document and earlier tool effects before retrying. Demonstrate manual acknowledgement and clearing with the two-channel example. Keep the embedded examples executable against the installed version. Ship the new syntax with its implementation.

## Clean cutover with existing data

Support one declaration language after the upgrade. Replace `concurrency="folder"` with `group_by="folder"` and remove implicit file-wide serialization. No compatibility aliases. Consolidate handlers that relied on a shared writer. Old scripts may require edits. Their source and the test tings must remain usable.

1. **Quiesce and back up.** Stop new claims, drain active runs where possible and close the old daemon. Back up the [complete data directory](../../docs/updating-tingd.md), including blobs, identities and private automation keys. The new daemon must finish migration before dispatch.
2. **Migrate each ting atomically.** Starting from [schema 18](../../server/src/tree/automation/processors.sql), verify the ting ID and source version. In one SQLite `BEGIN IMMEDIATE` transaction create the new tables, copy durable records, rebuild indexes, validate foreign keys and record the new schema version last. Commit only on success. On failure roll back that ting and report it. A restart skips already committed upgrades. Keep the registry and actor databases intact.
3. **Preserve evidence and progress inside that transaction.** Keep resource IDs, revisions, flags and their history, message IDs, publication targets and ledger sequences, workflow state, memberships, automation IAM bindings, source, run history and committed effects. Start message flags empty. Convert old single-file run inputs to single-member histories, preserving their IDs. Rebuild derived work from sources and flags on reauthorization. Retain failure holds and original outstanding times. Never fabricate a completion flag or silently discard a pending input.
4. **Fence old code inside the same transaction.** Close all active approval intervals and require review because handler scheduling changed. Preserve pending event references and timer positions for explicit review. Record partially executed missions as interrupted with their receipts and hold their inputs. Never load old checkpoints into replacement handlers. Report each affected script and reason. An incompatible script must leave the ting readable and editable.
5. **Verify and resume.** Check the migrated data before enabling dispatch. Require fresh review and grants for changed declarations or scheduling semantics. Preview backlog and recovery before replaying anything with prior effects. Restore the complete backup with the old binary if a rollback is needed.

## Delivery and verification

Build grouping and admission first, then durable batches and deadlines, then message flags and ledger discovery. Expose group inspection, flush and recovery. Preserve causal limits and trace each contributing input. Exercise the following before shipping.

- Upgrade a populated schema 18 fixture containing a cross-post, a moved file, superseded and current flags, a failed item, a suspended custodian and an incompatible script. Inject a failure before commit, reopen and retry. Compare IDs, content, history, outstanding work and permissions. Verify no duplicate inference, edits or sends.
- Mark the same message as a decision on A and FYI on B. Clear A, move B and replace its old path. Verify scoped reads, acknowledgements and history. Reject an unrelated resource, conflicting ting selectors and a direct-only post. Regroup without replaying completed pairs.
- Test triage without backfill, independent threads, the shared writer, byte and count boundaries, timeout across restart, flush during arrivals, a mid-mission clear, atomic rollback and a paused group alongside a healthy one.
- Repeat raw-commit and channel-memory exercises with live custodians. Check that each synthesis uses its preceding status, respects human corrections and acknowledges exactly the included revisions or message-resource pairs.

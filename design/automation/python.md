# Python for Ting scripts

Draft · [Overview](README.md) · [Execution rules](execution.md)

A person should be able to explore a query in a manual Monty script and use it unchanged in an automation. Both get the same records, path rules, revision checks and errors. The host supplies the actor. Manual scripts run as their caller. Handlers run as the automation IAM. Reading an automation file as a script never fires its handlers.

## Which calls commit?

| Operation | Example | Effect on the current transaction |
| --- | --- | --- |
| Local query | `workflow.list(...)`, `message.thread(...)` | Reads the current snapshot and staged changes |
| Local change | `message.reply(...)`, a file write | Stages an effect |
| Async operation | `decision(...)`, `custodian(...)`, a future HTTP call | Ends the transaction and saves the calling script |
| Normal return | Returning from the outer script | Commits the final step |
| Unhandled error | Exception or timeout | Discards the current step |

Keep ordinary Python call syntax. Mark every operation in the reference as local or async. Explain the distinction in generated help. Async describes a durable operation visible to the script author. Internal Rust implementation details like awaiting a file read do not change commit behaviour. No promise or explicit `await` is needed for sequential orchestration.

## Proposed surface

Preserve existing `subscribe`, `resource(path)`, `workflow.get(id)`, `workflow.ensure_task`, `send` and `signal`. Keep `pathlib` and `open` for ordinary files. Add operations by domain, using shared Ting service functions behind both the virtual shell and Python.

| Domain | Proposed operations | Semantics |
| --- | --- | --- |
| Resources | `resource.list(pattern)`, `resource.history(ref)`, `resource.read(ref, revision=...)` | Stable IDs across moves, content revisions for evidence, explicit errors for expired content |
| Messages | `message.get(ref)`, `message.thread(ref)`, `message.list(...)`, `message.reply(ref, text)`, `message.send(to, tldr, body="", once=None)` | Preserve audience and threading, expose source references |
| Work | `workflow.get(ref)`, `workflow.list(pattern, state=..., assignee=...)`, `workflow.update(...)` | Distinguish active work on a resource from an exact workflow ID |
| People | `actor.get(ref="me")`, `actor.list()` | Current membership and visibility |
| Discovery | `search(text, scope=...)`, `history(after=..., through=...)` | Ranked matches for discovery, ordered changes for coverage |
| Intelligence | [`decision(questions=..., state=..., role="decision")`](decisions.md), [`custodian(prompt=..., role=..., mission=...)`](custodians.md) | Each ends a transaction and returns a recorded result |
| Declarations | `@subscribe(...)`, `@schedule(...)` | Statically discovered in automation files |

Choose a [model role](models.md) at each async model call. Resolve a prompt path relative to the script file or use an absolute ting path. Decisions return typed records under `result.answers[question_id]`. A binary answer exposes a numeric `.probability`. Custodians return a mission status and final report.

Return immutable records with field access. A record held across a suspension retains its old values. Fetch again by stable ID before relying on current state. Distinguish an absent resource from one whose body has expired. Preserve the existing visibility rules.

Collections expose an explicit continuation and whether the result is complete. Paginate in stable order with a query and snapshot identifier. If a changing collection cannot be continued consistently, return a stale cursor error. For a journal, choose a fixed upper event sequence and continue through it. Report unavailable ranges. Ranked search alone cannot prove exhaustive coverage.

## Example of a local script

```python
from datetime import datetime, timedelta, timezone
from ting import actor, workflow, message

cutoff = datetime.now(timezone.utc) - timedelta(days=1)
page = workflow.list("/issues/**", state="in-progress")
while True:
    for work in page.items:
        if work.assignee and work.active_at <= cutoff and actor.get(work.assignee):
            message.send(work.assignee, f"Any update on {work.path}?",
                         once=f"quiet:{work.id}:{work.active_seq}")
    if page.complete:
        break
    page = page.next()
```

The clock is the start of the current step in UTC. The scheduled time stays on the triggering event even after a late start. In a test, use the supplied virtual time. The current Bashkit clock is fixed and needs a host override.

For this example, activity means a workflow change or a non-automation edit, flag, move or post on the issue. Take time and sequence from the same event. A reminder cannot renew its own clock. Record a `once` key per ting and sending IAM with the message in one commit. A repeated key returns `None`. Define retention before promising lifetime deduplication.

The page example assumes the whole batch fits one step. For large collections, produce explicit batches with a recorded coverage boundary in the work product. Fail visibly if a single step exceeds its budget. Never silently commit a prefix to make a local operation fit.

## Contract checks

Compare a manual script and a handler on the same records. Verify identity differences, paging during concurrent edits, expiry, and atomic failure on invalid recipients. Test that a local-only script retains today's all-or-nothing behaviour. Preview a multi-step script with fixtures and confirm that no message, model request or durable checkpoint escapes the preview.

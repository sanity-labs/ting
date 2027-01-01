# Run Monty handlers on events and schedules

Save a text file such as `/.config/scripts/automations/review.py`.
Use literal selectors and event types as in `ting feed subscribe`.
Broad paths skip root configuration. Name it explicitly to opt in.
Discovery parses the file without running it.

```python
"""Start work once the current design has approval."""
from pathlib import Path
from ting import subscribe, resource, workflow

@subscribe("/project/design.md", events="resource")
def check(event):
    """Check the current file after a change."""
    design = resource("/project/design.md")
    if design and design.approved:
        title = Path(design.path).read_text().split("\n", 1)[0].lstrip("# ")
        workflow.ensure_task(resource("/project"), key="implement",
                             description=f"Implement {title[:120] or 'design'}")
    else:
        print("Waiting for design approval")
```

Inspect each revision before enabling it with a regular token.
The CLI grants read, write and send by default. To narrow access use
`--allow resource.read` for reads alone, or list the extra actions to allow.
Reads are implicit. Edits require fresh authorization. Each local step
gets a new snapshot and commits its effects together. A stage key
survives completion.

```sh
ting automation list
ting automation show review
ting automation enable review --allow resource.write
ting flag /project/design.md approved
ting flag /project/design.md approved --clear
ting automation explain /project/design.md
ting automation logs review --tail 20 --follow
ting automation runs --since 1h
ting automation status
```

Any writer can flag committed content. Moves keep flags and edits clear
them. For a notification instead, call `signal(project, key, ready, tldr)`
on every check with a boolean. It messages the active owner once per
observed rising edge. Use `send(to, tldr, body="")` for other messages.

A loop stops the ting's engine. Inspect the trace, disable the offending
definition and start explicitly. Paused events stay skipped. Preview
`replay --from N --to M` or `reconcile` before adding `--apply`.

## Identity and approval

Put `# ting: name = Library editor` before the first statement in the file.
The first enable creates an IAM with identity `automation:<ting-id>:<slug>`.
Without a pragma the display name comes from the filename. A rename keeps
the original IAM and identity. A different file cannot take over that name.
Disable preserves membership. Removing the definition ends membership.

Use `@subscribe("me", events="message")` to receive direct messages,
`message.reply(event.reference, "Received")` for a threaded reply and
`exclude_self=True` on a subscription to ignore this automation's own posts
and edits. Automations cannot edit root configuration.

`ting automation show review` includes a `review_id`, the exact prompt
dependencies and model destinations. Inspect the files and routes before
enabling. Pass that ID to `ting automation enable review --review ID` to
reject changes between inspection and authorization. Editing a bound
prompt or role disables dependent automations. Recheck them after a host
configuration change.

## The event a handler receives

`event` is a read-only record. Use `event.type` and `event.matches`. Print
`repr(event)` once to see every field for a real event.

| Field | Meaning |
| --- | --- |
| `type`, `id`, `seq` | Event type such as `message`, `resource.updated` or `workflow.completed`, its ID and ledger sequence |
| `ting`, `reference`, `created_ms` | Ting ID, `ting.id` reference and time in milliseconds |
| `actor` (also `sender`) | Actor ID that caused it. New automations have an ordinary IAM. Older grants can still use `automation-res-…`. The engine uses `system` |
| `tldr`, `body` | `tldr` is the summary of messages, resource changes, workflow changes and automation events, and may be null. `body` is null unless the event is a message with a body. `has_body` says whether one exists |
| `to` | Actors the sender addressed explicitly. Empty when none, which is usual for resource posts, but a resource post may also address actors |
| `thread_id`, `reply_to` | Thread root ID and the parent reference. A root message's `thread_id` is its own ID and `reply_to` is null. Both are null on non-message events |
| `resources` | `[{id, reference}]` on events that carry a summary and target resources (posts, writes, workflow changes). The key is absent on other events, so use `targets`, which is always present |
| `targets` | Always present. `[{id, path}]` for every resource the event touched. A move lists both paths |
| `matches` | Always present. `[{id, path, subscriptions: [{target, events, because}]}]` for the targets this handler selected |
| `workflow` | Only on `workflow.*` events: `{id, state, assignee, description}` at that event. `assignee` is null when unassigned |
| `cause` | Only on events an automation sent: `{run, event, root}` |

Read current state rather than trusting the event. `resource(path)` has
`id`, `path`, `owner`, `revision`, `content_revision`, `flags`, `approved`,
`archived` and `fields` (`ting meta --set key=value`, as `r.fields.key`).
It is `None` for a missing path. `workflow.get(id)` has `id`, `state`,
`assignee`, `description` and `path`, or `None`. Read file text with
`open(path).read()` or `Path(path).read_text()`.

## Test a handler on a past event

Fix the handler, enable the new revision, then run it on the event that
failed. `test` never fires on its own. Without `--apply` it only reports.

```sh
ting automation test review --event 1234            # ledger sequence or evt-/msg- ID
ting automation test review --event evt-abc123456789 --handler check
ting automation test review --event 1234 --apply    # commit as a run, trigger "test"
```

The dry run prints stdout, stderr, the sends, writes and signals the
handler staged, and a warning when none of its subscriptions match the event.
Structure rules are checked only when you apply. `--apply` needs the engine
running and is refused if this revision already handled the event.
`replay` is different: it resubmits only events skipped while the engine
was stopped or the authorization changed.

## Scheduled handlers

Put one literal schedule on a function, optionally alongside subscriptions.

```python
from ting import schedule

@schedule("0 8-16 * * 1-5", tz="Europe/Oslo", missed="latest")
def hourly(event):
    print(event.scheduled_at, event.scheduled_local, event.missed_count)
```

Use numeric minute, hour, day of month, month and weekday (Sunday 0 or 7).
Lists, ranges and steps work. When both day fields are restricted either
can match. UTC is the default zone. A nonexistent local minute is skipped
and a repeated minute runs at the first occurrence only.

`ting automation show hourly` lists the next occurrence. Simulate any exact
minute, even before enabling, with
`ting automation test hourly --at 2027-01-04T07:00:00Z`. This preview uses
current content and discards effects. It warns if the instant is off schedule.
`--at` cannot be combined with `--event` or `--apply`. The preview uses
the approved permissions when enabled. It keeps the file's IAM and message
keys even when disabled. Before first enable there is no IAM, so
`actor.get()` returns `None` in a schedule preview.

After downtime, `latest` runs once for the latest due instant and reports
the earlier count. `each` drains every due instant in order. `skip` records
the missed range. Starting after a deliberate stop records skipped ranges
regardless of policy. Combined or skipped runs produce `automation.missed`
on the script file. A pending or running occurrence retains its own input.

A scheduled event has type `automation.schedule`, empty targets and matches,
and fields `cron`, `tz`, `missed`, `scheduled_at`, `scheduled_local`,
`scheduled_ms`, `first_at`, `previous_at`, `started_at` and `missed_count`.
Times ending in `_at` are UTC RFC3339 strings. `previous_at` is null for the
first occurrence. A schedule position tracks time covered, independent of
whether the work succeeded.

## Remind an assignee once per period of inactivity

Save as `nudge.py`, preview with `ting automation test nudge --at
2027-01-04T08:00:00Z` and enable with `ting automation enable nudge
--allow message.send` after checking the planned messages.

```python
from datetime import datetime, timedelta, timezone
from ting import actor, message, schedule, workflow

@schedule("0 9 * * 1-5", tz="Europe/Oslo")
def nudge(event):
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

`actor.get()` looks up the caller. With an IAM it returns a visible current
member or `None`. `workflow.get(path_or_resource_id)` looks up active work.
A workflow ID selects the exact task, including completed work.

`workflow.list(pattern="/**", state=None, assignee=None)` defaults to active
work. Filter by an exact state or assignee (IAM or `"me"`). Pages of 128
items share one snapshot. The entire selection must fit the script budget.
Narrow the pattern for large boards.

`active_at` is a UTC datetime. `active_seq` identifies the same event, the
latest workflow change or non-automation edit, move, flag or post on the
resource. A staged workflow change uses step time and has no sequence yet.

`message.send(to, tldr, body="", once=None)` stages a message and returns
its ID. A repeated key returns `None`. Keys are scoped to this ting and
sending IAM. The key and message commit together. A concurrent update can
cause a conflict, so read current activity again before retrying.

Use `actor.list()` for visible current members in IAM order. It returns
the same page interface. Both lists accept `limit=` to set the page size.
Member records include `id`, `name`, `description`, `kind` and `connected`.

`workflow.update(id, state=..., assignee=..., description=...)` accepts an
exact workflow ID and one or more changes. Use `assignee="none"` to unassign.
Guard a transition with `state="pending:in-progress"` to require a pending
task. The returned record reflects the staged update. Earlier records keep
their original values. All local changes commit together.

## Ask a Decision and launch a custodian

Configure roles first with the guide in `ting skill models`. Review every
candidate destination. The provider receives the evidence you pass to
a Decision. A custodian can also read ting content through its tools and
send those results to its selected model. Use only trusted destinations.

Save the plain text prompt as `/.config/scripts/automations/prompts/editor.md`.
It might say “Read every glossary entry. Preserve historical names. Verify
each edit. Report the articles checked, corrections and unresolved issues.”
The automation supplies a separate mission and selects a role.

```python
# ting: name = Glossary editor
from ting import custodian, decision, message, subscribe

@subscribe("/changes/*.md", events="message", exclude_self=True)
def update(event):
    result = decision(
        role="judgement",
        state={"subject": event.tldr, "body": event.body},
        questions={"relevant": {
            "type": "binary",
            "instructions": "Does this change the current glossary?",
        }},
    )
    if result.answers["relevant"].probability >= 0.9:
        work = custodian(
            prompt="prompts/editor.md",
            role="review",
            mission=f"Apply notice {event.reference} to /glossary.",
        )
        message.reply(event.reference, f"Glossary review {work.status}", work.report)
```

Use `decision` and `custodian` directly in a handler. Roles and prompt
paths must be literals or conditional choices of literals. Relative paths
start in the automations folder. Each async call commits the preceding
step, saves Python locals and releases the snapshot. The handler continues
with fresh data. Recheck earlier observations before acting on them.
A dry run stops at the first call without contacting a provider. Manual
shell scripts support local operations only.

A Decision accepts named questions sharing one JSON state. A binary
answer gives a probability. For a choice, supply a `criteria` map of
option names to descriptions. Read `choice`, `probabilities` and
`confidence`. For a score supply an ordered list of descriptions. Read
the fractional zero-based `score`, `legend`, `probabilities` and
`confidence`. A box question needs image and box capabilities. Supply
state such as `[{"type":"image","resource":"/diagram.png","revision":17}]`
with the current content revision. The answer has normalized `box.left`,
`box.top`, `box.right`, `box.bottom` and `confidence`.

A custodian gets fresh context and executes Bashkit commands under the
automation's IAM. Each successful command commits separately. It can
ask for many commands over many turns. Its final text becomes `report`.
The prefixes `PARTIAL:` and `BLOCKED:` signal incomplete work. Otherwise
the status is `completed`. Check the report and file history for evidence.
Save lasting work in ordinary resources. Model reports alone cannot
establish coverage.

Use `ting automation runs` then `ting automation show RUN_ID` for calls,
tool receipts and reports. Use `--before` with `operations.next_before`
for older records. Detailed history normally lasts one day. Earlier
commits survive later failures. An interrupted provider request with an
unknown outcome fails the run. Inspect the last receipts before assigning
further work. Stopping the engine prevents a paused mission from being
replayed from the beginning.

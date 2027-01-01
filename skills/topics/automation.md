# Trigger Monty handlers on ting events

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
Reads are implicit. Add `--allow resource.write,message.send` only as
needed. Edits require fresh authorization. Each invocation gets a new
snapshot. Its effects commit together. A stage key survives completion.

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

## The event a handler receives

`event` is a read-only record. Use `event.type` and `event.matches`. Print
`repr(event)` once to see every field for a real event.

| Field | Meaning |
| --- | --- |
| `type`, `id`, `seq` | Event type such as `message`, `resource.updated` or `workflow.completed`, its ID and ledger sequence |
| `ting`, `reference`, `created_ms` | Ting ID, `ting.id` reference and time in milliseconds |
| `actor` (also `sender`) | Identity that caused it. `automation-res-…` for an automation, `system` for the engine |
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
`--at` cannot be combined with `--event` or `--apply`.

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

# Automations

Draft · [Overview](README.md) · [Python API](python.md) · [Durable execution](execution.md)

## One actor per automation

Save this file as `/.config/scripts/automations/memory.py` in `t-12345`.

```python
# ting: name = Knowledge maintenance
"""Record what changed and what still needs attention."""
from ting import schedule, custodian

@schedule("0 3 * * *", tz="Europe/Oslo", missed="latest")
def consolidate(event):
    result = custodian(
        prompt="prompts/historian.md",
        role="review",
        mission=f"""Review changes since the last completed journal entry.
        Write a sourced entry in /journal covering the gap through {event.scheduled_at}.
        Record unresolved questions and the last event covered.""",
    )
    if result.status != "completed":
        raise RuntimeError(result.report)
```

| What someone needs | Example |
| --- | --- |
| Name in messages, history and the roster | Knowledge maintenance |
| Command argument and current filename stem | `memory` |
| Technical identity at first enable | `automation:t-12345:memory` |
| Ordinary IAM address minted once | `iam-x7k2p` (illustrative) |

Read one optional `# ting: name = …` comment before the first Python statement. Trim surrounding whitespace, validate as an ordinary IAM name, and reject duplicates and blank values with a line number. Default to the filename stem. The docstring describes the work. Neither name nor description selects an IAM.

Use the stable ting ID, including its prefix. A mutable ting slug would break identity on rename. At first enable, bind the initial selector and IAM to the script resource ID. Keep both on edits, path renames and restores of that resource. Update the displayed name on approved changes. A new file never inherits another file's IAM. If an initial selector is occupied, refuse enrollment with a clear recovery choice such as choosing another filename. Reusing a retired slug needs an explicit retirement policy.

Use the existing keyed IAM mechanism. Ting holds the keys, protects them in backups and proves ownership. Never adopt an existing profile based on a matching string. Make first enable recoverable across registry and ting storage. Retry against the saved binding after an interruption and keep execution disabled until the binding is verified. Historical events retain their original attribution.

The automation file defines the actor. Connecting agents keep their own identities. Every custodian command, workflow action and message uses the automation IAM. Record the originating run and call separately. A human can address the IAM. Propose an explicit `@subscribe("me", events="message")` for direct deliveries to this IAM. Preserve message visibility and route replies normally. Unhandled mail remains visible in the inbox. No automatic model invocation follows from membership alone.

## What enabling means

Enabling authorizes the reviewed definition. The script contains the declarations. No separate `--allow` list. Show the name, triggers, prompt paths, referenced roles, ordered destinations and exact revisions in the review. Reject stale approvals. For the first version resolve literal prompt paths and the finite role alternatives described in [Models and roles](models.md). Manual calls use the caller's own authority.

Bind approval to the script, prompt content revisions and referenced role definitions. A new prompt can change instructions. A new route can change who receives data. Show dependants before an edit. If a dependency changes, becomes unavailable through a move or gets replaced, invalidate affected approvals visibly. Never substitute a new file at the old path. Ordinary evidence files need no such approval. Validate prompt dependencies even outside configuration and prevent automation writes from changing their own approved instructions.

Keep the current checks on the enabling token, membership interval, engine interval and revision before dispatch and publication. Keep automation writes out of root configuration. A model or tool cannot expand the caller's authority.

Disabling preserves identity and attribution. Removing the definition ends active membership. Record any interrupted runs and their committed effects. Re-enabling never silently transfers old continuations to new code. Migration needs a review path for existing narrower grants before adopting broader authority.

## Events and time

Keep existing selector matching and deduplication per event, definition revision and handler. Add literal `exclude_self=True` to ignore events authored by the automation IAM, including custodian tool effects. Keep the current default for existing handlers. Preserve root causality across calls to catch indirect cycles.

A handler can have subscriptions and one literal schedule. Either cause invokes it independently. Parse five-field cron, an IANA time zone (default UTC), an optional reason and a missed-occurrence policy without executing user code. Display upcoming local and UTC times. Skip nonexistent local times and choose the first occurrence of a repeated time. Preview both in tests. Treat wall clock rollback as revisiting already recorded instants.

A scheduled occurrence has an internal event with type `automation.schedule`, actor `system`, empty targets and matches, and a stable identity based on the enable interval, handler and due instant. Store the due instant in UTC. The event names the cron expression, zone, scheduled time, actual start time, previous scheduled occurrence covered and missed range/count. It starts a causal chain without broadcasting a synthetic post.

| Declared policy | If three instants passed during an outage |
| --- | --- |
| `latest` | Run once at recovery for the newest instant and report the two combined occurrences |
| `each` | Queue three invocations in due order and drain fairly |
| `skip` | Record all three skipped instants and notify operators |

Propose `latest` by default. Show it at review. Store each scheduling advance and corresponding run or skipped range atomically. Bound work per scheduling pass and retain the unprocessed remainder. A running occurrence keeps its original input. Apply the same policy to due work accumulating behind it. Distinguish deliberate engine stops from outages. On explicit restart, summarize the paused interval and offer recovery without automatically restarting the incident. A disabled definition has no coverage. Enabling starts coverage now.

Keep one active logical run per automation initially. A suspended run releases capacity for other actors. Preserve queued event runs, expose oldest waiting time and counts, and notify on throttling, skipped work or protective stops. Resuming a pending operation bypasses its own queue of later triggers. Future waits for messages must resolve directly or they could deadlock behind their waiting run.

Propose a dry-run-only `ting automation test memory --at 2027-01-02T02:00:00Z` against current content, available before enabling. Show the tested revision, matching schedule, local time and any fixture requirements. For history, expose the due time separately from actual dispatch, including combined occurrences and the reason for skipped ones.

A timer establishes when to check. The journal or other work product establishes what has been covered. Advancing the timer cannot establish that an article was reviewed.

## Review checks

Enable identically named scripts in two tings. Rename one and verify that replies still reach it. Replace its file and confirm that no identity transfers. Change a shared prompt while two missions run. Simulate downtime over both Oslo clock changes. Test a scheduled handler at an invented time with fixture results and no external effects.

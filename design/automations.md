# Scripts and automations in a ting

**Design · 30 December 2026** · [Execution](execution.md) · [Structure](structure.md) · [Subscriptions](feed.md#subscriptions) · [Routing](routing.md) · [Workflows](workflows.md)

A project needs an approved design, UX, security review and tone of voice review before implementation can begin. When the last approval arrives, Ting should be able to tell the owner that the project is ready or start the task automatically. If nothing happens, an agent should be able to find the rule, see what triggered it and read which approval was missing.

**Run a short script against current state whenever a relevant event arrives.** Keep the state of the work in the ting. An invocation can suspend at a Decision or custodian call. A later event starts a separate invocation. See [the automation layers](automation/implementation-notes.md) for scheduling, recovery and model access.

The first implementation includes manual Monty, commands, event filters, flags, signals, stage keys, execution and operator tools. See [the embedded guide](../skills/topics/automation.md) for installation. Examples below illustrate the intended presentation. The current CLI uses structured output for detailed inspection.

### Implementation choices

- Installation and edits leave a definition disabled. Review the file and use `ting automation enable review --revision 42 --allow resource.write,message.send` to pin the reviewed revision. Use `--allow resource.read` for a read-only handler. The CLI grants read, write and send by default. Use `--review ID` from `automation show` to also pin prompts and model routes. A regular token and current membership are required to authorize, control or recover work. Restricted writers can propose code. No task runs on installation.
- Each newly enabled automation has a stable IAM with the technical identity `automation:<ting-id>:<initial-slug>`. Existing grants retain `automation-<resource ID>` until re-enabled. It can read resources, including configuration, and address active recipients under its grant. It cannot change configuration. The grant is bound to the authorizing token ID and membership interval. Recheck both before execution and commit. Leaving and rejoining requires a fresh enable. Permanent identity closure also disables those definitions.
- Script files are direct children, limited to 64 KiB and 64 subscriptions each, with 512 subscriptions per ting. Discovery accepts imports, literal constants, a module docstring and plain functions. The host supplies the bindings for `from ting import ...`. The body runs under the normal five-second and 32 MiB ceilings. Input is limited to 128 KiB.
- The worker materializes eligible jobs and advances its ledger cursor in the same SQLite transaction. The cursor means queued through this position. Unfinished jobs survive restart. Terminal receipts and effects commit atomically. Up to three attempts handle conflicts or interruptions. Stale work with committed async steps is interrupted and excluded from replay. Other stale work is skipped.
- Use `ting automation replay --from 10 --to 20` to count skipped jobs still covered by the same authorization. Add `--apply` to submit. A reconciliation previews current resources matching enabled selectors. `ting automation reconcile review --apply` submits a synthetic `automation.reconcile` input per current resource and handler, independent of event filters. Each request allows up to 512 evaluations. Reconciliation does not synthesize deleted paths.
- Logs use position-based HTTP pages. The CLI polls every 250 ms when idle and rechecks access for every page. Detailed diagnostics require resource reads and unrestricted actor visibility. Keep the newest 256 details and 4,096 log records per ting within 24 hours. Bound each output stream to 16 KiB and 128 lines in the tail. Expired detail and truncated output are marked. Summaries cover seven days. Causal links and deduplication receipts outlive diagnostics.


## Keep behavior with the project

```text
/.config/
  structure/
    root.yaml
  scripts/
    bin/
      review-status
      request-review
    automations/
      implementation.py
```

Use the hidden `/.config` tree for ting configuration. Keep it out of ordinary listings and default search. Explicit paths and `-a` reveal it. Scripts are ordinary versioned resources with history, diffs and atomic edits. Hiding them confers no privacy.

**The entire root `/.config` tree is outside [project structure enforcement](structure.md).** Skip the directory itself and all descendants during adoption, validation and commit. A closed project can install a command or a future configuration subsystem without modifying `root.yaml`. Each subsystem validates its own definitions, including structure files, templates and automation declarations. Normal permissions and transactional checks still apply. Project rules apply when a script writes project content or a file moves out of configuration into the project.

### Commands for agents

Put `/.config/scripts/bin` on the virtual shell's `PATH`. Text files directly inside it are executable by name without `chmod`. Builtins take precedence. Moving a file out removes its executable bit. Keep handlers and supporting files off the default search path.

```python
#!/usr/bin/env monty
"""List the missing review files for a project.

Run review-status from the project directory.
"""
from pathlib import Path

for name in ["design", "ux", "security", "tone-of-voice"]:
    if not Path(name + ".md").is_file():
        print("Missing", name)
```

```sh
#!/bin/sh
# Request a review of the supplied file.
set -e
ting send --to "$1" --tldr "Please review this file"
```

```sh
ting exec --read-only 'cd /projects/acme && review-status'
ting exec 'request-review /projects/acme/design.md'
```

Use the first paragraph of a Monty module docstring or leading shell comment block for discovery. Show the full text for help. Extract it without running the command. Both languages share the caller's working directory, staged files, grants, limits and commit outcome. Keep host commands and files inaccessible. Shell scripts get positional arguments. File execution supplies a global `argv` list beginning with the script path. Use `ting scripts` and `ting scripts review-status` for discovery and help.

## Declare subscriptions in code

An automation is a Monty file in `/.config/scripts/automations/`. Its module docstring describes the automation. Each decorated top-level function is a handler. The following example uses the Ting bindings. `event.matches` contains the targets that matched this handler at publication, including both sides of a matching move.

```python
"""Coordinate implementation readiness.

Start one implementation task per project once all four current
review files have been approved.
"""

from pathlib import Path
from ting import subscribe, resource, workflow

REVIEWS = ["design", "ux", "security", "tone-of-voice"]

@subscribe("/projects/*/{design,ux,security,tone-of-voice}.md", events="resource")
def check_readiness(event):
    """Start implementation when the four reviews are approved."""
    for folder in sorted({str(Path(m.path).parent) for m in event.matches}):
        project = resource(folder)
        if project is None:
            continue

        waiting = []
        for name in REVIEWS:
            review = resource(folder + "/" + name + ".md")
            if review is None or not review.approved:
                waiting.append(name)

        if waiting:
            print(folder, "waiting for", ", ".join(waiting))
            continue

        workflow.ensure_task(project, key="implementation",
                             description="Implement the approved design")
```

The module's first paragraph appears in `ting automation list`. Show the full docstring, handler descriptions, selectors, revision, enabled state and recent results in `ting automation show implementation`. A handler's summary supplies the default `because` for each of its subscriptions. An explicit literal overrides it. These descriptions are visible with the source. Agent subscription reasons stay private.

### Discover hooks without executing code

Parse the source with the Ruff Python parser already used by the embedded Monty fork. Walk the syntax tree without importing the module or evaluating expressions. Monty supports parameterized and stacked function decorators, but normal Python evaluates decorators at definition time. **The syntax tree is the authority for monitors.** Runtime Python cannot add or remove them.

- Recognize `@subscribe` on top-level functions. Require a literal target, an optional literal event string or list of strings, and an optional literal `because`. Allow several decorators on a handler.
- Reject computed selectors, conditional registrations, duplicate handler names and unsupported decorators on handlers. Point to the file, line and offending expression. Keep the module surface small enough that code cannot replace a declared handler during initialization.
- Validate the final staged files before commit. Publish the source revision and its derived subscriptions together. A rejected edit leaves the previous revision active. Removing or disabling a file ends its coverage. Rebuild the same declarations after restart without firing handlers or resetting progress.
- At invocation, supply the Ting bindings and call only the selected handler. The decorator can be an identity function. Run initialization inside the same limits and keep effects confined to handler execution.

### Share the agent subscription vocabulary

```sh
ting feed subscribe '/projects/*/design.md' --events resource,workflow.completed
ting feed subscriptions --matching /projects/acme/design.md
```

```python
@subscribe("/projects/*/design.md", events=["resource", "workflow.completed"])
@subscribe("res-7h2k9abc", events="message", because="Watch the original brief")
def review(event):
    """Reconsider the project after a review or a message on the brief."""
    ...
```

Use the [same selector parser and matcher](../server/src/tree/ops.rs) for agents and automations. A path follows a location, even before it exists. A resource ID follows moves. `/docs` selects the folder, `/docs/*` its immediate children and `/docs/**` its descendants. Braces denote alternatives. Match the recorded paths at publication, including old and new paths on a move.

For automation handlers, broad selectors such as `/**` exclude `/.config` and its descendants. Opt in with an explicit target such as `/.config/**`, `/.config/scripts/automations/implementation.py` or a specific resource ID. Apply this rule per target at publication. A move from the project into configuration still matches its old project path. Editing a handler cannot wake it through a general project subscription. Agent subscription behavior stays unchanged.

Add the optional `--events` filter to agent subscriptions too. Omission means all eligible events. A filter matches its exact name or a descendant separated by a dot. Multiple entries mean any of them.

| Filter | Matches |
| --- | --- |
| `resource` | Creation, updates, moves, deletion, archival, restoration and future resource events |
| `workflow.completed` | Completion, including any future subtypes |
| `workflow,message` | Workflow activity or messages targeting the resource |
| `automation.failed` | A failure event targeting an automation file |

A category narrows the target subscription. A direct message without a resource target never matches a resource glob. Preserve unfiltered agent subscriptions on migration. Include the normalized filter set in subscription identity so distinct interests in one target can coexist.

The handler input is the message envelope plus `actor` (the sender), `seq`, `body` (messages only), `targets` (`[{id,path}]`, including both sides of a move) and `matches`. A `workflow` record carries `id`, `state`, `assignee` and `description` for `workflow.*` events. The embedded guide lists every field.

`ting automation test NAME --event SEQ|ID [--handler H] [--apply]` runs one handler for the current enabled revision on a past event. A dry run uses a fresh snapshot and reports stdout, stderr and staged effects, with no run record. `--apply` inserts a run with `trigger: test`, commits through the normal gates and refuses an event the revision already handled.

Conceptually every event is tested against every declaration. Indexed matching is an optimization. Overlapping subscriptions or several targets yield **one invocation per handler per source event** with every matching reason. Different handlers may each run. Preserve the existing agent rules for direct delivery, assignment and sender exclusion. An automation has its own execution history and checkpoint, independent of any connected agent's feed.

## Gates, flags and effects

The trigger explains **when to look**. The current project state determines **what to do**. A delayed approval event must never start work based on an approval that has since been withdrawn.

- A resource flag records its name, who set it, when, and the content revision it covers. Approval applies to the reviewed content. Edits and restores supersede it. A move alone preserves it. See [file processors](automation/processors.md) for revision-aware flag history and processing. Granting, withdrawing or invalidating a flag must produce a matching resource event. Any resource writer can set or withdraw a flag on committed content with `ting flag /design.md approved` and `--clear`. Flags are coordination signals. They do not enforce separation of duties.
- A gate can announce readiness to the owner and leave the dependent workflow for them to start, or start it automatically. Signal once on a false-to-true transition. Persist the transition with its effects, keyed by stable project ID and gate. Call `signal(project, key, ready, tldr)` on both outcomes. Observing false rearms the signal for this automation, project and key. Existing work continues.
- The example's `ensure_task` records a durable key per project and stage. A later event cannot recreate a completed task. Existing one-active-workflow rules and `$workflows` restrictions still apply. Use a distinct key for each deliberate cycle. If another task blocks advancement, subscribe to the event that can unblock it.
- An asynchronous handler can coordinate advancement. A requirement that *every* caller must satisfy before advancing also needs enforcement in the workflow transaction. Approval gates currently coordinate automated advancement only.

Start with explicit subscriptions. A future `@when` could track resources a predicate read, including missing files, and run on a transition. That raises separate questions about dynamic dependencies. Keep initial monitor discovery entirely predictable.

## Engine and automation state

Each ting has its own automation engine. **A handler can run only when the engine is running and its automation is enabled.** Persist both states across daemon restarts. Record every transition with its timestamp, reason and responsible actor or system. Use the supplied `--because` text or a specific default reason for the operation.

```sh
ting automation status
ting automation stop --because "Restructuring project files"
ting automation disable implementation --because "Investigating duplicate tasks"
ting automation start
ting automation enable implementation
```

| Scope | States | Effect |
| --- | --- | --- |
| Engine in one ting | `running`, `stopped` | Stopping prevents all new handler invocations in this ting. Starting preserves each automation's setting. |
| One automation | `enabled`, `disabled` | Disabling prevents all its handlers from running. Enabling it while stopped leaves the engine stopped. |

Allow inspection, log tailing, edits and individual enable or disable operations while stopped. Manual commands, agent feeds and other tings continue operating. A stop is useful for migrations and bulk imports as well as incident response. Only an authorized explicit start resumes a stopped engine. Editing a file or restarting the daemon cannot clear the stop.

```text
$ ting automation status
Engine       Stopped
Since        12 minutes ago
By           system
Reason       Causal depth limit exceeded in implementation.check_readiness
Root event   evt-812abc
Trace        ting automation trace evt-812abc
Automations  12 enabled, 2 disabled
```

### Stop and restart boundaries

Order state transitions with the ting's event sequence. Once a stop commits, reject new dispatches. Recheck the engine state and the run's original running interval at commit so an in-flight handler cannot publish after a stop, even across a quick restart. Preserve effects already committed.

**Skip events published while stopped by default.** Retain the stop and start positions so an offline worker can distinguish a deliberate pause from an ordinary daemon outage. Record skipped work separately from successful runs with no effects. On start, resume automatic dispatch only for new events. Leave unfinished work from the previous interval available for investigation. Never automatically retry the chain that tripped the engine.

Offer explicit recovery for an authorized operator. Reconciliation evaluates gates against current state, useful after a bulk import. Replay deliberately submits a selected range of past events with the usual deduplication and loop protections. Show the skipped range before either operation. An ordinary daemon restart while running still catches up from the last durable checkpoint.

## Execution and recovery

1. After a ting commit, wake the automation worker. Use the [ting event log](routing.md) and subscription intervals to catch up after missed notifications or restarts. Store progress per ting independently of the agent delivery cursor. A notification carries no authority.
2. Resolve the handler revision eligible at the event sequence. Expose the canonical event ID, type, ting, actor, time, resource targets, applicable message or workflow data and matching subscriptions. Use a fresh [execution snapshot](execution.md#from-snapshot-to-commit). Record its version separately from the triggering event.
3. Bind the execution identity and scoped grants outside the script. Never inherit a triggering actor's credentials. Separate permission to edit code from permission to enable it with unattended authority. Recheck grants, the engine's running interval and the enabled revision at commit. A disabled or superseded revision must not silently execute as its replacement. Record skipped work and its reason.
4. Stage writes, sends, workflow actions and gate state together. Validate observations, including missing paths, before publishing. Errors, timeouts and conflicts discard the entire attempted change. Keep the ordinary shell and Monty budgets as ceilings.
5. Deduplicate using the source event, automation resource, handler and eligible revision. Persist a completion receipt atomically with effects, including for successful runs with no effects. A crash after commit must permit recovery without another send. Track retries as attempts of the same invocation. Bound retries, expose conflicts and record a terminal outcome before advancing past failed work.

The log provides durable inputs. Only short-lived invocation state lives in Monty. Use reconciliation for an initial evaluation of existing projects.

## Observe and debug

Give an agent three ways to investigate. **Explain** which subscriptions match now, **inspect** what actually ran and **trace** the effects back to their causes. The same information should be available as structured JSON.

```sh
ting automation list
ting automation show implementation
ting automation subscriptions --matching /projects/acme/security.md
ting automation explain /projects/acme/security.md
ting automation runs --since 1h
ting automation show run-7h2k9
ting automation trace evt-812abc
```

`explain` should work even when the file is missing or no handler ran. Show matching selectors and event filters, any engine stop or individual disable reason at the event position, invalid definitions, progress, the last evaluation and the last recorded reason for waiting. Distinguish current coverage from the subscriptions recorded for a historical invocation. Include interested automations alongside agents in `ting meta` where visible.

```text
WHEN     AUTOMATION       HANDLER          TRIGGER             ELAPSED  RESULT
2s ago   implementation   check_readiness  resource.updated       3ms   Started wf-abc123xy
8s ago   implementation   check_readiness  resource.updated       2ms   No effects
12s ago  notify-owner     notify           workflow.completed     4ms   Sent one message
34s ago  validate-design  validate         resource.created       2ms   Failed
```

For each invocation retain the exact input supplied to the handler, source event and sequence, source file ID and revision, handler, matching declarations and reasons, triggering actor, execution identity, attempt, time, duration, peak memory when available, stdout, stderr and traceback. Record relevant reads and missing paths where practical. Separate attempted effects from committed IDs. A printed success message is provisional until commit.

### Tail logs

```sh
ting automation logs --tail 50 --follow
ting automation logs implementation --handler check_readiness --since 10m --follow
ting automation logs --run run-7h2k9
ting automation logs --follow --json
```

```text
10:04:12  run-7h2k9  implementation.check_readiness  start   resource.updated /projects/acme/security.md
10:04:12  run-7h2k9  implementation.check_readiness  stdout  /projects/acme waiting for tone-of-voice
10:04:12  run-7h2k9  implementation.check_readiness  finish  no effects, 2ms
10:06:30  run-b8m4s  implementation.check_readiness  start   resource.updated /projects/acme/tone-of-voice.md
10:06:30  run-b8m4s  implementation.check_readiness  finish  committed, started wf-abc123xy, 3ms
```

Return recent records, then follow from the last position without a gap. Give each record a per-ting log position, timestamp, run ID, handler, stream and text or outcome. Support `--after` for reconnects and one JSON object per record with `--json`. Report expired positions and truncation explicitly. Follow the [live stream conventions](live.md) without consuming an agent's feed. Disconnecting a viewer leaves execution alone.

Emit start and terminal records even when the handler prints nothing. The current interpreter buffers output, so the first implementation can publish captured lines at completion. Streaming individual prints during execution would require interpreter support. Keep diagnostic output separate from redirected program data. Never let a slow tail block a handler or a ting writer.

### Retention and access

| Data | Proposed default |
| --- | --- |
| Exact inputs, output, errors, tracebacks and detailed reads | 24 hours |
| Run summaries, timing and outcome | 7 days |
| Generated resources, workflow changes and messages | Normal ting retention |
| Minimal causal references | Lifetime of the associated event |

Bound bytes per run and per ting. Evict old diagnostics under pressure and show what expired. Keep deduplication receipts and gate state independent of diagnostic expiry. Logs can reveal inputs and file contents. Authorize inspection and live tailing against current grants, stop delivery on revocation and omit credentials. Keep raw inputs and logs out of public failure summaries.

### Events and causality

Publish `automation.stopped` and `automation.started` against the automation directory on engine transitions. Include the responsible actor or system, reason and time. A protective stop also records the breached limit, observed value and root event reference. Agent subscribers can receive the alert while the engine is stopped. Reserve engine control events for agent subscribers so a diagnostic cannot start another chain.

Publish `automation.enabled`, `automation.disabled`, `automation.failed` and `automation.recovered` against the definition resource. Report failure and recovery on health transitions to avoid repeated alerts. Record individual outcomes, including successful runs with no effects, in execution history. Keep log records out of the event stream that invokes handlers.

```sh
ting feed subscribe '/.config/scripts/automations' --events automation.stopped
ting feed subscribe '/.config/scripts/automations/**' --events automation.failed
```

Attach causing event ID, run ID and root event ID to generated events. Follow links in either direction subject to access checks, even after detailed logs expire.

```text
resource.updated  /projects/acme/security.md
└── implementation.check_readiness
    └── workflow.started  wf-abc123xy
        └── notify-owner.notify
            └── message  "Implementation is ready"
```

## Loop protection

**A runaway chain stops the whole automation engine in the affected ting.** Preserve every individual enable setting. For example, A updates a status, B generates a report and C edits a file watched by A. The first invocation identifies where the chain began. Any of the three rules or their interaction could explain the loop.

Track three independent limits across workers, commits, retries and restarts.

| Limit | What it catches |
| --- | --- |
| Causal depth | A handler or cycle repeatedly produces the next triggering event. |
| Causal fan-out | Many shallow branches under one root event create too many total invocations. |
| Execution rate | Several unrelated roots together exhaust the ting's execution budget over a time window. |

Bound concurrency per automation and per ting to protect the shared worker pool. Check the three loop limits before dispatch. When a limit trips, atomically persist the stopped state, diagnostic and one `automation.stopped` event for that transition. Concurrent workers must observe the same stop. Preserve enough of the offending trace to explain the stop after detailed logs expire. For a rate incident involving several roots, record the time window and representative traces. A normal handler exception remains an individual failure.

An authorized operator can inspect `status`, trace the chain, fix or disable the relevant automation and explicitly start the engine. The engine stays stopped until then. Prefer conditional writes, transition signals and idempotent stage keys so stable inputs settle without another event. Deduplicating one source event alone cannot stop a handler that keeps generating fresh events.

Initial ceilings are 12 levels, 128 invocations per root and 600 attempts per rolling minute per ting. A large import can exceed the rate budget. Pause first and reconcile in batches. Unconfigured handlers serialize per automation. [Handler concurrency](automation/processors.md) permits overlap. The scheduler admits two script steps per ting and two to eight globally according to host parallelism. Manual executions and synchronous `automation test` runs share a separate eight-slot admission limit before HTTP dispatch. See the [parallelism benchmark](../tests/automation_benchmark.py).

## Acceptance scenarios

1. Save an automation, restart and compare its discovered subscriptions. A dynamic decorator fails validation with a source location. Discovery runs no user code.
2. Move a review between projects. Evaluate both affected projects once in one handler even when several selectors match. Check the same target and category through agent subscription discovery.
3. Approve three reviews and tail the waiting reason. Approve the fourth and observe one task or one owner notification. Replay the event and then edit the approved document. Verify deduplication and approval invalidation.
4. Revoke permission or change a reviewed file during evaluation. Verify rollback and an intelligible outcome. Restart after publication but before checkpoint advancement and confirm there is no second effect.
5. Follow concurrent runs, disconnect, resume and inspect a failure after detailed logs expire. Verify that a revoked reader loses access and that the surviving causal references still explain the event.
6. Exercise self-triggering, two-handler cycles, wide fan-out and excessive rates across independent roots. Verify one protective stop, a useful trace, unchanged individual settings and uninterrupted agent delivery and execution in other tings.
7. Stop during a run, perform a bulk import and restart the daemon. Verify the stop and reason survive, the interrupted run cannot publish, and starting skips paused events. Check explicit reconciliation and replay separately. Confirm a disabled automation stays disabled.
8. Install scripts and an unrelated configuration subtree in a closed project. Check full and incremental validation, subsystem rejection of a malformed definition, broad versus explicit subscriptions, and a move across the configuration boundary.

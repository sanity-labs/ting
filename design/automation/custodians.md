# Custodians

Draft · [Overview](README.md) · [Execution and recovery](execution.md)

A custodian is a single agent invocation with a mission. A mission can span hundreds of model turns, thousands of tool calls, many context compactions and several server restarts. Completion ends the invocation. A subsequent mission starts fresh.

## Launching a custodian

The automation is the actor. The script picks a prompt file, a [model role](models.md) and a mission on each call. The prompt is plain text. Its contents serve as system instructions. It needs no front matter, model setting, identity, installation or registry entry.

```python
from ting import custodian

result = custodian(
    prompt="prompts/librarian.md",
    role="flash",
    mission="Check the current name in /knowledge/glossary.md against /changes/name.md.",
)
```

For a collection-wide review the same automation can use the same prompt with `role="review"`. The [change notice example](README.md) chooses between those roles using evidence about the size and difficulty of the job.

### Where prompts live

```text
/.config/
  models.toml
  scripts/
    automations/
      memory.py
      digest.py
      prompts/
        librarian.md
        historian.md
```

The `prompts/` folder is a convention. Resolve relative paths against the calling script's directory. An absolute path can point to any authorized text file in the same ting. An inline script with no source path uses an absolute path. Only direct Python children of the automations directory are discovered as definitions. No special prompt discovery is needed.

Here is a complete `prompts/librarian.md` example.

```markdown
Read the relevant primary sources and the articles they affect.
Check indirect references and historical exceptions.
Preserve human corrections. Cite the evidence for each material change.
Record coverage and anything unresolved in the requested review file.
Finish with a concise account of verified changes, uncertainties and sources.
```

A prompt is reusable across automations and model roles. Record its resolved file ID and content revision with the mission. Protect changes to approved instructions as described in [enablement](automations.md). Keep mission data separate. A change notice supplied by a participant should be evidence the custodian reads under its instructions.

Each invocation inherits the caller's IAM, ting and authority. The script may inspect the returned report, make a Decision, launch another custodian or finish. A prompt has no inbox or conversation. A new launch gets fresh context even when the same file and role are reused.

## Inside tingd

Use Rig’s [AgentRun](https://docs.rs/rig-agent/0.48.0/rig_agent/run/struct.AgentRun.html) stepper. Rig prepares requests, pairs calls with results and decides the next step. Ting supplies the approved model and the same Bashkit execution path as `ting exec`. No database transaction spans a model request.

Save the Rig checkpoint, tool receipt and any edits in one commit. For example, a crash after appending a paragraph must leave both the paragraph and the result available on restart, or neither. A tool failure commits only the error and checkpoint. The custodian decides whether to issue a new call. An interrupted inference resumes from the last saved result on the same provider and model. A lost reply can incur another inference charge. Transient failures save a retry time and release the worker. Check Rig’s checkpoint format before upgrading the pinned runtime.

Model inference is a host service. Give the agent a Bashkit command tool operating on the same virtual filesystem and Ting operations available to the caller. Keep the shell sandbox, resource validation, command limits and attribution. No agent-controlled host shell, external credentials, arbitrary network access or ambient access to other tings. Initially keep orchestration in the parent script and prevent recursive custodian launches from tools.

```text
Load prompt revision, resolved model, mission and caller
             │
             ▼
     Prepare model context ◄───────────────────────────┐
     Compact when needed                               │
             │                                         │
             ▼                                         │
       Ask model for next action                       │
             │                                         │
             ├── Tool request(s) ──► Execute and log ──┘
             │
             └── Final response ──► Verify report and outcome
                                             │
                                             ▼
                                  File report and end mission
                                             │
                                             ▼
                                     Resume the script
```

Each model turn can request tools. Execute calls in order initially. Persist the requested calls before running them. Return the actual command output, exit status, truncation markers, conflicts and committed references to the model. Keep going until the mission yields a final response or an explicit interruption. An ordinary tool failure is an observation the agent can work with.

**There is one final report per terminal mission.** Store it in the parent run's history. Expose `status`, `report`, `call_id` and committed effect references to Python. Keep large effect lists pageable. Distinguish completed, partial and blocked results. For cancellation or infrastructure failure record a host-generated account of progress if necessary. Deliver a terminal error only if the parent still has authority to resume. A temporary pause keeps the same mission open.

## Surviving a long review

A suspended Monty checkpoint holds the caller's place. The agent needs a separate recoverable record of its own. Keep its pinned prompt, role, resolved model, mission, turn history, latest compacted context, unresolved tool requests, results, usage and progress until the mission terminates.

- Give each tool call a stable key within the mission. Store each successful command's effects, receipt and result together. Recover a lost acknowledgement from the receipt. A recorded command must never run twice because the process died before the next model turn.
- A tool command gets a fresh snapshot and one atomic commit. Several commands can observe different revisions. Carry the revision from a read into a later guarded edit. A blind overwrite in a separate command cannot detect intervening human edits on its own. Provide a revision check inside the writing command or a conditional write primitive.
- Before compaction, persist a checkpoint of the mission, exact source IDs, coverage, pending changes, conflicts and next steps. Keep authoritative tool receipts outside the summary. Persist compaction inputs and outputs according to the history policy. Recovery uses the last complete checkpoint and any later recorded turns.
- Release worker capacity between turns and while waiting for inference. Schedule work fairly across tings. Show progress, costs, throttling and the reason for any pause. Support intervention. A short command deadline applies to that command. Avoid a fixed small turn count for the whole mission.
- Recheck authorization before model dispatch, tool execution and publication. After cancellation, reject stale results and further effects. Preserve committed work and show where execution stopped.

### Context and prompt reuse

Before each model turn, Rig estimates the prepared request including tools. Compare that with the last measured context plus new tool results. Use the host’s declared window. The per-model `compact_after_tokens` threshold defaults to 400,000 current tokens for windows of at least 1,000,000 tokens. Smaller models use the whole available window. Always leave room for a reply. Keep the approved prompt and mission pinned and project the remaining settled turns into a temporary Rig conversation. Tag the earlier summary from the trusted checkpoint so Rig can roll it forward. Rig chooses a cut that keeps tool calls paired, builds a separate bounded summary request, validates the response and applies it only to the unchanged prefix. Retain recent exchanges verbatim when space allows. Resume from that history under the same mission ID and keep the existing receipt log, edit guards and usage totals.

Keep the model, tool declaration and message order stable. Scope OpenAI cache keys and OpenRouter session IDs to the opaque mission ID. Use Rig’s short cache setting on Anthropic and OpenRouter, letting Rig omit markers on automatic upstreams. Leave custom gateways on their native settings. Summary requests have a different prefix and receive no mission cache hints. A cache miss just after compaction is expected. Inspect per-turn cache reads and writes when reported.

## How to substantiate “every relevant article”

For a large collection, make the review itself useful shared work. A review file can record the notice, the initial collection version, a list of article IDs and revisions, and one disposition per article. Group it into part files if needed. Record which articles changed, which were examined and left alone, and which need human review. Link the relevant evidence.

Enumerate the agreed scope. Use search to prioritize reading. Follow references and check indirect implications. Revisit changed or newly discovered articles before closing the review. Record the final cutoff, deleted or moved articles, and unresolved concurrent changes. A verified inventory establishes what was examined. Semantic completeness remains a judgement.

A script can compare the inventory and the dispositions independently of the agent's prose. Make missing coverage visible as partial work. A later invocation can continue from the review and the current articles without inheriting the earlier conversation. No private automation state directory is required.

## Example of recovery

Suppose the model requested three edits in turn 211. Tool 1,407 committed the second edit and its receipt just before a restart. On recovery Ting loads the last context checkpoint, reads the recorded response for turn 211 and finds receipts for the first two edits. It supplies those results and runs only the outstanding third command after checking authority. If a human changed that article meanwhile, the revision check fails. The model can read the updated version and choose a different edit in turn 212.

When the agent eventually finishes, store the final report and make the parent runnable together. If Ting then restarts before Python can use the report, the script receives the recorded result. No agent needs to be recreated for that call.

## Bulk edits and history

The current worker limits causal depth, downstream invocations per root and attempts per minute. Thousands of tool calls in one mission are still one invocation. Hundreds of committed changes can independently trigger hundreds of downstream runs. A legitimate review can reach today's fan-out stop even with no cycle.

Preserve causal links and existing protection pending a separate decision on bulk handling. Consider opt-in batching for subscribers that process current state, with the full affected range and a way to enumerate every source. Retain event-by-event delivery for handlers that require it. Show queued, combined and skipped work distinctly. Test a real cycle and a wide finite review separately before changing limits.

Make a run expandable into missions, model turns, supplied context, tool calls, results, compactions, usage and reports. Keep evidence references and receipts distinct from model claims. Log the actual exchanged context, excluding secrets such as provider credentials. Apply current access checks before displaying details. Retention for full transcripts needs its own storage budget. Mark expiry and truncation. Never evict required recovery data while work is pending.

## Review checks

Exercise a simulated mission with 400 turns and 3,000 tool calls. Restart during compaction and immediately after an edit. Correct an article between read and write. Stop the engine with a provider request outstanding. Verify that completed effects occur once, the report reflects partial work, and the next independent mission receives no previous model context.

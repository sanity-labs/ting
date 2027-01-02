# Automations and communal memory

Design drafts for discussion · 1 January 2027 · Based on Ting `2f8ff41`

A change notice arrives. Someone needs to find every affected article, correct it, and explain what remains uncertain. That may take hundreds of model turns. A week later another person should be able to see why an article changed and follow the evidence back to the notice.

The **automation** owns the work and has a stable IAM. Its **script** sets the procedure and chooses a model role for each job. A **Decision** answers a bounded question. A **custodian** carries out a mission with tools, files a report and ends. The next mission starts with fresh context. The project's lasting knowledge lives in ordinary Ting resources.

Start with the [implementation plan](implementation.md) for sequencing, acceptance tests and review decisions. See the [implementation notes](implementation-notes.md) for current behaviour, tradeoffs, tests and remaining work on the feature branch.

## Read and review separately

| Draft | What it owns | Contract with the other layers |
| --- | --- | --- |
| [Automations](automations.md) | Identity, name, enablement, events and schedules | Starts a run with an actor, approved code and a cause |
| [Processing collections](processing.md) | Proposed grouping, per-resource message flags, batching and deadlines | A successful return acknowledges the entire pinned batch |
| [File processors](processors.md) | Selection, order, concurrency and flags | A successful return acknowledges exactly one content revision |
| [Python API](python.md) | Operations shared by manual scripts and handlers | Makes it clear which calls end a transaction |
| [Durable execution](execution.md) | Checkpoints, transactions, retries and operations | Returns a recorded result or error to the waiting script |
| [Models and roles](models.md) | Host connections and per-ting preferences | Resolves an ordered list of provider and model pairs for a role |
| [Decisions](decisions.md) | Questions, evidence, answers and model adapters | Returns a typed judgement without performing the action |
| [Custodians](custodians.md) | Prompt files, missions, tools, compaction and reporting | Runs under the caller's IAM and returns one report |

These are proposed contracts. Syntax and defaults remain open for review. For shipped behaviour see [event automations](../automations.md), [script execution](../execution.md) and [identity](../identity.md).

## Walk through a change

Suppose a published notice changes the name of a product but preserves the old name for a legacy edition. Updating all occurrences blindly would introduce errors. The notification is explicit, so the automation always commissions a review. A Decision helps the automation select a role. Only a clearly local, uncomplicated correction takes the quick route. Either way, the automation uses the same librarian prompt and retains the same IAM.

```python
# ting: name = Knowledge maintenance
"""Keep articles consistent with published change notices."""
from ting import subscribe, custodian, decision, message

@subscribe("/changes/*.md", events="message", exclude_self=True)
def maintain(event):
    notice = event.reference
    assessment = decision(
        state={"subject": event.tldr, "body": event.body},
        questions={
            "simple": {
                "type": "binary",
                "instructions": "Is this explicitly limited to one straightforward correction?",
                "criteria": {"true": "One clear fix without exceptions.",
                             "false": "Broad, ambiguous, conditional or incomplete."},
            },
        },
    )
    simple = assessment.answers["simple"].probability
    result = custodian(
        prompt="prompts/librarian.md",
        role="flash" if simple >= 0.95 else "review",
        mission=f"""Read notice {notice} and its thread. Check every article
        under /knowledge for implications, including indirect references.
        Update the affected articles and cite the notice. Preserve historical
        uses. Record coverage, exceptions and sources in /reviews/{event.id}.md."""
    )
    if result.status != "completed":
        message.reply(notice, f"Review incomplete. {result.report}")
```

The threshold is illustrative. The exception for historic editions is a reason to choose the review role. Even a mistaken classification leaves the required review in place. If inference fails, retain the notice as outstanding work. The handler ignores its own replies.

Enabling records the approved script, prompt revision and role definitions. Each async call creates a checkpoint. The review is an ordinary file people can inspect and correct. The final report and actual edit receipts belong to the run. For a formal completeness claim, compare the article inventory with the recorded dispositions as described in [Custodians](custodians.md).

## Try to break the design

| Scenario | Expected result |
| --- | --- |
| Another automation uses the same librarian prompt | Different IAM and history, fresh context, same reusable instructions |
| Restart after edit 1,407 but before its result reaches the model | Restore that tool result and continue without repeating the edit |
| Someone corrects an article during review | Detect the changed revision, reread and reconsider it |
| A new notice arrives while the first mission is running | Retain it and expose its position in the backlog |
| The model cannot resolve a contradiction | Record the uncertainty and ask for human review |
| A Decision provider fails before routing | Retain the pending work, show the failed step and allow recovery there |
| An approved prompt is edited or the engine stopped mid-mission | Prevent further effects under the old authorization and show partial progress |
| A thousand article edits trigger other handlers | Preserve causality and make any protective stop and backlog visible |

## Review order

First settle the transaction boundary and recovery examples. Then review the identity and trigger rules alongside the Python surface. Review the shared model catalogue and role resolution. Finally check the two asynchronous operations against that common contract. The timer and ordinary IAM designs can proceed independently of the choice of inference provider.

Open questions worth settling before implementation include how to expose a long-running manual call over today's synchronous CLI, how to handle a backlog of downstream handlers during bulk work, and how long to retain model transcripts. The individual drafts offer defaults for discussion.

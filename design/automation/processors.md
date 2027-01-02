> Historical schema 18 design. Use [collection processing](processing.md) for the current API.

# Ordered file processors and concurrent handlers

A subscription consumes each matching event. A processor brings matching files up to date. Both run ordinary Monty handlers with the automation IAM, grants, durable calls, run history and scheduler. The automation file remains the channel for health events. No new notification destination is needed.

```python
from ting import process, resource, subscribe

@process("/mail/**/*.md", flag="processed:correspondence",
         concurrency="folder", order="createdDate")
def correspondence(item):
    text = resource.read(item.id, revision=item.content_revision)
    print(item.kind, item.path, len(text))

@subscribe("/support/**", events="message", concurrency="any")
def incoming(event):
    print(event.seq)
```

## Execution

* A handler is the unit of concurrency. Overlapping subscriptions still produce one invocation per event per handler. Explicit `one` serializes that handler in publication order. `any` permits overlap. Stacked subscriptions must agree. Schedules on that handler share its policy. Existing handlers with no explicit policy retain their shared file-wide serialization for compatibility.
* Processors default to `one`. `folder` serializes each immediate parent path independently. `any` allows independent files to overlap. The scheduler determines actual capacity. A suspended invocation retains its place while releasing its execution worker. Never concurrently process the same resource under the same flag, even after a move.
* A processor takes one absolute file selector. Glob syntax follows subscriptions. Skip root configuration, directories and archived content. The parent determines ordering and concurrency only. Flags follow the resource through moves.
* Order available new files by full path (`lexical`, default) or creation time ascending (`createdDate`, ties by path). Within a folder this orders by basename or arrival date. Order governs selection. Parallel work may finish out of order. A late arrival cannot rewind processing. Coalesce outstanding edits to the latest content. Changed files have no historical ordering guarantee.
* Each file gets its own invocation. At enable, after restart and on tree changes, discover outstanding work from current resources and their flags. No cursor over filenames. Use subscriptions when every intermediate version matters.

The scheduler serves queued events and continuations before taking another file. Among eligible processors it picks the least recently dispatched handler. Bulk processing leaves room for one maximum fan-out (128 attempts) in the existing rolling budget of 600 attempts per minute per ting. A full budget defers new files until capacity returns. The existing loop protection still applies to cascades.

## Flags and completion

A named flag asserts something about one content revision. The latest assertion survives edits and restores. Keep who and when, and retain a history of sets and clears. A superseded approval never approves new content. Existing Monty flag membership and `approved` mean current. Earlier assertions discarded by older servers cannot be reconstructed.

| Flag on the selected file | Work |
| --- | --- |
| Absent or explicitly cleared | `new` |
| Superseded | `changed` |
| Current | None |

The processor requires resource.write. The last successful step acknowledges the input revision atomically with its effects. Capture the resource ID, path and content revision at claim time. Never acknowledge newer content or overwrite a newer assertion. Use a distinct flag for a new pass. Keeping the same flag preserves coverage through code changes. Writers may acknowledge manually, or clear the flag for fresh processing. Flags are coordination signals, not access controls.

A terminal error leaves the file outstanding. Suppress automatic retries of the same failed input. With `on_failure="pause"`, block only its serialized stream until repair or acknowledgement. Default `continue` lets subsequent files proceed. Operators can inspect failed runs, correct the input or flag it, or use reconciliation to retry. Earlier committed effects survive failures. Make effects safe to repeat. Use immutable inputs and pause for ordered projections such as integrating successive commits into a shared knowledge base.

## Verification

Exercise edit, restore, move, clear, replacement and flag history. Verify lexical and creation order, nested folders, overlap, superseded inputs during a slow call, restart, backlog catch-up, isolated failures and explicit recovery. Check existing activation and approval boundaries, schedules, subscription deduplication, causal limits and the idle-host delivery benchmark.

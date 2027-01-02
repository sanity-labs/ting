# Select events and read handler inputs

Use literal selectors and event types as in `ting feed subscribe`. Broad paths skip root configuration. A function may stack subscriptions and one schedule. Overlap fires once per event. Ignore your own effects with `exclude_self=True`.

```python
from ting import message, subscribe

@subscribe("me", events="message", exclude_self=True)
def acknowledge(event):
    message.reply(event.reference, "Received")
```

Inspect `repr(event)` in a dry run. The record includes

- `type`, `id`, `seq`, `ting`, `reference`, `created_ms`, `actor` (alias `sender`).
- `targets` with `id` and `path`. Moves include both paths. `matches` adds `subscriptions` with `target`, `events`, `because`. Direct IAM matches have null paths.
- `tldr`, `body`, `has_body`, `to` (direct actors), `thread_id`, `reply_to`. Text and thread fields can be null. Some posts include `resources` with IDs and references.
- Workflow events include `workflow` with `id`, `state`, `assignee`, `description`. Automation effects include `cause` with `run`, `event`, `root`.

Check current state before acting. See `ting skill monty-read` and `ting skill automation-runs`.

## Concurrency and file processors

`@subscribe(..., concurrency="one")` runs one event at a time per handler in publication order. Use `"any"` for independent work. Stacked subscriptions share the same policy. Omit the option on all subscriptions to keep the shared lock with other unconfigured handlers in that file.

Use `@process` for existing and future files when only the latest outstanding content matters. Give it a separate function and grant `resource.write`.

```python
from ting import process, resource

@process("/mail/**/*.md", flag="processed:mail", concurrency="folder",
         order="createdDate", on_failure="pause")
def index(item):
    text = resource.read(item.id, revision=item.content_revision)
    print(item.kind, item.path, len(text))
```

For rolling memory, keep one `.status` per folder outside the glob. Read it alongside the pinned input. Retain source IDs so a changed observation can replace an old conclusion. After a custodian returns, check its status and reread the summary’s ID and revision. Raise on a conflict. Write the replacement in the final script step so summary and flag commit together. Use `one` if every folder updates a shared document. Use `any` for independent outputs keyed by resource ID.

- The glob selects files. `one` (default) serializes the handler, `folder` each immediate parent path, `any` independent files. Async waits keep the slot. New files are selected by path (`lexical`, default) or oldest first (`createdDate`, path breaks ties). Parallel completion can differ.
- `item.kind` is `new` (flag absent) or `changed` (superseded). Also available are `new` (boolean), `folder`, `flag` and `previous_revision`. Current flags skip work. Use a new flag for a fresh pass. Moves preserve flags.
- Returning normally sets the flag on the input revision. Raise an error for incomplete work. An edit during a run leaves newer content outstanding. Keep outputs outside the glob. Earlier commits survive failure.
- Failure holds that input. Default `continue` admits later files. `pause` holds its serial stream. Inspect with `ting automation explain PATH` and `show NAME`. Repair the file, acknowledge with `ting flag PATH NAME`, or preview retries via `ting automation reconcile NAME` before adding `--apply`. Reconciliation also submits matching subscriptions.

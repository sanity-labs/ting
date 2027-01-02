# Choose triggers, batch messages and control concurrency

Use `@subscribe` for new events and `@process` for existing and incoming items. Use literal paths, quoted globs or stable IDs. Event filters include dot-separated descendants. Broad paths skip root configuration. A function may stack subscriptions and one schedule. Overlap fires once per event per group. Ignore your own effects with `exclude_self=True`.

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

## Groups and concurrency

Each handler defaults to one serial group (`group_by="all", concurrency="group"`). Group by `folder` (immediate parent path) or `resource` (stable ID). Message streams also support `thread` (root ID) and `sender` (IAM). Use `@subscribe("/support/**", events="message", group_by="thread")` to serialize each conversation. A cross-post invokes once per distinct group. `event.group` identifies it and `event.matches` contains only its matches. Stacked subscriptions must agree. Stack schedules only on a single serial group.

`group` allows independent groups to overlap. `one` keeps separate batches but serializes the whole handler for a shared writer. `any` also permits overlap within groups. Async waits retain the slot. Use one handler for outputs that require a single writer.

## Batch files or channel messages with @process

Give `@process` a separate function and grant `resource.write`. It scans existing and incoming work. A new flag starts a fresh pass. Moves and regrouping preserve flags. **A successful return acknowledges every input.** Replace the prints with real work before enabling. Inspect with `ting automation show NAME`.

```python
from ting import message, process, resource

@process("/mail/**/*.md", flag="processed:mail", group_by="folder",
         order="createdDate", on_failure="pause")
def index(item):
    text = resource.read(item.id, revision=item.content_revision)
    print(item.kind, item.path, len(text))

@process("/projects/**/*.ch", source="messages", flag="processed:memory",
         group_by="resource", batch="64KiB", max_wait="30m", exclude_self=True)
def digest(batch):
    for post in batch.items:
        print(post.reference, message.get(post.reference).tldr)
```

- Files default to `lexical` by path. `createdDate` selects oldest first, then path. Edits coalesce. `kind` is `new` (absent) or `changed` (superseded). Items include `group`, `path`, `folder`, `size`, `flag`, `new` and for files `previous_revision`.
- Messages use publication order and paths or stable IDs at posting. A cross-post contributes one item per matched resource, even in one batch. Each has `reference`, `seq`, `sender`, `thread_id`, `resource_id` and that target’s `flags`. Inspect `ting messages --to PATH --bodies`. To reopen one pair use `ting flag PATH FLAG --message MSG_ID --clear`.
- Omit `batch` for single items. A positive count or byte bound always supplies a batch with `id`, `group`, `items`, `count`, `size`, `oldest_ms` and `reason`. Take the largest ordered prefix that fits. Oversized items run alone. Partial batches drain immediately unless `max_wait` is set. A full batch runs early. Later arrivals never reset the oldest deadline. To release the tail now use `ting automation flush NAME --group KEY`.
- For rolling memory, read the previous summary alongside the evidence. Keep a `.status` per folder outside the glob, or one document per channel ID. Use `custodian(..., read_only=True)` for synthesis. After inference verify completion and reread the summary’s ID and revision. Raise on conflict. Publish the replacement in the last step so it commits with every flag. Earlier steps and tool writes survive failure. See `ting skill rolling-memory` for a complete script and prompt.
- Raise on incomplete work. A newer edit stays outstanding. An intervening flag change rejects the entire final step. Default `on_failure="continue"` holds failed inputs and admits later work. `"pause"` holds the group. See `ting skill automation-runs` for inspection and repair.

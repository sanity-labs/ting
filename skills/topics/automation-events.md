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

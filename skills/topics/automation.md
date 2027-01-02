# Install, authorize and verify an automation

Use a subscription for new events, a processor for a backlog or a schedule for periodic work. This example starts implementation when the design is approved. It requires an existing `/project` folder that accepts tasks and a committed `/project/design.md`. Save as `review.py`. Discovery parses declarations without running code.

```python
# ting: name = Review gate
from ting import resource, subscribe, workflow

@subscribe("/project/design.md", events="resource", exclude_self=True)
def check(event):
    design = resource("/project/design.md")
    if design and design.approved:
        workflow.ensure_task(resource("/project"), key="implement",
                             description="Implement the approved design")
```

```sh
ting cp -p review.py :/.config/scripts/automations/review.py
ting automation show review
ting automation enable review --review REVIEW_ID --allow resource.write
ting flag /project/design.md approved
ting automation runs review
```

Inspect the script, triggers, prompt files and destinations. Substitute the returned `review_id` to reject stale approval. Enable requires a regular token. **CLI defaults grant read, write and send.** Reads are implicit. Narrow with `--allow resource.read`, `resource.write` or `message.send`. Re-enable after changes. Automations cannot edit root configuration.

First enable creates a stable IAM, `automation:<ting-id>:<initial-slug>`. The pragma sets its display name. Renames keep the IAM. Disable keeps membership. Removal ends it.

Choose by what should happen to existing work.

- `@process` covers existing and incoming files or channel messages. Batch by count or bytes, optionally with a maximum wait. Use it for knowledge maintenance or extraction. See `ting skill automation-events` for ordering and flags. Try `ting skill rolling-memory` for a working channel digest.
- `@subscribe("/issues/*.md", events="resource.created")` handles new issues. Check the target still exists and use `workflow.ensure_task` with a stable key for triage. Installation leaves old issues alone. See `ting skill triage` for an assigned task per issue.
- `@schedule` revisits work on a clock, such as a weekly review of unresolved tasks.

If the task is missing, inspect `ting automation show RUN_ID` and `ting workflow list --all`. A resource can hold one active task.

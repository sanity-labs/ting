# Install and authorize a Monty automation

Save as `review.py`. Discovery parses declarations without running code.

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

Use `@subscribe` for events, `@process` for outstanding files and `@schedule` for time. See `ting skill automation-events` for file ordering, concurrency and processing flags.

Use `ting skill` with `automation-events`, `schedules`, `automation-runs`, `monty-workflow`, `models`, `decisions` or `custodians`.

# Build workflow automation to assign new issues

Give every new Markdown issue a pending triage task assigned to the maintainer. Use a subscription for future creations. Existing issues and later edits stay untouched. This runs without a model.

Run `ting list actors --all` and replace the sample IAM with a member of this ting. Create `/issues` if needed. In a structured ting, check `ting structure /issues/example.md` for `$workflows: [task]` on the file itself.

Save as `triage.py`.

```python
from ting import resource, subscribe, workflow

@subscribe("/issues/*.md", events="resource.created", group_by="resource")
def triage(event):
    issue = resource(event.matches[0].path)
    if not issue or issue.id != event.group or issue.archived:
        return
    if workflow.get(issue.id):
        return
    task = workflow.ensure_task(issue, key="triage", description="Review and prioritize")
    if workflow.get(task).state == "pending":
        workflow.update(task, assignee="none:iam-7h2k9")
```

`group_by="resource"` serializes each issue independently. The ID check skips a replacement at the old path. `ensure_task` remembers the workflow ID by resource and key, even after completion. The assignment guard requires an unassigned task. Creation and assignment commit together.

```sh
ting cp -p triage.py :/.config/scripts/automations/triage.py
ting automation show triage
ting automation enable triage --review REVIEW_ID --allow resource.write
ting automation runs triage
ting workflow list '/issues/**' --assigned-to iam-7h2k9
```

Inspect the trigger and assignee before substituting the returned `review_id`. To verify in a disposable ting, create a fresh issue after enabling and edit it twice. Expect one task. Inspect failures with `ting automation show RUN_ID`. For historical backfill use a separate `@process` handler with a persistent flag.

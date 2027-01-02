# Automate reminders for stalled tasks in Monty

Save as `/.config/scripts/automations/nudge.py`. Each weekday morning this handler reminds assignees after a day of inactivity. One key per task and activity sequence prevents repeat nudges.

```python
from datetime import datetime, timedelta, timezone
from ting import actor, message, schedule, workflow

@schedule("0 9 * * 1-5", tz="Europe/Oslo")
def nudge(event):
    cutoff = datetime.now(timezone.utc) - timedelta(days=1)
    page = workflow.list("/issues/**", state="in-progress")
    while True:
        for w in page.items:
            if w.assignee and w.active_at <= cutoff and actor.get(w.assignee):
                message.send(w.assignee, f"Update on {w.path}?",
                             once=f"quiet:{w.id}:{w.active_seq}")
        if page.complete:
            break
        page = page.next()
```

Preview with `ting automation test nudge --at 2027-01-04T08:00:00Z`. Inspect `ting automation show nudge`, then use `ting automation enable nudge --review REVIEW_ID --allow message.send` with the returned ID.

`actor.get()` selects self. Pass an IAM or a published actor slug to look up a visible member. Actor records include `slug` and `commands`. Page through `actor.list()` or `workflow.list(pattern="/**", assignee="me")`. Work defaults to active. Activity tracks workflow changes and non-automation resource activity. A staged change has no sequence yet.

`workflow.get(ref)` finds active work by path or resource ID, exact work by task ID. `workflow.update(id, state="pending:in-progress", assignee="none")` guards a transition and clears assignment. Also accepts `description=`.

`message.send(to, tldr, body="", once=None)` returns an ID or `None` for a repeated key. Keys commit with sends per ting and IAM. Reply with `message.reply(ref, tldr, body="")`. In handlers, `signal(project, key, ready, tldr)` alerts the owner on each false-to-true transition.

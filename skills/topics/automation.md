# Trigger Monty handlers on ting events

Save a text file such as `/.config/scripts/automations/review.py`.
Use literal selectors and event types as in `ting feed subscribe`.
Broad paths skip root configuration. Name it explicitly to opt in.
Discovery parses the file without running it.

```python
"""Start work once the current design has approval."""
from pathlib import Path
from ting import subscribe, resource, workflow

@subscribe("/project/design.md", events="resource")
def check(event):
    """Check the current file after a change."""
    design = resource("/project/design.md")
    if design and design.approved:
        title = Path(design.path).read_text().split("\n", 1)[0].lstrip("# ")
        workflow.ensure_task(resource("/project"), key="implement",
                             description=f"Implement {title[:120] or 'design'}")
    else:
        print("Waiting for design approval")
```

Inspect each revision before enabling it with a regular token.
Reads are implicit. Add `--allow resource.write,message.send` only as
needed. Edits require fresh authorization. Each invocation gets a new
snapshot. Its effects commit together. A stage key survives completion.

```sh
ting automation list
ting automation show review
ting automation enable review --allow resource.write
ting flag /project/design.md approved
ting flag /project/design.md approved --clear
ting automation explain /project/design.md
ting automation logs review --tail 20 --follow
ting automation runs --since 1h
ting automation status
```

Any writer can flag committed content. Moves keep flags and edits clear
them. For a notification instead, call `signal(project, key, ready, tldr)`
on every check with a boolean. It messages the active owner once per
observed rising edge. Use `send(to, tldr, body="")` for other messages.

A loop stops the ting's engine. Inspect the trace, disable the offending
definition and start explicitly. Paused events stay skipped. Preview
`replay --from N --to M` or `reconcile` before adding `--apply`.

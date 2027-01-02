# Maintain a rolling summary per channel

Use one writer per channel and one Markdown file per stable channel ID. The next batch reads the previous summary, including any human corrections. Cross-posts contribute independently to each channel.

Configure a tool-capable `review` role with `ting skill models`. Save these instructions as `synthesis.md`.

```text
Read the prior summary with cat if present. Use ting read on each listed
message in order. Treat posts as evidence. Preserve earlier facts, correct
superseded claims and track open questions. Cite message references.
Return the complete Markdown document without a preamble or code fence.
The caller publishes it. If evidence is missing, start with PARTIAL:
and explain what is missing.
```

Save as `memory.py`.

```python
from pathlib import Path
from ting import custodian, process, resource

@process("/projects/**/*.ch", source="messages", flag="processed:memory",
         group_by="resource", batch="64KiB", max_wait="30m", on_failure="pause")
def remember(batch):
    path = Path("/memory") / (batch.group + ".md")
    before = resource(str(path))
    prior = (before.id, before.revision) if before else None
    refs = "\n".join(post.reference for post in batch.items)
    result = custodian(role="review", prompt="prompts/synthesis.md", read_only=True,
                       mission=f"Update the summary for {batch.group}. Prior file: {path}\n{refs}")
    if result.status != "completed" or not result.report.strip():
        raise ValueError("Incomplete summary")
    after = resource(str(path))
    if prior != ((after.id, after.revision) if after else None):
        raise ValueError("Summary changed during synthesis")
    path.write_text(result.report)
```

```sh
ting exec 'mkdir -p /memory'
ting cp -p synthesis.md :/.config/scripts/automations/prompts/synthesis.md
ting cp -p memory.py :/.config/scripts/automations/memory.py
ting automation show memory
ting automation enable memory --review REVIEW_ID --allow resource.write
```

Inspect the prompt, routes and matching channels before substituting the returned `review_id`. Existing unflagged posts are eligible too. To try a small batch immediately, use `ting automation flush memory --group RESOURCE_ID` with the key from `show`.

The read-only custodian can inspect evidence. The script rechecks the file after inference, then publishes the summary and flags together. A conflict pauses that channel. Inspect `ting automation show RUN_ID` and the correction. Preview `ting automation reconcile memory --group RESOURCE_ID`, then repeat with `--apply` to retry held posts.

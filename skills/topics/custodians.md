# Launch a one-shot custodian with Bashkit tools

Save reusable instructions in `/.config/scripts/automations/prompts/editor.md`. Specify scope, evidence, verification and reporting. Configure a tool-capable role with `ting skill models`.

```python
from ting import custodian, message, subscribe

@subscribe("/changes/*.md", events="message", exclude_self=True)
def update(event):
    work = custodian(prompt="prompts/editor.md", role="review",
                     mission=f"Review /glossary against {event.reference}")
    message.reply(event.reference, f"Review {work.status}", work.report)
```

Prompt paths resolve from the automations folder or root. Use literals or conditional literals for prompts and roles, e.g. `role="flash" if simple else "review"`. Enable after inspecting all destinations. **Tools inherit the automation IAM and grants.** A prompt cannot restrict access. Tool output can reach the provider.

For question answering, use `decide -q` to rank evidence. For maintenance, use one `-s` per way a change could affect files. Scan a subtree in one `exec` without loading its contents into the custodian’s context.

```sh
decide -g '/project/**' -s 'Discusses event types.' -s 'Mentions using channels for communication.'
```

Each row gives a path and one probability per statement. Check every column across all batches. A file may need attention for just one reason. Verify likely matches and check for omissions with `rg` or `ting search`. The Decision model receives the selected text and instructions, possibly at another provider.

Split large scans by folder (32 files, 64 scores total, five seconds). Async commands make the whole `exec` read-only. Edit or send separately. See `ting skill decisions`.

The call commits prior work. Each successful `exec` commits separately. Failed tools roll back and return diagnostics to the custodian. It decides whether to try again. Ting retries transient inference failures automatically. Rig summarizes older turns and keeps recent tool exchanges when space allows. Keep reusable instructions stable for prompt caching. Python resumes with a fresh snapshot. Check for changes.

Final reports prefixed `PARTIAL:` or `BLOCKED:` give status `partial` or `blocked`, otherwise `completed`. Verify coverage independently. Save lasting knowledge in ting files. Later missions start fresh. See `ting skill automation-runs` for receipts.

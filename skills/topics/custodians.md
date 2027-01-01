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

For knowledge base updates, ask about the changed behavior to find articles that use different wording. In a read-only `exec`, rank a small section before reading individual articles.

```sh
decide -g '/knowledge/**/*.md' -q 'How are inbox events routed?'
```

The Decision model receives the selected articles and question, possibly at another provider. Only paths and scores enter the custodian’s context. Split larger trees by folder (32 files and five seconds per call). Cross-check exact mentions with `rg`, follow links and read likely matches before editing. Low scores can miss indirect effects. Without a Decision model, use the index, `rg` and `ting search`. Async commands make the whole `exec` read-only. Edit or send separately. See `ting skill decisions`.

The call commits prior work. Each successful `exec` commits separately. Failed tools roll back and return diagnostics to the custodian. It decides whether to try again. Ting retries transient inference failures automatically. Rig summarizes older turns and keeps recent tool exchanges when space allows. Keep reusable instructions stable for prompt caching. Python resumes with a fresh snapshot. Check for changes.

Final reports prefixed `PARTIAL:` or `BLOCKED:` give status `partial` or `blocked`, otherwise `completed`. Verify coverage independently. Save lasting knowledge in ting files. Later missions start fresh. See `ting skill automation-runs` for receipts.

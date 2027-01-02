# Launch a one-shot custodian with Bashkit tools

Save reusable instructions in `/.config/scripts/automations/prompts/editor.md`. Specify scope, evidence, verification and reporting. Configure a tool-capable role with `ting skill models`.

```python
from ting import custodian, message, subscribe

@subscribe("/changes/*.md", events="message", exclude_self=True)
def update(event):
    work = custodian(prompt="prompts/editor.md", role="review", read_only=True,
                     mission=f"Review /glossary against {event.reference}")
    message.reply(event.reference, f"Review {work.status}", work.report)
```

Prompt paths resolve from the automations folder or root. Use literals or conditional literals for prompts and roles, e.g. `role="flash" if simple else "review"`. Enable after inspecting all destinations. **Tools inherit the automation IAM and grants.** Set `read_only=True` to block shared edits, sends and other shared changes for the whole mission. Reads, Decisions and per-exec `/tmp` scratch still work. The script can publish the report with its own grants. A prompt alone cannot restrict access. Tool output can reach the provider.

For question answering, use `decide -q` to rank evidence. For maintenance, use one `-s` per way a change could affect files. Scan a subtree in one `exec` without loading its contents into the custodian’s context.

```sh
decide -g '/project/**' -s 'Discusses event types.' -s 'Mentions using channels for communication.'
```

Each row gives a path and one probability per statement. Check every column across all batches. A file may need attention for just one reason. Verify likely matches and check for omissions with `rg` or `ting search`. The Decision model receives the selected text and instructions, possibly at another provider.

Each `decide` accepts up to 32 files. Multiple calls share 64 scores per `exec`. Provider waits pause the five-second shell budget. Split large scans across executions. Async commands make the whole `exec` read-only. Edit or send separately. See `ting skill decisions`.

The custodian receives the opening of `ting skill shell` automatically. Inspect the tool result for committed effects, warnings and diagnostics. Tool previews share 64 KiB per call, with diagnostics first. Request more for a whole-file read with `{"script":"cat /manual.md","max_output_bytes":262144}`. The optional limit is 1–1,048,576 bytes for this call. It does not enlarge the model context or shell limits. On clipping, `truncated` gives byte and line counts per stream. Count complete output lines only. Narrow reads with `rg -n` or `sed -n` and avoid replaying edits to recover output.

The call commits prior work. Each successful `exec` commits separately. Failed tools roll back and return diagnostics to the custodian. It decides whether to try again. Ting retries transient inference failures automatically. Rig summarizes older turns and keeps recent tool exchanges when space allows. Keep reusable instructions stable for prompt caching. Python resumes with a fresh snapshot. Check for changes.

Final reports prefixed `PARTIAL:` or `BLOCKED:` give status `partial` or `blocked`, otherwise `completed`. Verify coverage independently. Save lasting knowledge in ting files. Later missions start fresh. See `ting skill automation-runs` for receipts.

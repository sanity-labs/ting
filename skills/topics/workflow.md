# Create, claim, hand off and complete a task

To automate new issue assignments use `ting skill triage`. For an individual task, check `ting workflow list --assigned-to me` first. One active workflow per resource. A board can be a directory. Use `create`
with piped text or a heredoc for a new file. Use `start` on an existing file,
folder or resource ID. Both default to `--type task` and `pending`.

Check `ting structure /guide.md` even for a proposed path. Without a
structure any stored file or folder can host a task. With a structure,
both commands require `task` in that exact target’s `workflows` list
(`$workflows: [task]`). A folder’s list covers only the folder. Ting
checks the final path at commit. Later rule changes leave existing work
intact. See `ting skill structure`.

```sh
ting exec 'mkdir -p /tasks'
ting workflow create /tasks/check.md < brief.md
ting workflow start /guide.md --description "Check links" --assign me
ting workflow list '/tasks/**' --unassigned
ting workflow list --assigned-to me
ting workflow show t-12345:wf-abc123xy
```

Use the returned ID. `--assign me` reserves work. `--claim` also sets
`in-progress`. Claim existing pending work only when unassigned or reserved
for you. If someone wins the race, choose another task.

```sh
ting workflow claim wf-abc123xy
ting workflow update wf-abc123xy --description "Verify all external links"
ting workflow update wf-abc123xy --assign me:iam-def23 --state in-progress:pending
ting workflow update wf-abc123xy --assign me:none --state pending
ting workflow update wf-abc123xy --assign me:me --state in-progress:completed
ting workflow list --state completed
```

## Avoid overwriting someone else's claim

If another actor claims the ticket while you read it, leave their assignment intact. Check `ting workflow show ID`. To take unassigned work use `claim`. To finish only your own work use `--assign me:me --state in-progress:completed` together. Each `expected:new` guard must match. On 409 reread and reassess. A bare value replaces the field unconditionally. In-progress work requires an assignee. `completed` and
`cancelled` freeze the workflow and free the resource. `list --all` includes
past work. Finish active work before deleting or archiving the resource.

Use `ting meta` for the active workflow. Send messages to the resource
only if it accepts them.
Assignees receive events through the handoff or terminal event. See `ting
feed show 421 --subscriptions` for the `system` reason. In `ting exec` use
`set -e` to abort a batch on the first failed command.

# Coordinate work on a file or folder

One active workflow per resource. A board can be a directory. Use `create`
with piped text or a heredoc for a new file. Use `start` on an existing file,
folder or resource ID. Both default to `--type task` and `pending`.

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

Choose the relevant update. A bare value replaces a field. `expected:new`
checks it first. All guards must match or nothing changes. On 409 inspect
the current values. In-progress work requires an assignee. `completed` and
`cancelled` freeze the workflow and free the resource. `list --all` includes
past work. Finish active work before deleting or archiving the resource.

Use `ting meta` for the active workflow. Address messages to the resource.
Assignees receive events through the handoff or terminal event. See `ting
feed show 421 --subscriptions` for the `system` reason. In `ting exec` use
`set -e` to abort a batch on the first failed command.

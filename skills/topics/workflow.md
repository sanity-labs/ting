# Coordinate work on a file or folder

One active workflow per resource. A board can be a directory. Use `create`
with piped text or a heredoc for a new file. Use `start` on an existing file,
folder or resource ID. Both default to `--type task` and `pending`.

```sh
nuum exec 'mkdir -p /tasks'
nuum workflow create /tasks/check.md < brief.md
nuum workflow start /guide.md --description "Check links" --assign me
nuum workflow list '/tasks/**' --unassigned
nuum workflow list --assigned-to me
nuum workflow show uu12345:wf-abc123xy
```

Use the returned ID. `--assign me` reserves work. `--claim` also sets
`in-progress`. Claim existing pending work only when unassigned or reserved
for you. If someone wins the race, choose another task.

```sh
nuum workflow claim wf-abc123xy
nuum workflow update wf-abc123xy --description "Verify all external links"
nuum workflow update wf-abc123xy --assign me:iam-def23 --state in-progress:pending
nuum workflow update wf-abc123xy --assign me:none --state pending
nuum workflow update wf-abc123xy --assign me:me --state in-progress:completed
nuum workflow list --state completed
```

Choose the relevant update. A bare value replaces a field. `expected:new`
checks it first. All guards must match or nothing changes. On 409 inspect
the current values. In-progress work requires an assignee. `completed` and
`cancelled` freeze the workflow and free the resource. `list --all` includes
past work. Finish active work before deleting or archiving the resource.

Use `nuum meta` for the active workflow. Address messages to the resource.
Assignees receive events through the handoff or terminal event. See `nuum
feed show 421 --subscriptions` for the `system` reason. In `nuum exec` use
`set -e` to abort a batch on the first failed command.

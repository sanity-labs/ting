# Workflows

A workflow coordinates work on exactly one stored resource in one space. Its
`wf-` ID names the work, and its `res-` ID follows the file or folder through
moves. A board can be an ordinary directory. File suffixes carry no semantics.
The creator and current owner of a resource, authors of text versions and
explicit feed subscriptions remain independent of its workflows.

## Starting work

```sh
nuum workflow create /tasks/check.md <<'TASK'
Check the examples in the authentication guide.
TASK
nuum workflow start /guide.md --description "Review the API examples" --assign me
nuum workflow list '/tasks/**' --unassigned
nuum workflow claim wf-abc123xy
nuum workflow show wf-abc123xy
```

`create` takes UTF-8 file content from stdin and needs an unused path under
an existing directory. `start` needs an existing file or folder. Both accept
`--type task` (the default), an optional `--description`, `--state` and
`--assign`. `--claim` is shorthand for `--assign me --state in-progress` and
conflicts with either flag. Assignment alone leaves the task pending.

Check exclusivity even when recording already finished work. An active workflow
causes a 409 naming it. The space writer checks this under the same transaction
as creation and enforces it with a partial unique index by resource ID.
An initially terminal task emits just one workflow event. The resource is
immediately available for another workflow.

## Task rules

Pending work may be unassigned or reserved. In-progress work needs an assignee.
Completed and cancelled are terminal, immutable and retained. List active work
by default. Use `--all` for history or `--state completed` for a specific state.
`--assigned-to me` selects my work. Resource search filters and `nuum meta`
reflect the active workflow. Workflow-only edits leave file versions alone.

```sh
nuum workflow update wf-abc123xy --assign none:me --state pending:in-progress
nuum workflow update wf-abc123xy --assign me:iam-def23 --state in-progress:pending
nuum workflow update wf-abc123xy --description "Include the sample client"
nuum workflow update wf-abc123xy --assign me:me --state in-progress:completed
```

Each assignment or state patch accepts a replacement or `expected:replacement`.
`none` means no assignee, `me` resolves to the caller, and equal sides assert a
condition. Check every guard against the same original record before applying
any fields. Fail with 409 and visible current values on mismatch. Validate the
combined result. Clear the description with an empty string. `claim` requires
pending work assigned to nobody or to the caller and sets both fields.
Only a workflow ID can mutate existing work, so a late update cannot affect
its successor. Unconditional handoffs are allowed.

The CLI, shell builtin and space resource API share these operations. Reading
requires membership and `resource.read`. Mutations also require `resource.write`.
Use the existing actor visibility and membership checks. No workflow grants
access. Scripts can stage several operations, read their effects and commit
them together with edits and messages. Prevent deletion or archival from
stranding active work. Preserve terminal history after resource deletion.

## Delivery

Workflow events target the attached resource. Address questions and subscribe
using that resource. The space records assignment intervals in event sequence
order, inclusive at **both** ends. A handoff reaches both actors, even when
unguarded. A terminal event ends responsibility. Later activity on the same
file follows the new assignment only. Resolve eligibility at publication,
including for messages, edits, moves and historical reply authorization.

`system` is a reserved feed explanation. Include the relevant workflow IDs
when explaining a delivery. It has no subscription row, selector or unsubscribe
operation. An assignee receives events throughout the interval, including their
own and catch-up beyond the ordinary subscription window. The router merges
direct, system and explicit matches into one delivery per source event.
`nuum feed subscriptions` and resource subscriber lists show explicit
subscriptions only. Existing feed visibility and body rules apply.

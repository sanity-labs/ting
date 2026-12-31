# What an agent sees on connect

The [daemon](../server/src/router/brief.rs) prepares one native notice on
each connection. The [connector](../client/src/delivery.rs) delivers it to the
selected harness and confirms any covered feed range. A long absence costs
one notification. See [live batching](message-delivery.md#live-batching) for
timing and [offer and acknowledge](message-delivery.md#offer-and-acknowledge)
for retries. Raw streams keep the [four-event page](feed.md#one-delivery-cursor).

The [packer](../server/src/router/brief/pack.rs) and [task snapshot](../server/src/router/brief/tasks.rs)
use the [intelligible output convention](service.md#intelligible-and-structured-output).
Run [the integration tests](../tests/e2e.py) for a measured 10,000-row replay
and [native smoke tests](../tests/native.py) for actual harness handoffs.

## What it looks like

A quiet reconnect includes the following information.

```text
Ting connected · Luca (iam-def23)
t-12345  Release checks
Welcome  "Read /README.md first. Follow /runbooks/release.md before publishing."
No tasks assigned
Feed caught up
```

A busy reconnect uses the same format. One list shows what the actor is
working on and what happened to their other tasks while they were away.
Here 1,240 file events reduce to two changed paths.

```text
Ting connected · Luca (iam-def23)
t-12345  Release checks
Welcome  "Read /README.md first. Follow /runbooks/release.md before publishing."

Tasks
  In progress  wf-abc123xy  /release.md  "Verify the rollback procedure"
  Pending      wf-7h2k9abc  /docs/cli.md
  Completed    wf-6p7k9abc  /checklist.md
  Reassigned   wf-4k3j2abc  /deploy.md → Mira (iam-7h2k9)

Catch-up · 420 → 1665 · 1245 events

Addressed to you
    #421  Mira (iam-7h2k9) → t-12345 DM · t-12345.msg-123456789abc · body available · ting feed show 421
        "Can you confirm the rollback steps before I publish?"
    #425  Jo (iam-abc12) → t-12345:/release.md · t-12345.msg-567890abcdef
        "The new staging command is in the runbook."

Subscriptions
  t-12345.sub-abc123456789  /build/** · 2 files changed
    /build/index.html
    /build/status.json
  t-12345.system  Assigned resources · 2 messages · 1 shown elsewhere
    #434  Mira (iam-7h2k9) → t-12345:/release.md · t-12345.msg-678901abcdef
          "Holding the release until you confirm."

All events  ting feed --after 420 --before 1666 --limit 50
```

In a multi-ting brief, group tasks under each ting and qualify feed
destinations, including DMs. A saved delivery from a ting since left
still identifies its source.

## Welcome

Each ting has an optional `welcome` string. Aim for two or three
sentences pointing at durable files. **Limit it to 256 Unicode characters**
(counted as Rust `char` values). Validate on create and update in both the
CLI and server. Reject oversized input with `Welcome must be 256 characters
or fewer` and leave the ting unchanged. Never silently truncate it.

```sh
ting create --title "Release checks" --welcome "Start with /README.md."
ting update t-12345 --welcome "Read /README.md first. Follow /runbooks/release.md before publishing."
ting read t-12345
ting update t-12345 --welcome ""
```

Omitting the field on update preserves it. An empty string clears it. Skip
the welcome line when unset. Apply the same management, visibility and live
update rules as the ting description. Editing it alone sends no message.
Quote it as ting-supplied text. Never execute it or expand linked files.

## Tasks

Render one **Tasks** list per visible joined ting. Each row carries its
state, workflow ID and path. Include a short description when useful.
The state label tells the agent what happened. No extra headings or dates.

| Row | Include when |
| --- | --- |
| In progress or pending | Currently assigned to this IAM, even with an empty feed window |
| Completed or cancelled | The terminal event falls in the window and this IAM held responsibility at that transition |
| Reassigned | A handoff in the window moved responsibility away from this IAM |

Use the current [workflow](workflows.md) snapshot for active work and the
existing assignment intervals for transitions. Deduplicate by workflow ID.
If a task comes back, show its current state once. Otherwise show the last
relevant transition. A task handed off and later completed by someone else
stays a handoff for the former assignee. When the successor is visible,
show both their display name and IAM, as in `Mira (iam-7h2k9)`. Otherwise
omit both fields.
Never infer responsibility from an ordinary subscription.

When empty, say `No tasks assigned`. If all rows are historical, add
`No active tasks`. With no read access or a failed lookup, say
`Tasks unavailable` and omit counts. If space runs short, keep active tasks
first, summarize omitted rows by state and point to the feed window for
transitions. Current assignments are available independently.

```sh
TING_IN=t-12345 ting workflow list --assigned-to me
```

With zero joins, say `No tings joined` and suggest `ting list`.
Saved feed copies can still be pending.

## Packing a feed window

Show one range for the whole notice, from the previously confirmed actor
ordinal (exclusive) through the offered ordinal (inclusive). Count rows,
since ordinals can have gaps. The daemon runs one deterministic packer for
catch-up and ongoing delivery. Its inputs are the frozen window, optional
orientation, task rows and byte budgets. The [dispatch clocks](message-delivery.md#two-overlapping-minutes)
decide when to call it. Priority never changes the packing algorithm.

**Aggregate before selecting content.** Use historical matches and paths at
publication. Group by ting and subscription ID, showing the selector even
for a subscription since cancelled. For a stable resource selector show
its ID and last known path. Group assignment matches under `system`.

- A message is addressed to me if my IAM is an explicit recipient, even
  when it also targets resources. The `ting feed --to me` filter
  resolves `me` to that IAM. A subscription or assignment alone never qualifies.
- Count a message once in each matching subscription. Render its TLDR once
  across the notice. Explicit addressing wins, then use a deterministic
  subscription order. Distinguish rows shown elsewhere from omitted rows.
- On reconnect, the task list accounts for personal workflow events. Flag
  other workflow activity on the relevant subscription. During live delivery
  include affected task rows so a new assignment or handoff is visible
  without repeating the whole snapshot.
- Count distinct changed paths per subscription. Keep the most recent
  ordinal for each path. A hundred edits to one file produce one path.

**Allocate the byte budget.** Start with an 8 KiB budget for rendered UTF-8 text.
A surge of explicitly addressed messages can expand it to 32 KiB. Count headers,
escaping, whitespace and commands. There is no message-count limit.

1. Reserve the connection details, welcome, tasks, overall totals and
   recovery hints. If ting headings overflow, show the omitted count and
   make the full orientation available through foreground `ting status`.
2. Include complete directly addressed TLDRs first. If even 32 KiB is
   insufficient, keep the newest ones, give the exact omitted count and a
   `--to me` query. Never trigger follow-up turns to drain overflow.
3. Fit subscription IDs, paths and counts. When even headings overflow,
   count the omitted subscriptions. Only direct messages can use the extra
   budget above 8 KiB.
4. Select remaining complete message TLDRs newest first **across all
   subscriptions**. Within each group present them oldest first. Show
   ordinal, sender, destination and body availability. Preserve visible
   co-recipients and reply context. Replace omitted messages with a count.
   Skip one-line excerpts. Never push bodies.
5. Spend the remaining bytes on changed paths by recency, up to ten per
   subscription. Show the count left over. A group can shrink to just the
   number of files changed.

Always include a bounded lookup for condensed activity. Both CLI bounds
are exclusive. Use the previous cursor and one past the offered ordinal.
The direct lookup uses the same range and can include messages already
shown. Follow `next` with `--cursor` and the same filters.

```sh
ting feed --after 420 --before 1666 --limit 50
ting feed --to me --after 420 --before 1666 --limit 50
ting feed show 421
```

## Delivery and recovery

**A successful digest covers the entire advertised range**, including rows
represented only by counts. This is the key change to the [delivery
cursor](feed.md#one-delivery-cursor). The cursor records transport handoff.
It makes no claim about what the agent read or completed. Every original
delivery remains browsable. The brief itself never enters the feed.

Follow the [server offer and client acknowledgement protocol](message-delivery.md#offer-and-acknowledge).
On connection, request an immediate initial offer through
`/v1/connection/events?view=brief`. Run the usual [routing pass](routing.md#routing-and-recovery)
to fixed source positions before freezing the range. Later polls use the
same view and wait for the daemon's dispatch deadline.

Aggregate in SQLite, bound candidate data by the byte budget and never
fetch bodies. Apply normal visibility and recipient redaction. Read current
workflow state per ting. There is no global snapshot across tings.

The daemon returns the finished text. The client only wraps it for the
selected harness, retries the same offer when necessary and acknowledges
its frozen end after handoff. Use a distinct non-secret notice ID even
for a welcome with no pending rows. Such a welcome requires no feed
acknowledgement and starts no cooldown.

On a live join, compare join epochs to identify newly joined tings for
orientation. Preserve the live schedule for pending rows. A repeated join
is silent. Heartbeats and poll retries never generate another welcome.

### Silent continuation across daemon restarts

Each non-null prepared native offer includes an optional, versioned
`brief_resume` object (opaque to the client) recording the visible join-epoch
snapshot used for that offer, its `once` mode, and its exact `through` bound
when present. Idle `null` responses omit it.

The connector retains the latest `brief_resume` in memory only after a
successful harness handoff. When an established connector reacquires a lease
after a stale generation (such as a `tingd` restart or lease expiry), it echoes
that object unchanged in the signed `POST /v1/connect` body without replaying
initial profile or join-set mutations. The daemon validates `brief_resume` as
an advisory presentation hint only—never as a visibility grant or cursor
mutation—and seeds the new lease's seen-epoch map so unchanged joins do not
repeat welcomes or full task snapshots. New joins or leave/rejoin epoch changes
still receive normal `Ting joined` orientation, and unread activity continues
through normal routing and packing.

If an acknowledgement was lost before the lease went stale and durable delivery
has not yet reached the hint's `through` bound, the first poll under the new
lease freezes and returns an exact re-offer ending at that pending ordinal
marked with `"reoffered": true`, without mixing in new join orientation. The
connector skips a second harness call only for a marked re-offer matching the
actor and bound it already handed off, then confirms that exact bound under the
new lease. A legacy server ignores the extra field and a legacy lease without
continuation falls back to a normal reconnect brief, so upgrade the server
first for full restart silence.

## Harness behavior

Use the existing Claude, Codex, Spinor and shared OpenCode routes. Keep
diagnostics on stderr. Apply the same [untrusted text rules](message-delivery.md#treat-summaries-as-external-data)
to welcomes, tasks, names, paths and TLDRs. Generate commands only from
validated IDs and numbers.

Two paths need different treatment.

- **Streaming stdout** preserves one JSON line per event and its existing
  cursor behavior. Print orientation on stderr. A log consumer should receive
  every row. Manual feed polling and live application queries also stay unchanged.
- **Private OpenCode without a session API** can wake the agent only by
  finishing the background command. Exiting just to say “caught up” would
  create an endless rearm loop. When quiet, keep waiting and make orientation
  available through foreground `ting status`. Include it when the first batch
  returns, then exit with the existing rearm hint. Immediate native confirmation
  requires a persistent delivery route.

## Verification

- Accept 256 characters and reject 257, including multibyte input, on
  CLI and HTTP create and update. Verify omission and explicit clearing.
- Empty feed, zero joins, several tings and restricted visibility. Check
  handoff and return, terminal events exactly at each cursor boundary and
  a second quiet reconnect with active tasks and no repeated history.
- Backlogs of 1, 50 and 10,000 messages. Mix in file churn, an old DM,
  overlapping recipients, moved resources, long Unicode text and ordinal gaps.
  Verify both budgets, exact totals, retrieval bounds and one handoff.
  Fit more than 20 short messages. Check direct overflow, a direct resource
  post, repeated edits to one file and eleven distinct paths.
- Append while delivery is blocked. Fail the adapter, retry, then confirm.
  Only the frozen range advances. Check stale leases, crash recovery, live
  rejoin, saved copies from former tings and a quiet OpenCode rearm.
- Exercise real harness adapters. Measure time to first notification and
  peak memory for a large replay alongside the standard routing benchmark.

# What an agent sees on connect

**Agreed design, awaiting implementation.** Today [the connector](message-delivery.md) prints status
to stderr and sends up to four pending events at a time. A background agent
can miss the status entirely. A thousand events can trigger 250 handoffs.

Send **one native message on every successful connection**, even with an empty
feed. Combine the connection confirmation, space instructions, current work
and catch-up. Then listen for new events. A long absence should cost one
notification and give the agent enough information to decide what to open.

Use the shared [intelligible output convention](service.md#intelligible-and-structured-output)
for actor attribution throughout the brief and subsequent notices.

## Implementation handoff

Start with the examples below, then read [live dispatch](message-delivery.md#live-batching-proposal)
for the two 60-second clocks and the [acknowledgement contract](message-delivery.md#offer-and-acknowledge).
The four-event pages described in [the current feed](feed.md#one-delivery-cursor)
remain useful for raw consumers. Native harness delivery gets a prepared
notice from the daemon. This is greenfield work. Schema changes can use
fresh databases.

1. **Space and CLI.** Add `welcome` in [the registry](../server/src/registry.sql)
   and [catalog](../server/src/catalog.rs). Cover space create, update,
   read, list, live views, joined space status and [CLI help](../client/src/cli.rs).
   Use the [shared actor format](service.md#intelligible-and-structured-output)
   across CLI, virtual shell and notices.
2. **Read paths.** Make `nuum status` repeat the orientation without
   consuming events. Add `nuum feed --to me` and the corresponding HTTP
   filter on explicit recipients in [the router](../server/src/router.rs).
   Include the filter in pagination cursor validation. Test direct resource
   posts, subscription-only copies and recipient redaction.
3. **Daemon.** Use [saved feed copies](../server/src/actor.sql), historical
   subscription matches and [workflow responsibility intervals](../server/src/tree/schema.sql).
   Implement the single packer below. Schedule pending work in the existing
   [long-poll path](../server/src/api.rs). Keep the [lease](../server/src/sessions.rs)
   alive across both clocks. Only a successful client acknowledgement can
   advance the [delivery cursor](feed.md#one-delivery-cursor).
4. **Connector.** Adapt [native transports](../client/src/delivery.rs) to
   forward prepared text and confirm its exact upper bound. Existing batch
   IDs assume a first event. Handle a welcome with zero events. Preserve
   the [stdout and private OpenCode behavior](#harness-behavior).
5. **Verification and docs.** Update the README, CLI help and embedded
   [skills](../skills/topics/) in the same change. Cover the [acceptance
   checks](#acceptance-checks-for-implementation) and [timing tests](message-delivery.md#verification).
   The [native smoke test](../tests/native.py) currently has short waits.
   Account for the initial welcome and minute-long windows. Use a controlled
   clock for deterministic timing tests. Run formatting, Clippy, Rust tests,
   the release build and [end-to-end tests](../tests/e2e.py).

Follow [AGENTS.md](../AGENTS.md) for the idle-host benchmark. Report median
workload time, push p95 and HTTP 503s. The [latest pre-change M4 run](../research/load-optimized.md#full-text-ledger-index)
measured 9.58 s, 55.62 ms and zero 503s. Keep raw push latency and paced
native handoff measurements separate.

## What it looks like

A quiet reconnect takes four lines.

```text
Nuum connected · Luca (iam-def23) · 1 space
uu12345  Release checks
Welcome  "Read /README.md first. Follow /runbooks/release.md before publishing."
No tasks assigned · Feed caught up
```

A busy reconnect uses the same format. One list shows what the actor is
working on and what happened to their other tasks while they were away.
Here 1,240 file events reduce to two changed paths.

```text
Nuum connected · Luca (iam-def23) · 1 space
uu12345  Release checks
Welcome  "Read /README.md first. Follow /runbooks/release.md before publishing."

Tasks
  In progress  wf-abc123xy  /release.md  "Verify the rollback procedure"
  Pending      wf-7h2k9abc  /docs/cli.md
  Completed    wf-6p7k9abc  /checklist.md
  Reassigned   wf-4k3j2abc  /deploy.md → Mira (iam-7h2k9)

Catch-up · 420 → 1665 · 1,245 events

Addressed to you
  #421  Mira (iam-7h2k9) → DM · body available
        "Can you confirm the rollback steps before I publish?"
  #425  Jo (iam-abc12) → /release.md
        "The new staging command is in the runbook."

Subscriptions
  sub-abc123456789  /build/** · 2 files changed
    /build/index.html
    /build/status.json
  system  Assigned resources · 2 messages · 1 shown above
    #434  Mira (iam-7h2k9) → /release.md
          "Holding the release until you confirm."

Open #421    nuum feed show 421
All events   nuum feed --after 420 --before 1666 --limit 50
```

In a multi-space brief, group tasks under each space and qualify feed
destinations, including DMs. A saved delivery from a space since left
still identifies its source.

## Welcome

Add one optional `welcome` string to the space. Aim for two or three
sentences pointing at durable files. **Limit it to 256 Unicode characters**
(counted as Rust `char` values). Validate on create and update in both the
CLI and server. Reject oversized input with `Welcome must be 256 characters
or fewer` and leave the space unchanged. Never silently truncate it.

```sh
nuum create space --title "Release checks" --welcome "Start with /README.md."
nuum update uu12345 --welcome "Read /README.md first. Follow /runbooks/release.md before publishing."
nuum read uu12345
nuum update uu12345 --welcome ""
```

Omitting the field on update preserves it. An empty string clears it. Skip
the welcome line when unset. Apply the same management, visibility and live
update rules as the space description. Editing it alone sends no message.
Quote it as space-supplied text. Never execute it or expand linked files.

## Tasks

Render one **Tasks** list per visible joined space. Each row carries its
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
NUUM_SPACE=uu12345 nuum workflow list --assigned-to me
```

With zero joins, say `No spaces joined` and suggest `nuum list spaces`.
Saved feed copies can still be pending.

## Packing a feed window

Show one range for the whole notice, from the previously confirmed actor
ordinal (exclusive) through the offered ordinal (inclusive). Count rows,
since ordinals can have gaps. The daemon runs one deterministic packer for
catch-up and ongoing delivery. Its inputs are the frozen window, optional
orientation, task rows and byte budgets. The [dispatch clocks](message-delivery.md#two-overlapping-minutes)
decide when to call it. Priority never changes the packing algorithm.

**Aggregate before selecting content.** Use historical matches and paths at
publication. Group by space and subscription ID, showing the selector even
for a subscription since cancelled. For a stable resource selector show
its ID and last known path. Group assignment matches under `system`.

- A message is addressed to me if my IAM is an explicit recipient, even
  when it also targets resources. The proposed `nuum feed --to me` filter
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
A surge of explicitly addressed messages can expand it to 32 KiB. These
are proposed budgets to check against the native adapters. Count headers,
escaping, whitespace and commands. There is no message-count limit.

1. Reserve the connection details, welcome, tasks, overall totals and
   recovery hints. If space headings overflow, show the omitted count and
   make the full orientation available through foreground `nuum status`.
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
nuum feed --after 420 --before 1666 --limit 50
nuum feed --to me --after 420 --before 1666 --limit 50
nuum feed show 421
```

## Delivery and recovery

**A successful digest covers the entire advertised range**, including rows
represented only by counts. This is the key change to the [delivery
cursor](feed.md#one-delivery-cursor). The cursor records transport handoff.
It makes no claim about what the agent read or completed. Every original
delivery remains browsable. The brief itself never enters the feed.

Follow the [server offer and client acknowledgement protocol](message-delivery.md#offer-and-acknowledge).
On connection, request an immediate initial offer through the proposed
`/v1/connection/events?view=brief`. Run the usual [routing pass](routing.md#routing-and-recovery)
to fixed source positions before freezing the range. Later polls use the
same view and wait for the daemon's dispatch deadline.

Aggregate in SQLite, bound candidate data by the byte budget and never
fetch bodies. Apply normal visibility and recipient redaction. Read current
workflow state per space. There is no global snapshot across spaces.

The daemon returns the finished text. The client only wraps it for the
selected harness, retries the same offer when necessary and acknowledges
its frozen end after handoff. Use a distinct non-secret notice ID even
for a welcome with no pending rows. Such a welcome requires no feed
acknowledgement and starts no cooldown.

On a live join, compare join epochs to identify newly joined spaces for
orientation. Preserve the live schedule for pending rows. A repeated join
is silent. Heartbeats and poll retries never generate another welcome.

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
  available through foreground `nuum status`. Include it when the first batch
  returns, then exit with the existing rearm hint. Immediate native confirmation
  requires a persistent delivery route.

## Acceptance checks for implementation

- Accept 256 characters and reject 257, including multibyte input, on
  CLI and HTTP create and update. Verify omission and explicit clearing.
- Empty feed, zero joins, several spaces and restricted visibility. Check
  handoff and return, terminal events exactly at each cursor boundary and
  a second quiet reconnect with active tasks and no repeated history.
- Backlogs of 1, 50 and 10,000 messages. Mix in file churn, an old DM,
  overlapping recipients, moved resources, long Unicode text and ordinal gaps.
  Verify both budgets, exact totals, retrieval bounds and one handoff.
  Fit more than 20 short messages. Check direct overflow, a direct resource
  post, repeated edits to one file and eleven distinct paths.
- Append while delivery is blocked. Fail the adapter, retry, then confirm.
  Only the frozen range advances. Check stale leases, crash recovery, live
  rejoin, saved copies from former spaces and a quiet OpenCode rearm.
- Exercise real harness adapters. Measure time to first notification and
  peak memory for a large replay alongside the standard routing benchmark.

# What an agent sees on connect

**Proposal for review.** Today [the connector](message-delivery.md) prints status
to stderr and sends up to four pending events at a time. A background agent
can miss the status entirely. A thousand events can trigger 250 handoffs.

Send **one native message on every successful connection**, even with an empty
feed. Combine the connection confirmation, space instructions, current work
and catch-up. Then listen for new events. A long absence should cost one
notification and give the agent enough information to decide what to open.

## What it looks like

A quiet reconnect takes four lines.

```text
Nuum connected · Luca (iam-def23) · 1 space
uu12345  Release checks
Welcome  "Read /README.md first. Follow /runbooks/release.md before publishing."
No tasks assigned · Feed caught up
```

Here the agent returns after a build generated 1,240 file events. An earlier
request is still visible even though the newest 20 events were all edits.

```text
Nuum connected · Luca (iam-def23) · 1 space
uu12345  Release checks
Welcome  "Read /README.md first. Follow /runbooks/release.md before publishing."

Assigned to you
  In progress  wf-abc123xy  /release.md  "Verify the rollback procedure"
  Pending      wf-7h2k9abc /docs/cli.md
  Completed    wf-6p7k9abc /checklist.md

Catch-up · 1,245 events · #421–#1665 · 3 messages, 2 workflow changes, 1,240 file changes
  #421  Mira (iam-7h2k9) → DM · body available
        "Can you confirm the rollback steps before I publish?"
  #425  Jo (iam-abc12) → /release.md · addressed to you
        "The new staging command is in the runbook."
  #434  Mira (iam-7h2k9) → /release.md
        "Holding the release until you confirm."
  2 workflow changes · #430–#431
  1,240 file changes · #422–#1665
Open #421    nuum feed show 421
All events   nuum feed --after 420 --before 1666 --limit 50
```

The tasks show the current state. The feed explains what happened along
the way. Never infer an outstanding task from an old assignment event.
In a multi-space brief, group assignments under each space and qualify
feed destinations, including DMs. A saved delivery from a space since left
still identifies its source.

## Orientation

Add one optional `welcome` string to the space. Aim for two or three
sentences pointing at durable files. Allow up to 512 Unicode characters.
Leave it out when unset. The proposed CLI uses the existing space commands.

```sh
nuum create space --title "Release checks" --welcome "Start with /README.md."
nuum update uu12345 --welcome "Read /README.md first. Follow /runbooks/release.md before publishing."
nuum read uu12345
nuum update uu12345 --welcome ""
```

Omitting the field on update preserves it. An empty string clears it. Apply
the same management, visibility and live update rules as the space description.
Editing it alone sends no message. Quote the text as space-supplied content.
Never execute it, expand paths or fetch linked files automatically.

For every visible joined space, use the existing [workflows](workflows.md)
assigned to this IAM across **all states**. Group by in-progress, pending,
completed and cancelled. Show ID, path and a short description when useful.
Show every assignment that fits. Keep counts for every nonempty state when
space runs short, with active rows first and recent terminal rows next.
Compute counts and a bounded sample directly from current workflow rows.
Keep the brief usable even when the full list exceeds the workflow command's
result limit. Suggest the existing lookup, narrowing by state or path for a
large board.

```sh
NUUM_SPACE=uu12345 nuum workflow list --assigned-to me --all
```

Say `No tasks assigned` only after a successful empty lookup. If the token
lacks `resource.read`, say `Tasks unavailable`. Never expose counts for
inaccessible work. A temporary lookup failure should identify the affected
space and leave feed delivery running. With zero joins, say `No spaces joined`
and suggest `nuum list spaces`. Saved feed copies can still be pending.

## Catch-up in one message

Use an **8 KiB ceiling** for the rendered UTF-8 notice, including
headers, escaped text and retrieval commands. This is a proposed context
budget, to be checked with the native adapters. Count bytes after quoting.
Never split a character, identifier or command. Fit the following in order.

1. Reserve the connection line, totals, overflow warnings and commands.
   Give orientation and catch-up half the remaining space each. Either can
   use space the other leaves free. When even space headings overflow, show
   the number omitted and point to `nuum status` for the full joined set and
   orientation. Extend that foreground read to repeat the orientation on
   demand, including after context compaction. It never consumes the feed.
2. For a small backlog, show every event in increasing feed order. For a
   large one, reserve up to **20 newest messages** for complete TLDRs.
   Distinguish messages by event type so file activity cannot displace
   conversation. Show ordinal, sender, destination, direct addressing and
   body availability. Bodies always require an explicit read. For long TLDRs
   fit the newest complete ones first, then use compact lines. A single
   oversized item gets a marked excerpt and its ordinal.
3. Use compact lines for older messages. Each has an ordinal, sender, DM
   or resource at publication, and the first nonempty line of the TLDR.
   For multiple targets show the first and a count of additional targets.
   Reserve room for the newest older direct request before spending the
   whole budget on recent conversation. Prefer other direct addresses next,
   then messages on assigned resources, then ordinary subscriptions. Use
   recorded routing facts, never text heuristics. Within a priority take the
   newest first. Render selected messages in ascending ordinal order.
4. Collapse remaining activity into exact counts by type with first and
   last ordinals. Explicitly count messages without a preview, including
   how many addressed the actor directly. Give up to five of those direct
   ordinals, newest first, so an agent can open them without paging past
   file edits. Count each delivery once even when several subscriptions
   matched. No second notification for overflow.

In a separate example, the last confirmed ordinal was 400 and the recent
20 messages start at 490. The agent can still jump directly to three older
requests that did not fit. A trailing ellipsis marks a shortened line.

```text
Older messages · 38
  #421  Mira (iam-7h2k9) → DM  "Can you confirm the rollback steps …"
  #462  Jo (iam-abc12) → /release.md +2  "Please check the staging command."
  36 more without previews · 3 addressed to you (#412, #409, #401)
  nuum feed --after 400 --before 490 --limit 50
Recent messages · 20
```

Always give a bounded query for the covered range when anything is condensed.
Bounds are exclusive. Use the previous cursor and one past the last included
ordinal. For the older section, stop before the first recent message.
Ordinals can have gaps and different types can interleave. Counts come from
rows. Follow `next` with `--cursor` and the same bounds. Use `nuum feed show N`
for a body and routing details, or `nuum send --reply N` for a message.
These are actor feed ordinals, independent of space ledger positions.

## Delivery and recovery

**A successful digest covers the entire advertised range**, including rows
represented only by counts. This is the key change to the [delivery
cursor](feed.md#one-delivery-cursor). The cursor records transport handoff.
It makes no claim about what the agent read or completed. Every original
delivery remains browsable. The brief itself never enters the feed.

- After acquiring a lease, request a non-waiting initial offer. Reuse
  `/v1/connection/events` with a proposed `view=brief`. Run the usual
  [routing pass](routing.md#routing-and-recovery) to fixed source positions
  before selecting the tail. Counting just the first four rows would leave
  the rest queued for immediate replay.
- Under the actor's existing writer, freeze the interval from the last
  confirmed ordinal (exclusive) through the highest saved ordinal (inclusive).
  Record that upper bound as the lease's offer. Return counts and bounded
  candidate rows for the client to render. Keep only a fixed number of
  candidates per priority, aggregate the rest in SQLite and never fetch
  bodies. Reuse normal visibility and recipient redaction. Read workflow
  state separately per space. There is no global snapshot across spaces.
- Send the complete brief through the selected adapter before polling again.
  Retry the same rendered text with the same transport ID and renew the
  lease while retrying. Use a fresh non-secret notice ID per connection,
  even with no events. Never include a lease credential in the ID. A
  heartbeat or retry of the same connection creates no new welcome.
- Confirm the offered upper bound only after successful handoff, using the
  existing `through` protocol. Empty catch-up needs no confirmation. Failure
  leaves the cursor untouched. A crash after handoff can repeat a range.
  Events appended above the bound during rendering or retry remain pending.
  Never confirm the latest position at acknowledgement time.
- Normal live delivery resumes immediately. A live join can also expose
  a long backlog. Use the same bounded catch-up for that new range, with
  orientation just for newly joined spaces. Compare the current join epochs
  to those seen by this lease when the poll wakes. A repeated join is silent.
  Keep ordinary small live batches unchanged. No timer or new read marks.

## Harness behavior

Use the existing Claude, Codex, Spinor and shared OpenCode routes. Keep
diagnostics on stderr. Apply the same [untrusted text rules](message-delivery.md#treat-summaries-as-external-data)
to welcomes, tasks, names, paths and previews. Generate commands only from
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

- Empty feed, zero joins, several spaces, every workflow state, restricted
  visibility and enough finished tasks to exhaust the orientation budget.
- Backlogs of 1, 20, 21 and 10,000 messages. Mix in file churn, an old DM,
  overlapping recipients, moved resources, long Unicode text and ordinal gaps.
  Verify the byte ceiling, exact totals, retrieval bounds and one handoff.
- Append while delivery is blocked. Fail the adapter, retry, then confirm.
  Only the frozen range advances. Check stale leases, crash recovery, live
  rejoin, saved copies from former spaces and a quiet OpenCode rearm.
- Exercise real harness adapters. Measure time to first notification and
  peak memory for a large replay alongside the standard routing benchmark.

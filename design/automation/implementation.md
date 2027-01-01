# Implementation plan for Ting automations

Plan · 1 January 2027 · [Design overview](README.md) · [Branch status and decisions](implementation-notes.md)

**First deliverable: explore configured providers and models from a ting.** Someone setting up a librarian should be able to see which models support tools, why a role would use one of them, and which evidence an eventual model call would send. Listing and resolving models must work before we give a script the ability to spend money or publish model-driven changes.

## Delivery order

| Stage | Deliverable | Depends on |
| --- | --- | --- |
| 1 | `ting models` with host configuration and discovery | Existing identity and membership |
| 2 | Per-ting roles and `ting models explain` | 1 |
| 3 | An ordinary IAM per automation and revision-bound enablement | Existing event engine. Incorporate role review from 2 before enabling model calls |
| 4 | Shared Python operations and a correct clock | Existing shell and Monty |
| 5 | Scheduled handlers and visible recovery | 3, 4 |
| 6 | A durable async call that survives a restart | 3, 4 and a resumable interpreter adapter |
| 7 | Typed Decisions in manual scripts and handlers | 2, 6 |
| 8 | A custodian that can finish one bounded mission | 2, 6 and tool-capable model transport |
| 9 | Long missions, bulk work and the communal memory pilot | 5, 7, 8 |

Keep timer work independent of the model stack. A ting with no provider configuration must still be able to schedule a reminder. Prove the Monty checkpoint round trip early, before committing to a storage format. Work in small reviewable changes within each stage. Each merged change needs to stand on its own because this repository releases from main.

## 1. Discover models

**1a. Confirm the dependency and configuration boundary.** Use the newest stable compatible releases, checked again at implementation time. The 1 January check found Rust 1.101.0 installed and stable, and [rig-core 0.48.0](https://crates.io/crates/rig-core/0.48.0) stable. Its published manifest declares Rust 1.97.1. [tingd](../../server/Cargo.toml) currently declares 1.96. Raise the server floor to the minimum verified for the selected dependency set and update the build instructions. Preserve independent client builds. Review the lockfile, TLS backend, release binary size and target builds. Keep other dependencies unchanged unless the change needs them.

Add the host catalogue reader and provider interface to the server. Parse and validate a candidate file before replacing the working configuration. Preserve startup behaviour when no file is supplied. Credentials stay server-side. Verify parse errors and redaction before networking. Keep Rig types behind the interface.

**1b. Deliver a read-only catalogue.** Add a ting-scoped read operation in [API dispatch](../../server/src/api.rs), commands in the [CLI](../../client/src/cli.rs), human and JSON output, examples and a built-in guide. Start with host declarations. Ship `ting models`, `providers`, `show` and filters together. Cover exact IDs with slashes, unknown capability values, permission changes, empty setup and late pages. Ensure server-only dependencies stay out of the CLI.

**1c. Add explicit discovery.** Use [the provider matrix](models.md#initial-providers). Exercise provider-specific requests against local fixtures. Include paginated Anthropic responses, sparse OpenAI IDs, OpenRouter text and Decision listings, and a custom compatibility endpoint with no listing support. Add timeouts, response limits, coalescing, cache invalidation and stale diagnostics. No global startup scan. No network during ordinary inspection. A refresh never enables a model.

**Exit test.** With a local daemon and four mock providers, list providers, filter for tools, find a Decision model, inspect a slash-containing ID and recover from a failed refresh. Assert exactly which network requests occurred. Verify that credentials, upstream response bodies and hidden providers cannot be recovered from CLI output or logs.

## 2. Resolve a role

Validate [`/.config/models.toml`](models.md) in the same commit as its file revision. Add `roles` and `explain`. Share one resolver between preview and execution. Record why each candidate was selected, skipped or rejected. Preserve order. A cached listing cannot grant access.

**Exit test.** Change the first route from available to missing, then disable the second. Compare the actual selection with the preview at each step. Test edits to unrelated roles, credential rotation, destination changes and host reload. Reject an invalid edit without damaging the working configuration. A stale or restricted caller must never learn hidden connection details.

## 3. Give automations identity and authority

Add [the name pragma and technical selector](automations.md) to static discovery. Mint and persist the keyed IAM at first enable. Make enrollment recoverable across the registry and the ting database. Replace synthetic-name authorization checks in [the tree](../../server/src/tree/mod.rs) and attribution checks in [messages](../../server/src/messages.rs) with verified actor provenance. Preserve old history, signal keys and execution receipts.

Review the exact script, prompts and referenced role destinations as a unit. Keep the enabling token, membership and engine interval checks. Never silently broaden an existing restricted grant. Propose retaining old grants until the owner explicitly re-enables the new definition. Deliver direct subscriptions and self-exclusion after attribution is reliable.

**Exit test.** Crash between enrollment and binding. Rename, restore and recreate a file. Try the same slug in two tings. Verify that a name collision never adopts another actor. Stop or revoke during execution and check for no further publication. Verify independent script, prompt and role edits invalidate only the relevant approvals.

## 4. Share the Python surface

Build the [Python API](python.md) on the same service operations as the virtual shell. Deliver clock injection and the local reminder example first. Add actor lookup, paged workflows, activity tracking and deduplicated sends. Then add message threads, revision-aware reads, history and search for knowledge work. Keep local-only invocations atomic. Include manual and handler fixtures for every operation.

**Exit test.** A manually run reminder script finds quiet work, skips departed assignees and sends only once across retries. An intervening edit forces reconsideration. Compare paging with a complete reference inventory, including a missing or expired source. Test that a read-only execution cannot publish.

## 5. Schedule real work

Implement literal schedule discovery, preview of upcoming instants and a simulated clock. Persist the schedule position and run or skipped range together. Reuse [the worker](../../server/src/tree/automation/worker.rs) for admission and protection. Make missed policies, pending work, skips and protective stops visible. Keep idle tings without schedules free of polling work.

**Exit test.** Run the reminder in a private ting through a restart, a deliberate stop, both Oslo daylight-saving transitions, a backward clock change and an overlapping schedule. Match every expected due instant to a run or an explained skip. A dry run sends nothing.

## 6. Make async execution durable

First exercise the pinned Bashkit and Monty fork in isolation. Suspend inside a loop, serialize, destroy the process and resume on a fresh snapshot with both values and exceptions. Check resource accounting, unsupported handles, dump version compatibility and the enclosing shell case before choosing a public manual execution protocol.

Then implement [the checkpoint transaction](execution.md) with a fake async operation. Add stable run and call IDs, recorded outcomes, worker leases, cancellation, reconnectable manual results and authorized history. Start with handlers and standalone Monty. Diagnose unsupported shell composition before any boundary. Keep protected recovery data separate from expiring logs.

**Exit test.** Interrupt immediately before and after each commit, dispatch, tool receipt and result handoff. Earlier effects survive once. A failed later step rolls back locally. Waiting releases execution slots. A duplicate or late completion cannot advance a run twice. An uncertain provider outcome remains visible. Test pause, revoke, incompatible checkpoint and restoration from backup.

## 7. Ask a Decision

Expose [typed questions](decisions.md) through the durable call interface. Start with a fixture adapter, then validate System One and OpenRouter Decisions against their respective payloads. Rig 0.48.0 includes [OpenAI Decisions](https://github.com/0xPlaygrounds/rig/blob/314b0aa48fe6d3b94f4d0a38850df67286af922b/crates/rig-core/src/providers/openai/decisions.rs). Its request semantics differ from Jev, including predicate criteria. Use it only for supported shapes. Require explicit adapter support for images and boxes.

**Exit test.** Recover a mixed binary, choice and score batch without reissuing the model call. Verify distributions, question IDs, criteria, refusals, unsupported features and malformed responses. Dry runs make no requests. Use a synthetic historical exception for an optional live `djev` smoke test.

## 8. Launch a custodian

Run [one custodian](custodians.md) inside tingd with a prompt file, role and mission. Use Rig for model interaction and Bashkit for commands. Ting owns the turn loop and records tool requests, results and receipts under the caller IAM. Start with a read-only mission. Add guarded edits and a terminal report after cancellation and restart tests pass. Expose the entire chain from event to run, mission, command and revision.

**Exit test.** Exercise the same tool exchange with all four provider fixtures. Use DeepSeek Flash through a configured compatible gateway for a synthetic live check. Modify a document between read and write. Verify that the agent sees the conflict, rereads the article and preserves the correction. A second mission receives fresh context.

## 9. Prove the knowledge-base workflow

Persist context checkpoints, compactions, outstanding requests and progress. Exercise fairness, cumulative usage, partial reports, intervention and restart during compaction. Test a finite bulk review alongside a genuine feedback loop. Settle how fan-out limits should handle large legitimate batches before permitting unattended bulk edits. Never suppress downstream events silently.

**Exit test.** Use a deterministic 400-turn, 3,000-call fixture with interruption after edit 1,407. Establish an independent inventory of articles and expected dispositions. Check every source, exception and output revision, with zero duplicate committed effects. Run the [change-notice example](README.md#walk-through-a-change) in a private ting. Reconcile the next day's scheduled journal against the actual covered event range. Treat the live model smoke test and the deterministic recovery test as separate evidence.

## Review and release

Before changing public commands, storage, protocol, authorization or delivery, put the relevant proposal through the project's design review. Resolve the public CLI and visibility rules first. Review identity migration and backups before stage 3, and the transaction boundary, transcript retention and recovery rules before stage 6. Verify an upgrade and rollback plan per schema change.

Use separate local daemons and synthetic inputs. Keep CI independent of provider secrets. Run targeted tests and the repository's [CI checks](../../.github/workflows/ci.yml). For server authorization, storage, routing or delivery changes, run `node tests/benchmark.mjs` on an idle host with release binaries. Report median workload time, push p95 and HTTP 503 count using [the benchmark notes](../../research/load-optimized.md). Also run the automation benchmark when changing worker admission or execution.

For each stage record which tests ran, the observed failures, remaining decisions and the smallest safe next change. A ready-to-merge stage includes a user-visible demonstration, documentation, failure recovery and independent review.

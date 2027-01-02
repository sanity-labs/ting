# Automation feature branch

1 January 2027 · [Plan](implementation.md) · [Operator guide](../../skills/topics/automation.md) · [Model setup](../../skills/topics/models.md)

The branch implements an event or timer starting a Monty handler, a Decision selecting a role, and a one-shot custodian editing a ting under the automation's IAM. A final Python step can save the report as an ordinary resource. This is a branch for review and isolated trials. Keep production databases on their current release until the migration and recovery choices below are reviewed.

## Try the library example

Use a disposable ting and trusted model destinations. Configure `decision` with a binary Decision model and `flash` and `review` with tool-capable models. They may point at the same chat model. Review the host allowlist and every route with `ting models explain ROLE`.

Create `/changes`, `/knowledge` and `/reviews`. Copy [library.py](example/library.py) and [its prompt](example/prompts/librarian.md) under `/.config/scripts/automations` with the same relative paths. Create an article that uses Acorn as the current name and another with the first name in a historical account.

1. Inspect `ting automation show library` and the bound files. Preview a weekday or weekend with `ting automation test library --at 2027-01-02T06:00:00Z`.
2. Enable with `ting automation enable library --review ID --allow resource.write` using the returned `review_id`. The example has no need to send messages.
3. Write “Acorn is now Oak. Preserve historical uses.” to `/changes/name.md`. Follow `ting automation runs` and `ting automation show RUN_ID`. Inspect both articles and the source-linked report in `/reviews`.
4. Preview the following morning. The report for this exact notice revision prevents another mission. A new revision has a different report path.

The example takes one outstanding notice per run in path order. It checks the source after each async call. A change during a mission can leave earlier edits committed. A blocked first notice can delay later ones. The script trusts a completed report. For a completeness guarantee, keep an inventory and verify dispositions independently before marking a notice covered. The large recovery test establishes execution durability only.

## Decisions to revisit

| Area | Current behaviour and reason |
| --- | --- |
| Ownership | A regular enable reserves a keyed `automation:<ting-id>:<initial-slug>` for a stable script resource. Rename preserves it. A reused filename cannot inherit another resource's key. The display pragma is separate. Disabled definitions keep membership so their attribution remains useful. Removing the definition retires membership. A reservation made before a failed enable has no membership and can be reused by that resource. |
| Permission changes | CLI enable defaults to read, write and send. The old `--allow` can narrow a grant. Omission of the wire-level actions preserves read-only behaviour for older callers. Existing grants retain their legacy actor and permissions until explicitly re-enabled. The enabling token and membership still gate execution. |
| Review | Direct calls declare literal roles and prompt paths, including conditional alternatives. Optional `--review` binds the script revision, prompts and referenced roles in the ting. Service maintainers control provider settings. Startup converts active legacy bindings to their already reviewed role definitions. Existing grants remain enabled. |
| Scheduling | Five numeric cron fields, IANA time zones, one schedule per handler and a persisted cursor. Missing wall times are skipped and repeated times use the first occurrence. The default coalesces downtime to the latest instant. A deliberate stop leaves skipped work visible. A large `each` backlog or many downstream handlers can still trip the shared engine limits. |
| Execution | Direct Monty integration uses the existing Bashkit fork. A step publishes its writes and protected continuation atomically. Every model or Bashkit turn yields to the scheduler. Network I/O holds no tree snapshot. The process admits up to eight concurrent operation steps. Unconfigured handlers serialize by definition resource. See [processor concurrency](processors.md) for explicit policies. |
| Recovery | Pin one eligible provider and model. Checkpoint every tool and accepted reply atomically. An interrupted inference can be billed twice. Resume from the last accepted result and log recovery. Irreversible external operations would need a different recovery policy. Stopped missions become interrupted and ordinary replay excludes them. |
| Model choice | Host TOML owns credentials, provider access and capability declarations. The ting owns ordered preferences. Discovery is informative. Selection skips ineligible candidates before dispatch and stays pinned through compaction. There is no silent provider change after failure. Rig handles tool turns for OpenAI, Anthropic, OpenRouter and compatible chat endpoints. Decisions use explicit System One and Decisions protocols. Native OpenAI Decisions semantics still need separate evaluation. |
| Custodian | Commands use virtual Bashkit under the parent IAM. Each successful command commits a receipt and its effect together. Previously observed paths are checked across commands. A blind first write has no earlier observed revision to compare. A prompt is guidance and cannot enforce an edit scope. An operator granting write access should assume the entire writable ting is in scope. Configuration and bound prompts are protected. |
| Long work | No fixed small turn limit. Compaction uses the last turn’s measured tokens plus estimated tool results, falling back to serialized size when usage is missing. Rig summarizes at the configured threshold, defaulting to 400k for million-token models and the usable window for smaller models, with a reply reserve. The mission and prompt survive. If a summary is larger than the replaced history, retain the original and reassess after the next turn. Provider token counts, turns, commands and compactions accumulate. This does not guarantee a model will finish or fit every provider context window. Set operational spending limits before unattended use. Reports use the text prefixes `PARTIAL:` and `BLOCKED:`. |
| Retention | Detailed operation history can contain provider inputs, image data, messages, commands and outputs. It uses the run inspection access check and normally expires after a day. Active operations are protected during pruning. Raw interpreter checkpoints and opaque Rig state stay server-side. Use `operations.next_before` to page. Long-term knowledge belongs in the ting. |
| Manual scripts | Manual Monty gets the local Python API. Only automation invocations can suspend today. An async call in a synchronous shell aborts the transaction, even if the exit code is masked. A reconnectable manual invocation needs a caller-owned run, authorization lifecycle and CLI result protocol. |
| Failure handling | Rig classifies provider failures and interprets retry hints for Decisions, custodian turns and summaries. The scheduler persists every wait, using Rig’s three short exponential delays followed by five seconds doubling to five minutes, plus up to 25% jitter. Longer provider hints take precedence. Transient outages have no attempt ceiling. A waiting run holds its automation’s place. Disable it to interrupt. Authentication, exhausted quota and malformed answers are terminal. Failed commands return diagnostics to Rig for the custodian to handle. |

## Upgrade and rollback

Rig 0.48 raises the server Rust requirement to 1.97.1. The branch uses registry schema 14 and ting schema 15. The registry holds private IAM seeds. Protect its files and backups as credentials. Stop the daemon and take a consistent copy of the entire data directory, including blobs and the registry, before opening it with a branch binary. Keep the old executable and provider configuration separately. Test on a copy with isolated endpoints. Starting a copy with live credentials can dispatch pending work.

Rollback means stopping the new daemon and restoring the matched pre-upgrade copy with the old binary. Switching Git branches alone cannot undo schema changes, sent requests or edits. In particular, a restored checkpoint can predate a provider call. Reconcile outstanding work before restarting. Key rotation, retention limits for large active runs, backup compatibility and explicit checkpoint repair need review before release.

## Evidence from isolated trials

- The provider fixtures exchanged tool requests and results over all four configured provider families. The typed Decision tests cover probability distributions, weighted scores, malformed responses and a pinned binary image.
- `python3 -B tests/automation_live.py` exercised a real System One Decision and a DeepSeek Flash mission on a synthetic opening-day change. The custodian read, edited and verified the file, and the script saved the report. The separate live library trial preserved a historical reference while changing the current name, then the next scheduled preview found no outstanding work. The model tried unsupported host commands on the way. The example prompt now names useful shell tools explicitly.
- `TING_LONG_MISSION=1 python3 -B tests/e2e.py Ting.test_mission_scale` used a local model fixture to issue 400 batches and 3,000 Bashkit edits. The test killed the daemon after observing 1,407 receipts and restarted against the same database. It verified the independent list of 3,000 output paths and contents, one revision each, and successful compaction and report delivery. Both debug and release builds passed.
- Separate fixtures recovered after a disconnect, rate limit, daemon crash during a provider wait and a restart after four consecutive outages. Others interrupted an in-flight model request, stopped a mission before replay, changed an article between commands, changed a bound prompt and role, and upgraded a simulated version 13 database with a read-only legacy grant. The tests also exercise calendar transitions and a scheduled preview. A daily journal with verified interval coverage remains a follow-up.

## Verification record

`cargo fmt --all --check` and strict workspace Clippy passed. All 227 Rust tests passed with `cargo test --locked -- --test-threads=1`. Parallel runs under heavy CPU contention intermittently expired the transfer test's 80 ms lease before its capacity assertions. The production limits and test timing were left unchanged. The final end-to-end suite passed in four groups, 206 cases plus the separately exercised long mission. All seven TUI tests passed.

The release automation benchmark passed with 1.76× parallel speedup, an 880 ms overlap and a 3 ms quick handler during a 781 ms calculation. Busy p95 was 2.57 ms for metadata, 4.14 ms for writes and 3.68 ms for status.

The [delivery benchmark](../../research/load-optimized.md) ran on an Apple M4 with Node 26.14.0 and no other project builds or tests. Each row gives the median of three runs of `node tests/benchmark.mjs`. Each run verified all 14,500 deliveries.

| Revision and CPU idle before the run | Median workload | Median push p95 | Total HTTP 503s |
| --- | ---: | ---: | ---: |
| Feature `ee93845`, 76–78% idle | 11.13 s | 70.46 ms | 0 |
| Base `2f8ff41`, 80–83% idle | 10.90 s | 69.47 ms | 0 |
| Repository limits | 10.65 s | 63.45 ms | 0 |

**Both revisions missed both timing limits.** The feature medians exceeded the base by 0.23 s and 0.99 ms. Push p95 ranges overlapped. All three feature workload times (11.10–11.26 s) exceeded all three base times (10.48–11.01 s). These small samples leave the cause uncertain. The timing exception was accepted for this branch. The repository thresholds remain unchanged.

Earlier measurements under CPU contention show why the comparison was repeated. With 0–2% CPU idle, feature `cea13a4` took 25.97 s with 246.47 ms push p95 and base `2f8ff41` took 27.26 s with 270.72 ms push p95. An intermediate feature run with 61–68% idle took 11.43 s with 75.36 ms push p95. All three sets recorded zero HTTP 503s.

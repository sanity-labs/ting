# Shell and Decision replay review

Two independent historian missions used the raw first-parent Git patches, the original preceding snapshots and fresh loopback tings. Each ran one custodian on Lunaroute DeepSeek 4.1 Flash with djev scoring. The historian still requested batches of three paths for comparison. The starting snapshots came from the initial 92-commit run. No mission saw later changes. These are selected regressions, and the prompts evolved between them. The timings describe individual runs.

| Input | Pages before → after | Files changed or added | Scored paths returned | Tool errors / calls | Duration |
| --- | ---: | ---: | ---: | ---: | ---: |
| `5c5cb82` · delivery cursor | 13 → 13 | 10 | 13 / 13 | 5 / 63 | 325 s |
| `65c449c` · one-shot retries | 29 → 30 | 8 | 28 / 29 | 1 / 27 | 225 s |

Neither replay timed out, left a scratch article, introduced a broken internal Markdown link or wrote an empty revision. No successful tool returned unexpected stderr. The earlier run had emptied `routing.md` during commit 38 and left an empty `index.tmp` during commit 88.

## What the receipts and articles showed

- **38.** The custodian used awk in seven calls. One unavailable Perl invocation, three malformed calls using `command` and a final grep with no matches returned control to the agent. All recovered. The articles distinguish browsing and stateless polling from lease-bound cursor advancement. The reported registry and actor versions match the patch. One range edit removed a neighboring heading and an introductory paragraph on targeted notifications from `routing.md`. Wake-up rules remained there and the wait-map details remained in `server-api.md`. The primer now covers tool choice, exact arguments, expected grep misses and range boundaries.
- **88.** A loop received 63 scores in 57.2 seconds of provider wait and 24 ms of active time before its next batch exceeded the shared budget. That tool returned an error. The agent split the work and obtained 84 usable scores. The original 63 were wasted work. The new guide accurately describes the 95-second budget, request caps, replay classes and ambiguous writes. The final report claimed all 28 files, overlooking the 29th file, `workflows.md`. An independent check against the unchanged file gave probabilities 0.000, 0.004 and 0.002. Inspection found no material edit needed.
- **Follow-up.** With the score calculation in its instructions, a fresh custodian triaged 29 synthetic inspection notices against three statements. It split the work into 45 and 42 scores, returned each path once, and identified the three planted positives with no tool errors in four calls. All 87 decisions matched their labels at a 0.5 threshold. This tests orchestration on simple evidence. It cannot establish recall on a large technical corpus.

The final guidance asks for comparison of actual scored paths with the inventory. The [search guide](../skills/topics/search.md) includes a tested missing-path check. This remains advisory. A stronger guarantee would require the calling automation to compare returned paths with its input manifest before accepting a claim of complete coverage.

See [the shell design](shell.md) and [wait accounting](decision-waits.md) for implementation choices and remaining limits.

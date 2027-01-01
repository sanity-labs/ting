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

## First ten commits from an empty ting

We replayed the first ten first-parent commits through `ed81679b25`, one raw `git show --format=fuller` patch and one fresh custodian per mission. The driver waited for each mission to finish before submitting the next patch. The historian could choose its own scan batches. We stopped after each group of five to inspect actual tool arguments, results and revisions.

| Commits | Successful missions | Tool calls | Calls committing edits | Clipped previews | Tool errors | Scores received |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1–5 | 5 | 73 | 17 | 3 | 0 | 20 / 20 |
| 6–10 | 5 | 66 | 15 | 0 | 2 | 104 / 104 |

Across both groups there were no provider retries, compactions or empty article revisions. Five calls to `decide` spent 28.519 s waiting and 34 ms executing. The agent chose local exploration on several other missions. Receiving every requested score does not establish coverage of every article.

**After five.** Three 32 KiB previews stopped mid-line. Two follow-up reads overlapped prior ranges. On commit 3 the first read showed 254 complete lines of 399 and the next started at the last requested line. Paging can lose evidence. We added the budget to the tool description and byte and line counts to clipped results. The next five missions retained the 32 KiB default. Their largest result was only 22,910 bytes, so the absence of clipping says little about the effect of the guidance.

**After ten.** Both errors came from commit 8. The agent tried to reuse a previous call's temporary file, then invoked the unavailable `install` command. It recovered using `cp`. The primer now shows that exact operation and the tool reports when scratch files disappear.

We then changed the default to 64 KiB and added per-call `max_output_bytes` up to the shell's 1 MiB stdout limit. Replaying the three original read commands against the same patches with a scripted model returned all 61,848, 52,182 and 52,485 bytes respectively. An explicit request returned the entire 296,466-byte first patch byte for byte. This verifies the tool path.

In a separate live check, we told a fresh Lunaroute DeepSeek 4.1 Flash custodian to read a roughly 100 KiB archive, preferably in one read, and report three verification codes. Only the tool definition named the optional argument. Its first call requested `max_output_bytes=120000` and read all 96,598 bytes. It verified the result with `wc` and `grep`, then returned all three codes in order. This checks discoverability when the task gives a size estimate. For future runs count clipped calls and explicit overrides from the paired tool results and arguments, then inspect the next read for overlap or gaps.

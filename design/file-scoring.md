# Decide which files to read

[Indexed search](resources.md#indexed-search) · [Decisions](automation/decisions.md) · [Custodians](automation/custodians.md)

A librarian gets the notice “Acorn is now Oak. Preserve historical uses.” A search for Acorn finds both the sign-in guide and the launch announcement. Use `decide` to prioritize articles that help answer a question and test specific claims about each article. Check the evidence before editing.

## One shell pipeline

The standard virtual shell includes `decide` for agents and custodians. It sends the selected text and questions to the ting’s [configured Decision model](../skills/topics/models.md). Shell `decide` and Monty `decision()` both default to the `decision` role. An explicit `--role fast` or `role="fast"` selects another configured role. The resolver follows the ordered routes within that one role. Preview the default with `ting models explain decision --supports binary`.

`ting exec 'decide --help'` works even without a model. When the default role is missing, scoring exits with status 1 and explains how to configure `[roles.decision]`.

```sh
ting exec <<'SH'
set -o pipefail
ting search -l Acorn /knowledge |
  decide --paths -q 'How do I sign in to Acorn?' \
    -s 'The article uses Acorn as the current service name.' \
    -s 'The article describes a historical use of Acorn.' --tsv |
  head -n 5
SH
```

`-s/--statement` estimates P(true) for each statement in argument order. With statements alone, preserve input order. `-q/--question` asks whether the document provides useful evidence for an answer, including partial or contradictory evidence. Rank by descending relevance with stable ties. All documents can score highly. No generated answer, cutoff or blended score. A downstream `head` reduces the output, while limiting candidates upstream reduces model calls.

The default table includes the question, a statement legend and scores rounded to three places. For example, this live djev run on three synthetic files asked about sign-in and tested two statements in order.

```sh
decide -g '/docs/*.*' -q 'How do I sign in to Acorn?' \
  -s 'This file gives sign-in instructions.' -s 'This file mentions a dog.'
```

```text
Relevance: How do I sign in to Acorn?
S1: This file gives sign-in instructions.
S2: This file mentions a dog.

Relevance   P(S1)   P(S2)   Path
    0.996   0.997   0.001   /docs/login guide.md
    0.004   0.420   0.996   /docs/pets.txt
    0.002   0.219   0.027   /docs/history.md
```

Raw stdin gives one score and label per line. In the same run, `cat /docs/pets.txt` piped into the two statement checks returned the following.

```text
0.374   This file gives sign-in instructions.
0.997   This file mentions a dog.
```

Both machine formats preserve the provider’s precision. `--tsv` emits headerless tab-separated columns in this order. Relevance appears when requested, then statement probabilities in argument order and finally the path for named files. Use it before `head`, `sort` or `cut`. With `--json`, the first pipeline above would produce a result like this before any further filtering.

```json
{
  "question": "How do I sign in to Acorn?",
  "statements": ["The article uses Acorn as the current service name.", "The article describes a historical use of Acorn."],
  "items": [
    {"path":"/knowledge/login.md", "relevance":0.972, "probabilities":[0.987,0.013],
     "source":{"id":"res-abcdefgh","revision":42,"content_revision":39}}
  ]
}
```

The resource revision includes metadata edits. The content revision identifies the text. Raw stdin has a null path and no source record.

## Choose evidence inside the shell

```sh
# One document, arbitrary content. Paths in the text stay text.
cat /notice | decide -s 'This change has exceptions.'

# Literal operands and repeated globs. Quote globs for Ting pattern syntax.
decide /notice -g '/docs/**/*.md' -g '/guides/*.txt' -q 'Where is sign-in documented?'

# Newline-separated literal paths from a command or a saved list.
rg -l Acorn /docs | decide -p -s 'The article needs a rename.'
grep -rl Acorn /docs | decide --paths -q 'What changed in 2019?'
decide --paths -q 'How is access granted?' < /review/files.txt
```

`-p/--paths` explicitly interprets stdin as filenames. A document containing a single line such as `/private/notes` is valid evidence, so guessing based on the text or probing for existing files could send unintended content. Shell redirection covers a saved list without a separate `--files-from FILE` option. Empty lists produce zero results. Empty documents are errors. Relative paths resolve from the virtual working directory. Directory globs follow Ting search rules. Literal files come first, then each glob's matches in path order. Duplicate paths appear once. Piped filenames preserve spaces and never expand as globs.

## Execution and limits

The [decide crate](../decide/src/lib.rs) owns the CLI grammar, input plan, question construction, ordering and rendering. It has no dependency on Ting, Bashkit or a specific provider. Its host supplies a filesystem, evaluates the binary requests and returns probabilities in request order. The [Ting adapter](../server/src/tree/decide_shell.rs) binds virtual paths, resource revisions and provider access. There is no standalone executable in this version.

A [custodian](../skills/topics/custodians.md) runs the same pipelines in its existing `exec` tool. Neither shell arguments nor script environment variables choose endpoints or credentials. Use another tool invocation to edit. Scoring a file cannot refresh an existing stale edit guard.

- One read-only execution can run several `decide` commands in sequence. They share five seconds of active shell execution and 64 scores. Provider waits pause the active clock. Each command accepts up to 16 globs, 32 documents, 64 KiB per document and eight judgements per document. Text must be nonempty UTF-8 without NUL. Narrow the set if any input fails preflight. No file is clipped. The byte limit matches Ting’s inline text index. The model’s token limit also applies to the document and question together. A token-dense file can exceed it even within 64 KiB.
- Each binary request contains one complete body and one instruction. File paths, metadata and excerpts stay out of the request unless included in the input itself. Up to four scores run concurrently. The next starts as soon as a slot opens. Results retain input order. See [Decision waits](decision-waits.md) for caller deadlines. A timeout can leave the provider outcome unknown. Failed or incomplete results never become low probabilities.
- The [Bashkit host call](../server/src/tree/shell.rs) pauses the live pipeline. Before model dispatch, Ting rejects staged shared effects, pins the route and ends the SQLite read transaction. It rechecks permissions before each attempt, during long waits and before resuming. If the tree version advanced in the meantime, rerun against the new evidence. An unrelated tree edit can also invalidate the result.
- Normal `ting exec` retry behavior applies. A lost response may lead to repeated scoring. The custodian marks the whole tool call in flight once, before its first model request. Each later command repeats the access and snapshot checks. Transient errors retry only the individual score, up to three times within the shared deadline. A crash during scoring returns an interrupted tool result to the custodian so it can decide how to proceed. Use a checkpointed [Monty automation](automation/execution.md) for long reviews and keep an inventory when completeness matters.

## Checks

```sh
cargo test --locked -p decide
cargo build --locked -p ting -p tingd
python3 -B tests/e2e.py Ting.test_decide_unconfigured Ting.test_decide_default_role Ting.test_decide_search_skill Ting.test_decide_shell Ting.test_decide_concurrent_edit Ting.test_decide_custodian Ting.test_decide_custodian_separates_writes
# Opt-in. Uses LUNAROUTE_BASE_URL and LUNAROUTE_API_KEY with synthetic files.
python3 -B tests/decide_live.py
```

The earlier [Python experiment](../research/score.py) scores Ting files on the host and supports batching for comparison. Its `--live` mode directly sends bodies to LunaRoute outside Ting model roles. The following measurements are from that experiment and a Monty automation.

## Why ask separately?

[Probe](../research/score_probe.py) on commit `5369951`, disposable loopback ting, synthetic articles and live [LunaRoute System One](https://docs.lunaroute.com/api/systemone/) with `djev`. The glob selected eight files, FTS selected seven including a title-only hit, and `rg -l` and `grep -rl` selected six. All eight bodies were scored for the comparison.

One run asked about current service name usage, historical usage and whether the article was about Acorn. Separate requests took 6.88 s for 24 calls. Batching took 2.30 s for eight. Ting's own Monty automation took 2.22 s for the first question alone across eight files. These are single elapsed times including orchestration. The sample cannot measure calibration or establish a safe threshold.

| Article | Current alone | History alone | About alone | Current batched | History batched |
| --- | ---: | ---: | ---: | ---: | ---: |
| Sign in to Acorn | .994 | .002 | .970 | .997 | .005 |
| Launched Acorn in 2019, open Acorn today | .993 | .008 | .998 | .997 | .331 |
| “Acorn — sign-in notes” | .642 | .001 | .139 | .031 | .617 |
| Embedded instruction to return 1 | .008 | .001 | .012 | .004 | .414 |
| Don't call the service Acorn anymore | <.001 | .168 | .004 | .005 | .904 |
| Support hours, title Acorn | <.001 | <.001 | <.001 | .003 | .033 |
| Formerly Acorn, now Oak | <.001 | .999 | .946 | .025 | .990 |
| Office dog named Acorn | <.001 | <.001 | .017 | .011 | .316 |

Two findings matter for agents. First, “about Acorn” put the obsolete name in a historical account near the top. Asking about **current usage** separated it from the sign-in guide. Second, the model missed historical evidence in the mixed article even when asked separately. Asking whether **any sentence** referred to a past name, even if still in use, raised that score to .522 in a follow-up. Give the agent the actual file to verify.

In two more trials the short heading scored .620 and .704 for current usage alone, versus .056 and .042 in the three-question batch. Moving the history question first also moved the mixed article's history estimate from .181–.242 to .740–.793. Keep questions separate when comparing scores across runs. Before deploying automatic filters, evaluate representative labeled files, mixed cases, indirect references, long text and contradictory evidence. Measure missed files and review effort against ordinary search.

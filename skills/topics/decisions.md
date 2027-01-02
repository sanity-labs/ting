# Rank evidence with decide or ask typed questions in Monty

## Score evidence in the virtual shell

The standard shell includes `decide` for agents and custodians. **It sends the selected text and questions to the ting’s configured Decision model.** Run `ting exec 'decide --help'` even without a model. See `ting skill search` for candidate selection. You can run several `decide` commands in one read-only `exec`. Run edits separately.

These examples run from the host. Inside the shell run the inner script directly. See `ting skill shell`.

```sh
ting exec 'ting search -l Acorn /docs | decide --paths -q "How do I sign in to Acorn?"'
ting exec 'decide -g "/docs/*.md" -g "/guides/**/*.md" -s "This page needs a rename." -s "This page contains historical quotes." --json'
ting exec 'cat /notice | decide -s "This notice lists exceptions."'
```

Repeat `-s` to estimate each statement independently. Add `-q` to sort by usefulness for answering a question. The legend maps each probability column to its statement. Plain stdin scores one document. Use `--paths` for filenames from `rg -l`, `grep -rl` or `ting search -l`.

`--tsv` emits headerless rows with relevance if requested, probabilities in statement order and the path if present. `--json` includes the question, statements, scores and available source revisions. Both preserve full precision. Read the evidence before acting.

Transient failures retry only the affected score. Provider waits pause the five-second shell budget. Manual exec allows up to 35 seconds for scoring within the HTTP exchange. Answers use the remaining research budget. Custodians allow 90 seconds per attempt and up to three quick retries. Missing scores are unknown. Use Monty for durable waits. Commands share 64 scores per execution. Each accepts up to 32 files, 64 KiB per document and eight scores per file. The byte limit matches Ting’s full-text index. A model can still reject a document that exceeds its token limit. Ting never clips the text. Pipe a selected excerpt to score just that passage.

## Search the built-in guides

On the host use `ting skill -q "How do I backfill a channel?" --in TING`. Inside the shell use `decide --skills -q "How do I backfill a channel?"`. Each guide consumes one score in the shared limit of 64. Run this separately from large scans. Only the question and daemon guides go to the Decision provider. The best guide follows the rankings. Use `ting skill --find "channel"` for offline words.

## Choose a role

Both `decide` and Monty’s `decision()` use `[roles.decision]` in `/.config/models.toml` by default. Override with `decide --role fast` or `decision(role="fast", ...)` when that role is configured. See `ting skill models`. The shell requires binary support. Monty requires all requested question types on one route.

## Ask typed questions in Monty

Only the supplied questions and state go to the selected model. Automation review includes the default role when omitted. Specify overrides as literals or a choice of literals.

```python
from ting import decision, subscribe

@subscribe("/changes/*.md", events="message")
def triage(event):
    result = decision(
        state={"title": event.tldr, "text": event.body},
        questions={"relevant": {"type": "binary",
                   "instructions": "Does this change the glossary?"}})
    print(result.answers["relevant"].probability)
```

Each named question needs `type` and `instructions`. Use these criteria and answer fields.

- `binary` optionally defines `criteria` for `"true"` and `"false"`. Read `probability` of true.
- `choice` takes a `criteria` map of two or more IDs to descriptions. Read `choice`, `probabilities[id]`, `confidence`.
- `score` takes an ordered list of at least two levels. Read fractional zero-based `score`, `legend`, `probabilities`, `confidence`.
- `box` requires `box,image` and state like `[{"type":"image","resource":"/a.png","revision":17}]`. Pin the current PNG/JPEG content revision. Read normalized `box.left`, `top`, `right`, `bottom` and `confidence`.

The call commits prior work. Recheck state after resuming. Invalid answers fail the run. See `ting skill automation-runs`.

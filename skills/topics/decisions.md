# Ask typed questions about shared evidence

In a Monty automation, call `decision` with a literal role from `ting skill models`. Only the supplied questions and state go to the selected model.

```python
from ting import decision, subscribe

@subscribe("/changes/*.md", events="message")
def triage(event):
    result = decision(
        role="judgement", state={"title": event.tldr, "text": event.body},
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

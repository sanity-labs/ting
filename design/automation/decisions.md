# Decisions

Draft · [Overview](README.md) · [Model roles](models.md) · [Async execution](execution.md)

A Decision evaluates one or more named questions against shared evidence. Give the script the full typed answers so it can choose a threshold, compare alternatives, ask for review or pick a model role for a mission. No tools or ambient access to the ting are needed.

The default role is `decision`, shared with the shell’s [decide command](../file-scoring.md). To select another configured role, pass `role="fast"` in Monty or `--role fast` in the shell.

## One request, three judgements

```python
from ting import decision

result = decision(
    state={"notice": "Acorn is now Oak. Historic editions retain Acorn."},
    questions={
        "exception": {
            "type": "binary",
            "instructions": "Does the notice explicitly exempt some uses?",
            "criteria": {"true": "Names a group to preserve.",
                         "false": "Applies uniformly."},
        },
        "topic": {
            "type": "choice",
            "instructions": "What changed?",
            "criteria": {"name": "A name", "cost": "A price", "other": "Another change"},
        },
        "scope": {
            "type": "score",
            "instructions": "How widespread is the change?",
            "criteria": ["No uses", "Some uses", "All uses"],
        },
    },
)

exception = result.answers["exception"]
topic = result.answers["topic"]
scope = result.answers["scope"]
print(exception.probability, topic.choice, topic.probabilities["name"])
print(scope.score, scope.probabilities, scope.legend, scope.confidence)
```

One async call ends the preceding transaction. Each question sees the same state independently. To use an answer as evidence for another question, start another call. For multiple applicable labels, use one binary question per label. For a single mutually exclusive classification, use a choice.

A synthetic provider probe with this notice illustrates why the full distribution matters. The model assigned about 0.988 to an exception and 0.997 to a name change. For scope it put about 0.010 on no uses, 0.704 on some and 0.286 on all. Its weighted score was 1.276 on the 0–2 scale. A caller can see how much support remains for a broader interpretation. The probe called the provider directly. Tests should allow for variation.

## Types and evidence

The [TypeSafe primitive reference](https://docs.typesafe.ai/primitives) describes the four capabilities targeted here. Only the adapter needs provider-specific field names. Preserve the provider's answer precision.

| Ting type | Question criteria | Python answer |
| --- | --- | --- |
| `binary` | Optional definitions of true and false | `probability` of true, in [0, 1]. Maps to Jev's `noul` |
| `choice` | Map of option IDs to descriptions | `choice`, `probabilities` keyed by option, `confidence` |
| `score` | Ordered level descriptions, numbered from zero | Fractional `score`, ordered `probabilities`, `legend` and `confidence` |
| `box` | A target description in the instructions and an image in state | `box.left`, `box.top`, `box.right`, `box.bottom` as normalized coordinates and `confidence` |

Use exact question IDs as mapping keys. Accept text, nested objects and lists for state. Allow structured instructions and criteria where supported, preserving order and native structure. Support image parts by explicit resource and content revision. The host checks access, size and destination before transmitting bytes. Keep external URL fetching out of the interpreter. Treat image support and Box support as distinct capabilities.

For example, an image-capable Decision can check an illustrated guide after a product redesign.

```python
from ting import decision

inspection = decision(
    role="visual-check",
    state=[{"type": "image", "resource": "/guide/toolbar.png", "revision": 17}],
    questions={
        "present": {"type": "binary", "instructions": "Is the old logo visible?"},
        "where": {"type": "box", "instructions": "The old logo in the toolbar"},
    },
)
```

This requires an additional role with both capabilities. A Box can return coordinates even when the target is absent. Check presence independently before using them. See [Box semantics](https://docs.typesafe.ai/primitives/box).

## Who chooses what to do?

The script owns the policy. A probability near one half is information. Automatically turning it into `True`, `False` or `None` would discard evidence. Give a choice an explicit fallback option when appropriate. For scores, inspect individual level probabilities when a split between extremes matters. [Provider confidence](https://docs.typesafe.ai/confidence) describes the distribution and can differ from the winning option's probability. Keep both.

For the example above, a caller might use a more capable custodian whenever an exception is plausible. An uncertain answer still leads to a review. The [overview](README.md) shows that composition. Tune any numeric thresholds against representative examples for each model. No threshold is built into Ting.

## Adapter and failure contract

A role selects an eligible [provider and model](models.md). A System One adapter can translate `binary` to `noul` and return its numeric value. For scores, normalize numeric string keys to ordered zero-based levels, checking the mapping against the supplied rubric. Keep provider-specific details in protected diagnostics. Alternative adapters must declare the exact primitives, input shapes and limits they can satisfy.

Validate all IDs, tagged answer types, distributions, finite ranges, confidence values, score bounds and box geometry. Check probability totals with a rounding tolerance. Reject missing entries and malformed results visibly. Never invent a distribution or treat a provider error as a judgement. If a request exceeds a model limit, explain which limit. Let the caller split questions or choose evidence deliberately.

Return `answers`, `call_id`, resolved `role`, `provider`, `model` and reported `usage`. Record the original state, questions, referenced revisions, resolved route, adapter version, timing and validated result under the [history policy](custodians.md). Exclude credentials. Resuming the parent consumes the recorded result. A deliberate new call creates a new judgement.

## Review checks

Round-trip a mixed batch through two fixture adapters. Include structured criteria, a close choice, a split score, an absent target, unsupported image input, partial answers and a restart after completion. Confirm that dry runs make no requests, low confidence never causes automatic fallback, and unsupported features are diagnosed before sending evidence.

# Models and roles

Draft · [Overview](README.md) · [Decisions](decisions.md) · [Custodian calls](custodians.md) · [Implementation plan](implementation.md)

A librarian prompt can serve a quick spelling check and a collection-wide reconciliation. The automation knows which task it is assigning. It chooses a **role** for each call. The ting orders the acceptable provider and model pairs for that role. The host controls which pairs exist and how to call them.

The division follows [Spinor's model roles](https://github.com/sanity-labs/spinor/blob/6a379c3efa82a52f8c427c235d005833cee80e28/README.md#providers-and-model-roles). Ting puts the provider catalogue and role assignments in separate files and gives each role an ordered list. The following TOML and filenames are proposals.

## Explore with `ting models`

Start with the choices available in the current ting. Use the same `--in` and `--json` conventions as other Ting commands. The following session illustrates the proposed CLI.

```sh
ting models providers
ting models
ting models --provider gateway --refresh
ting models --supports tools
ting models --supports decision
ting models show gateway deepseek-4.1-flash
ting models roles
ting models explain review --supports tools
```

```text
$ ting models explain review --supports tools
review   Review changes across many articles
1  secondary  example-large       unavailable   credential missing
2  gateway    deepseek-4.1-flash  selected      tools
Source  /.config/models.toml, revision 18
```

* `providers` shows permitted connection names, provider families, listing support, credential readiness and last refresh outcome. Show a useful setup hint if the host has no providers.
* The default list shows provider, exact model ID, supported uses, known limits and availability. Filter by provider or capability. `decision` matches a route with at least one typed question capability. Allow exact filters such as `binary` and `box`. Keep IDs opaque. A model like `maker/model:variant` is one argument to `show`.
* `show` explains capability sources, effective limits, aliases if known, freshness and roles using the pair. Distinguish unknown support from explicit lack of support. An advertised ID alone cannot establish tool support or permission to run it.
* `roles` summarizes each role and its ordered preferences. `explain` uses the actual resolver in preview mode. Show every candidate, its origin, any exclusion and the first match. If input size or modalities are unknown, label selection provisional. No model calls or credential probes occur.
* Return the same facts as structured data. Keep provider and model ID separate. Use a stable order and explicit continuation for long lists. Report partial results and sanitized per-provider errors. A targeted refresh that fails must signal failure even if cached results are available.

### What discovery can change

The daemon owns the catalogue. The CLI reads a filtered projection for the selected ting. Start with the host declarations plus any available cached metadata. An explicit provider refresh asks the daemon to fetch model metadata only. Keep the default inspection path usable offline. Never send project text or perform inference to list models.

For the first release allow a joined actor with ordinary read access to see the ting's approved catalogue. Propose limiting explicit refresh to regular tokens with membership. Recheck visibility on each page. Keep refresh requests bounded and coalesce simultaneous refreshes per provider. No API accepts an arbitrary URL or a secret from a script. Never emit credential values, endpoint addresses, raw upstream errors or other tings' configuration.

A host can choose to expose additional advertised IDs for exploration. Label them `discovered` until the host enables them. An ordinary refresh cannot grant model access, change the order of role entries or rewrite either file. Keep declared custom models usable when listing is unsupported. Track listing success separately from actual invocation readiness. Mark the last good data stale on failure. Invalidate cached data when the destination or credential scope changes.

### Initial providers

| Family | Discovery | Custodian route |
| --- | --- | --- |
| OpenAI | [Models](https://developers.openai.com/api/reference/resources/models/methods/list) provides IDs and ownership. Fill capability gaps from host declarations. | Responses or explicitly configured Chat Completions |
| OpenRouter | [Catalogue](https://openrouter.ai/docs/api/api-reference/models/list-all-models-and-their-properties) defaults to text output. Fetch decision listings too with `output_modalities=decisions`. Preserve endpoint and parameter metadata. | OpenRouter chat with the chosen exact ID |
| Anthropic | Follow [Models](https://platform.claude.com/docs/en/api/models/list) cursors. Preserve reported limits and capability fields when available. | Messages |
| Custom OpenAI-compatible | Configured base URL plus standard model listing when available. Permit static declarations and provider-specific metadata. | Chat Completions by default. Opt in to Responses where supported. |

Start with Rig for listings and model calls. The [OpenAI client](https://github.com/0xPlaygrounds/rig/blob/314b0aa48fe6d3b94f4d0a38850df67286af922b/crates/rig-core/src/client/openai.rs) and [Anthropic client](https://github.com/0xPlaygrounds/rig/blob/314b0aa48fe6d3b94f4d0a38850df67286af922b/crates/rig-core/src/client/anthropic.rs) in 0.48.0 expose `list_models()`. [OpenRouter](https://github.com/0xPlaygrounds/rig/blob/314b0aa48fe6d3b94f4d0a38850df67286af922b/crates/rig-core/src/providers/openrouter/mod.rs) uses a gateway dialect. Keep a small adapter for filtered catalogue requests and metadata Rig does not expose. Add another family when its listing, authentication, tools, error handling and recovery pass the same fixtures.

Connection family, inference protocol and model capability are distinct. A compatible chat endpoint may also serve a separate System One API. Verify typed Decision support per model and protocol. Keep external provider fallbacks explicit so a gateway cannot silently override the ting's destination policy.

## On the host

The operator points tingd at a file outside all tings, for example `/etc/ting/models.toml`. Each provider names its connection settings and credential source. Each model declares its exact provider ID, protocol and capabilities. A single gateway can offer several protocols. Provider names and model IDs below illustrate a setup. Bind the example environment names on the host.

```toml
version = 1

[providers.gateway]
family = "openai-compatible"
base_url_env = "GATEWAY_BASE_URL"
credential_env = "GATEWAY_API_KEY"

[providers.gateway.models."deepseek-4.1-flash"]
protocol = "openai-chat"
capabilities = ["tools"]

[providers.gateway.models.djev]
protocol = "systemone"
capabilities = ["binary", "choice", "score"]

[providers.secondary]
family = "openai-compatible"
base_url_env = "SECONDARY_BASE_URL"
credential_env = "SECONDARY_API_KEY"

[providers.secondary.models."example-large"]
protocol = "openai-chat"
capabilities = ["tools"]
```

Supported family names are `openai`, `openrouter`, `anthropic` and `openai-compatible`. Native families can use their standard base URLs. Custom providers require a host-defined endpoint. The host can declare context, output, image and question limits and supported effort settings per model. Enforce provider availability for each ting at the host. Only expose eligible provider names, model IDs, capabilities, limits and redacted availability diagnostics. The server resolves credentials and destinations. Nothing in a ting, prompt or model response can supply a provider URL, read a key or redefine a protocol.

## In each ting

The versioned file `/.config/models.toml` gives local names to work and orders acceptable routes. The first compatible and available entry wins. Separate fields allow IDs containing slashes.

```toml
version = 1

[roles.flash]
description = "Narrow checks and smoke tests"
routes = [
  { provider = "gateway", model = "deepseek-4.1-flash" },
]

[roles.review]
description = "Review changes across many articles"
routes = [
  { provider = "secondary", model = "example-large" },
  { provider = "gateway", model = "deepseek-4.1-flash" },
]

[roles.decision]
description = "Typed decisions over supplied evidence"
routes = [
  { provider = "gateway", model = "djev" },
]
```

These names are examples. A ting needs only the roles it uses. A single entry expresses a hard preference. List a fallback only if its quality, cost and data destination are acceptable. In this example the operator considers Flash acceptable for review when the preferred route is unavailable. Remove that second entry if the job requires the larger model. A role can express a task, a capacity tier or a specific test fixture. Shell `decide` and Monty `decision()` default to `decision`. Use `--role NAME` or `role="NAME"` to select another configured role. Custodians require an explicit tool-capable role.

## Resolving a call

1. Review the role names reachable from the automation and their ordered routes at enable time. A script can choose between roles at runtime. A simple first rule is to allow literal names and finite alternatives such as `"review" if complex_case else "flash"`. Reject unresolved choices during review. Manual scripts resolve their requested role under current caller authority.
2. Validate each role and identify incompatible routes before dispatch. Custodians require tool support. A Decision requires every requested primitive and input modality on one route. Include the actual context size and requested effort in the compatibility check. Never truncate the request or substitute a different primitive to fit.
3. Walk the declared order. Skip unavailable credentials, incompatible models and locally known outages with recorded reasons. Try a later entry after a definite pre-execution rejection such as a rate limit. Respect an explicit denial, invalid input or an uncertain provider outcome. The [recovery rules](execution.md) govern an ambiguous request. A valid answer with low confidence is a completed Decision.
4. Record the role, role definition revision, permitted routes, selection, resolved model version when supplied, and each attempt. A compatible model might have different probability calibration. A script relying on a tuned threshold should pin the role to one tested model or explicitly handle each returned route.
5. Pin a custodian to its resolved route for the mission, including compaction and restart. After work has started, an unavailable route pauses the mission with a visible reason. Moving live context to another provider needs an explicit recovery choice. A new invocation starts selection afresh.

Resolve before committing the async boundary when possible. If no route is usable, return a diagnostic for each candidate. After a committed boundary, report an unavailable operation and preserve all earlier effects. An absent model file must leave local scripts and unrelated tings usable.

## Edits and inspection

The review covers the referenced role definitions and their data destinations. A proposed default is to compare those definitions individually so changes to an unused role have no effect. Changed routes or destinations require renewed approval for dependent automations. Rotating credentials for an unchanged route does not. Revocations take effect immediately. Never restore an obsolete destination just because a checkpoint mentions it.

Preview a call without contacting any provider. Show its requested role, applicable capabilities, ordered candidates, exclusions and likely selection. Validate edits atomically. Reject unknown host references, malformed or empty lists and duplicate routes. Distinguish an unavailable configured service from an unknown model.

## Tests before release

Use deterministic fixtures for ordering, missing credentials, unsupported question types, reload during suspension and outage recovery. For an optional live smoke test, use a synthetic change notice with a historical exception. Have Flash request a mock article and finish with its disposition. Ask a Decision route three independent questions about the exception, subject and scope. Check structure and meaning without expecting exact numeric answers. A short provider test says little about performance across thousands of calls.

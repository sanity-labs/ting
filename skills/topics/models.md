# Explore providers, models and ordered role preferences

The host chooses which models a ting may use. Join a ting first.
Add `--in TING` to select it. Use `--json` for structured output.

```sh
ting models providers
ting models
ting models --supports tools
ting models --supports decision
ting models --provider gateway --refresh
ting models show gateway deepseek-4.1-flash
ting models roles
ting models explain review --supports tools
```

Listings are offline unless you specify `--refresh`. Refresh contacts
only the named provider's model catalogue, requires a regular token and
sends no project data. A failed refresh leaves previous results marked
stale. Use `--limit` and `--cursor` to page. Model IDs may contain slashes.

`configured` means declared by the host with credentials available or
anonymous access enabled. No inference test has run. `discovered` models
are advertised only. Ask the host operator to declare them before use.
An unknown reported capability appears as null. Host declarations decide
which routes qualify. Multiple `--supports` filters must all match.

## Host setup

Supply a host TOML file outside the ting with `--models-file` or
`TING_MODELS_FILE`. Restart tingd after changing the file or environment.
No file is needed for ordinary work. Provider families are `openai`,
`anthropic`, `openrouter` and `openai-compatible`. The first three have
standard API URLs. For custom endpoints use `base_url` or `base_url_env`
with an HTTPS API root including its version, or HTTP on loopback.
Choose `credential_env` or explicitly allow `anonymous = true`.

```toml
version = 1
[providers.gateway]
family = "openai-compatible"
base_url_env = "GATEWAY_BASE_URL"
credential_env = "GATEWAY_API_KEY"
tings = ["t-12345"]
expose_discovered = true

[providers.gateway.models."deepseek-4.1-flash"]
protocol = "openai-chat"
capabilities = ["tools"]

[providers.gateway.models.djev]
protocol = "systemone"
capabilities = ["binary", "choice", "score"]
```

Omitting `tings` enables the provider for every ting on this daemon.
Omit `expose_discovered` to hide undeclared IDs. Set `list_models = false`
for a static catalogue. Model protocols are `openai-chat`, `openai-responses`,
`anthropic`, `decisions` and `systemone`. Optional fields `context_length`
and `max_output_tokens` specify token limits.

## Ting setup

Save `/.config/models.toml` as a regular text file in the ting. Keep
credentials and endpoints out of it. Add routes in preference order.
Only list alternatives that may receive the same data.

```toml
version = 1
[roles.review]
description = "Review knowledge articles"
routes = [{ provider = "gateway", model = "deepseek-4.1-flash" }]

[roles.judgement]
description = "Classify changes"
routes = [{ provider = "gateway", model = "djev" }]
```

Explain previews the first eligible route and any alternatives. It
does not send an inference request or check live service availability.

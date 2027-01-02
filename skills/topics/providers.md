# Configure host providers, model access and caching in tingd

For host setup save this TOML outside tings. Restrict access with `tings` before starting the daemon. Omitting it allows **all tings**. Use `[]` to allow none.

## Set the context window and compaction threshold

Set the named variables in the daemon's environment. Use the gateway's HTTPS API root including its version. Replace the sample IDs and set `context_length` to the served window (default 32,000 tokens). For windows of 1M tokens or more, compaction defaults to 400,000 current tokens. Smaller models use the full window minus reply space. Override with `compact_after_tokens` per tool model. `max_output_tokens` sets a reply budget. For non-streaming chat and summaries, `chat_timeout_seconds` covers the full response including queueing and generation (default 1800, positive integer). Connection setup has a separate 10-second limit. Check effective settings with `ting models show PROVIDER MODEL`.

```toml
version = 1
[providers.gateway]
family = "openai-compatible"
base_url_env = "GATEWAY_BASE_URL"
credential_env = "GATEWAY_API_KEY"
tings = ["t-12345"]

[providers.gateway.models."deepseek-4.1-flash"]
protocol = "openai-chat"
capabilities = ["tools"]
context_length = 1048576
compact_after_tokens = 400000
chat_timeout_seconds = 1800

[providers.gateway.models.djev]
protocol = "systemone"
capabilities = ["binary", "choice", "score"]
```

```sh
tingd --data-dir ./data --models-file /etc/ting/providers.toml
```

The flag overrides `TING_MODELS_FILE`. Restart after edits. Service settings preserve automation approvals. No file disables model access. Verify with `ting models providers` from a joined client.

Families `openai`, `anthropic` and `openrouter` have default URLs. Use protocols `openai-responses`, `anthropic` or `openai-chat` for tools. Decisions need `systemone` or `decisions` and declared question types. Add `image` for images and `box` for localization.

Custodian caching uses OpenAI prompt keys, Anthropic ephemeral caching and OpenRouter sticky sessions. Compatible gateways keep their defaults. Check `usage.cached_input_tokens` in `ting automation show RUN_ID` when reported.

Use `base_url` or `base_url_env` for overrides. Only loopback permits HTTP. Choose `credential_env` or explicit `anonymous = true`. Set `list_models = false` for static lists or `expose_discovered = true` to show undeclared IDs. Only declared models can serve roles. See `ting skill models`.

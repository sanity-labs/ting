# Configure model providers in tingd

Keep this host TOML outside tings. Set the named variables in the daemon's environment. Use the gateway's HTTPS API root including its version. Replace the sample ting ID and model IDs.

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

[providers.gateway.models.djev]
protocol = "systemone"
capabilities = ["binary", "choice", "score"]
```

```sh
tingd --data-dir ./data --models-file /etc/ting/providers.toml
```

The flag overrides `TING_MODELS_FILE`. Restart after edits. No file disables model access. Omitting `tings` allows **all tings**. Use `[]` to allow none.

Families `openai`, `anthropic` and `openrouter` have default URLs. Use protocols `openai-responses`, `anthropic` or `openai-chat` for tools. Decisions need `systemone` or `decisions` and declared question types. Add `image` for images and `box` for localization.

Use `base_url` or `base_url_env` for overrides. Only loopback permits HTTP. Choose `credential_env` or explicit `anonymous = true`. Set `list_models = false` for static lists or `expose_discovered = true` to show undeclared IDs. Only declared models can serve roles. See `ting skill models`.

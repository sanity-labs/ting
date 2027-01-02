# Choose model roles, check routes and inspect compaction

Join the ting first. Use `--in TING` if needed. Host setup is in `tingd skill providers`.

Inside `ting exec`, use `ting models roles` and `ting models explain` to
check role choices for `answer` and `decide`. These commands see staged
edits to `/.config/models.toml`. Run `--refresh` on the host.

```sh
ting models providers
ting models --supports tools
ting models --supports decision
ting models --provider gateway --refresh
ting models show gateway deepseek-4.1-flash
```

## Check compaction and availability

`show` includes the effective compaction threshold for declared tool models. Windows of at least 1M tokens default to 400,000. Smaller models reserve reply space. Set `compact_after_tokens` on the host model and restart tingd. It applies to current context, including cached tokens.

Only `--refresh` contacts the provider for listings. It needs a regular token. Failed refreshes mark cached data stale. Page with `--limit` and `--cursor`. A discovered ID needs host declaration. Configured means credentials are present or anonymous access is enabled. Neither proves inference works.

## Route a role to a provider

Save this as `/.config/models.toml` in the ting. Use exact visible provider and model IDs. Keep secrets on the host.

```toml
version = 1
[roles.answer]
description = "Research questions about this ting"
routes = [{ provider = "gateway", model = "deepseek-4.1-flash" }]

[roles.review]
description = "Review knowledge articles"
routes = [{ provider = "gateway", model = "deepseek-4.1-flash" }]

[roles.decision]
description = "Classify notices"
routes = [{ provider = "gateway", model = "djev" }]
```

```sh
ting models roles
ting models explain answer --supports tools
ting models explain review --supports tools
ting models explain decision --supports binary,choice
```

Order routes by preference. The first with credentials and all required capabilities wins. A call stays on that route. Every candidate may receive data. Explain previews selection without inference. Review and re-enable affected automations after editing a referenced role in the ting. Host settings preserve approvals.

## Ask a read-only agent to research the ting

Use `ting answer -p "What changed this week?"` for read-only research. The default `answer` role needs `tools`. Choose another with `--role NAME`. Your prompt and shell results go to the selected model. If the agent uses `decide`, selected evidence also goes to the Decision provider.

Shell `decide` and Monty `decision()` default to the `decision` role. Override it with `--role NAME` or `role="NAME"`. Selection stays within that role. A custodian still needs an explicit tool-capable role. See `ting skill decisions` and `ting skill search`.

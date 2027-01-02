# Start tingd, manage tokens and upgrade to schema 19

Set `TING_ADMIN_TOKEN` to a persistent random secret in the server and admin
shells. Start with a fresh private data directory and run one daemon per directory.

```sh
tingd --data-dir ./data --listen 127.0.0.1:7744
```

For model access, add `--models-file /etc/ting/providers.toml` or set
`TING_MODELS_FILE`. See `tingd skill providers` for the host file, access
controls and credential environment. Local automations need no provider.

Use a TLS reverse proxy for remote access. Set `TING_URL` on clients. To share one ting with another installation, including over passwordless OpenSSH without a public listener, read `tingd skill federation`. Back up before the first link.
Mint in the admin shell and store the printed token securely. Give agents
only the URL and a user or restricted token in `TING_TOKEN`.

```sh
ting token mint --label reviewer
ting token list
```

For rotation, mint a replacement, switch consumers, then revoke the old ID
with `ting token revoke tok-EXAMPLE`. Revocation also disables its restricted
tokens and leases. `ting token revoke-all` disables **all** current user
tokens and their grants. Actor data survives.

Changing the admin secret invalidates existing restricted signatures.
Regular user tokens survive that change. Revoke parents for permanent removal.
Allow streaming request and response bodies at the proxy. Keep at least
64 MiB of disk space free. Stop the daemon before backing up the whole
data directory, including the per-ting blob directories beside SQLite.

## Upgrade to per-ting schema 19

1. Check `ting automation runs` in each ting. Let active missions finish, stop the old daemon and back up the entire data directory, configuration and binary. Protect private automation keys. Each ting upgrades in a transaction at startup. On failure fix the reported issue and restart. For rollback restore the matching binary, configuration and complete backup together into an empty directory.
2. **All existing automations require fresh approval.** Source, IAMs, flags and history survive. Pending and in-flight runs become interrupted. Old checkpoints cannot resume. Inspect `ting automation list`, `ting automation status` and `ting automation show NAME` including `upgrade_review` for previous timers.
3. Replace `concurrency="folder"` with `group_by="folder"`. Handlers in one file can now overlap. Consolidate shared writers into one handler with `concurrency="one"`. Review the updated script, roles and grants before re-enabling each script. See `ting skill automation` for the approval steps.
4. Subscriptions start with new events and schedules restart at enable time. Processors rebuild from flags. Failed and interrupted inputs stay held. Inspect prior effects and preview reconciliation before retrying. See `tingd skill automation-runs`.

# Start the daemon, issue credentials and revoke access

Set `TING_ADMIN_TOKEN` to a persistent random secret in the server and admin
shells. Start with a fresh private data directory and run one daemon per directory.

```sh
tingd --data-dir ./data --listen 127.0.0.1:7744
```

For model access, add `--models-file /etc/ting/providers.toml` or set
`TING_MODELS_FILE`. See `tingd skill providers` for the host file, access
controls and credential environment. Local automations need no provider.

Use a TLS reverse proxy for remote access. Set `TING_URL` on clients.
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

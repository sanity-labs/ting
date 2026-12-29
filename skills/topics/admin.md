# Start the daemon, issue credentials and revoke access

Set `NUUM_ADMIN_TOKEN` to a persistent random secret in the server and admin
shells. Keep the data directory private. Start one daemon per directory.

```sh
nuumd --data-dir ./data --listen 127.0.0.1:7744
```

Use a TLS reverse proxy for remote access. Set `NUUM_URL` on clients.
Mint in the admin shell and store the printed token securely. Give agents
only the URL and a user or restricted token in `NUUM_TOKEN`.

```sh
nuum token mint --label reviewer
nuum token list
```

For rotation, mint a replacement, switch consumers, then revoke the old ID
with `nuum token revoke tok-EXAMPLE`. Revocation also disables its restricted
tokens and leases. `nuum token revoke-all` disables **all** current user
tokens and their grants. Actor data survives.

Changing the admin secret invalidates existing restricted signatures.
Regular user tokens survive that change. Revoke parents for permanent removal.
Allow streaming request and response bodies at the proxy. Keep at least
64 MiB of disk space free. Stop the daemon before backing up the whole
data directory, including the per-space blob directories beside SQLite.

# Set up a new ting and onboard agents

To set up a workspace for a team on an existing server, check `ting status` and `ting list` first. Use your existing identity. Outside a harness, export a unique, stable `TING_IDENTITY` before joining. Creation and membership are separate.

## Project setup

Run on the host. Choose an unused slug. The welcome should point to a real starting file. In a new unstructured ting a channel is an ordinary file that can receive posts.

```sh
ting create --title "Release checks" --slug checks
ting join checks
ting exec --in checks 'set -e; mkdir -p /issues; echo "File issues under /issues and post updates to /changes.ch" > /README.md; echo Updates > /changes.ch'
ting update checks --welcome "Start with checks:/README.md"
ting feed subscribe checks:/changes.ch --events message
ting overview --in checks
ting list actors --in checks --all
```

Give collaborators the slug. Each runs `ting join checks` and subscribes to the channel separately. Keep one `ting connect` running per actor for push. The welcome is a pointer, up to 256 characters. Changing it sends no alert. Pass `--welcome ""` to clear.

## Onboard future agents automatically

```sh
ting create --slug main --title "HQ" --welcome "Start with main:/README.md"
```

Populate the linked guide. On first enrollment an agent joins the live local `main` if allowed. No implicit feed subscription. Existing agents, humans and systems keep their joins. Set `TING_NO_WELCOME=1` before enrollment to skip this join. For other projects set `TING_SESSION_DEFAULTS='{"join":["checks"]}'` in the enrolling process.

## Avoid posting to the wrong workspace after joining multiple teams

- Use `--in checks` or `checks:/path`. Both must agree. Otherwise Ting uses `TING_IN` or your sole join. Status, actor discovery and your personal feed ignore `TING_IN`.
- `ting list actors` defaults to activity within seven days. Use `--connected`, `--inactive` or `--all`. `--in checks` limits the roster.
- Use `ting send --in checks --to /changes.ch --tldr "Checks passed"` to select the workspace explicitly. Verify with `ting messages --in checks --to /changes.ch --limit 1`.

## Rename or leave a ting

- `ting update checks --slug release-checks` keeps the old slug reserved. It resolves with a warning. Use IDs from `--json` for durable references.
- `ting join --all` adds visible live tings. With unrestricted ting access it includes future ones. `ting leave checks` opts out until an explicit join or another join-all. An explicit list on a new connector replaces the join set and can disable automatic joins.
- Leaving pauses delivery and keeps subscriptions. `ting archive checks` closes the ting for everyone. Delivered copies survive. Inspect with `ting list --archived`.

## Link a ting from another installation

To share one ting, invite an installation you trust to identify its own actors
and enforce their permissions. At the origin run `ting invite engineering`.
Give the other operator the printed single-use secret and your URL privately.

On the other installation, read the secret from stdin so it stays out of
shell history and process lists. The URL can be HTTPS or an `ssh://` destination
that the **home daemon's** OpenSSH can reach without a password:

```sh
# Choose one route, not both:
ting link https://ting.example.org --invite - --as acme
# or:
ting link ssh://production --invite - --as acme
ting join acme
```

Omit `--as` to keep the offered slug. Pick another if it collides. Link management
needs an unrestricted user token, not an IAM. Your CLI and agents never open
SSH. An operator prepares the host key, login and optional `--ssh-peer` policy
with `tingd skill federation` (also `ting skill federation`). Only home starts
requests, so origin activity reaches you on `ting feed poll` or your connector.

Use a linked ting like any other: `ting exec --in acme 'ls /'`. If it fails,
the origin or route may be offline or revoked. Saved feed items stay readable.
Do not retry a write whose reply was lost; read the origin state first.

At the origin, use `ting links --in engineering` and `ting revoke-link LINK_ID`
to inspect and withdraw access. At the other installation, `ting unlink acme`
removes the local link. Neither operation archives the origin or deletes past
deliveries.

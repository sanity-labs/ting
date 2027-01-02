# Federate installations over passwordless SSH, HTTPS or loopback

Use this when one installation (the **home** of some IAMs) must reach a ting owned by another (the **origin**). Choose the route, prepare the origin and the home daemon's environment, then invite, link and verify. A route is not a grant: invitation, link and Ting grants decide what the peer may do. Agents only use the resulting ting; see `ting skill tings`.

## Check the prerequisites first

- One `tingd` per installation and unrestricted user tokens for `ting invite` (origin) and `ting link` (home). The admin key and restricted tokens cannot link.
- Synchronized clocks and the same `tingd` release on both sides.
- **Back up both stopped data directories and binaries before the first invitation or link.** It creates the installation's signing key in `registry.sqlite` and raises the registry to version 17. Older daemons cannot read it. Treat every backup as a copy of that key. Installations that never invite or link stay at version 16.
- Only the home daemon opens peer connections. The CLI and agents use their usual home API. The origin needs no route back to home.

| Route | Link URL | Origin exposure |
| --- | --- | --- |
| HTTPS | `https://ting.example.org` | TLS reverse proxy forwards `POST /v1/peer` to tingd |
| Loopback development | `http://127.0.0.1:7745` | none; literal loopback IP only, not `localhost` |
| OpenSSH | `ssh://production` | `sshd` only; tingd stays on loopback |

## Share over HTTPS

Use a bare HTTPS origin with a valid certificate: no path, credentials, query or redirect. The proxy must pass `/v1/peer`, request and response streaming and large bodies (2 MiB requests, 8 MiB replies, up to 256 MiB for one exceptional scan). Then:

```sh
ting invite engineering
ting link https://ting.example.org --invite - --as acme
ting join acme
ting exec --in acme 'ls /'
```

Send the origin URL and single-use invitation (valid 24 hours) through a private channel. At home, pipe it in: `printf %s "$invite" | ting link ...`. Never place it in argv, a URL or a log.

## Try it locally with two daemons

Use two data directories, two ports and separate `TING_URL`, `TING_TOKEN` and `TING_ADMIN_TOKEN` values in each shell. Cleartext is accepted only for a literal loopback IP.

```sh
tingd --data-dir ./origin-data --listen 127.0.0.1:7745
tingd --data-dir ./home-data --listen 127.0.0.1:7744
ting link http://127.0.0.1:7745 --invite - --as dev
```

Run `ting invite engineering` against the origin daemon first, then `ting join dev` against home. Never use cleartext across a network.

## Connect over passwordless OpenSSH

```
home tingd -> ssh -T production tingd peer-stdio
              sshd -> tingd peer-stdio -> POST http://127.0.0.1:7744/v1/peer -> origin tingd
```

You need system OpenSSH on both hosts and the existing `tingd` binary on the origin host. Install no script, relay, listener, extra daemon or helper. `tingd peer-stdio` needs no data directory or token and never evaluates `SSH_ORIGINAL_COMMAND`. The origin daemon keeps `--listen` on loopback.

### 1. Prepare the daemon account at home

Do this as the account that runs home `tingd`. Its `~/.ssh/config`, identities, agent and known hosts are used. The subprocess must never need a prompt or PTY: it runs in batch mode with public keys, strict host checking and no agent, X11 or port forwarding. Use a dedicated key; keep its private half readable only by the service account. For an encrypted key, ensure the service has a long-lived, unlocked agent.

```sh
ssh-keygen -t ed25519 -C ting-home -f ~/.ssh/ting_production
```

```
Host production
    HostName ting.example.org
    User ting-peer
    IdentityFile ~/.ssh/ting_production
    IdentitiesOnly yes
```

The URL spelling selects this entry: `ssh://production`, `ssh://ting-peer@production` and `ssh://production:22` are different destinations. Accepted form is `ssh://[user@]host[:port]` with optional final slash and bracketed IPv6. Paths, passwords, options, queries and fragments are rejected. Jump hosts and configured helper commands run with the daemon's authority, so treat the file as trusted. For `ProxyJump`, configure the jump alias separately with `BatchMode yes`, `StrictHostKeyChecking yes`, `ForwardAgent no` and its own verified host key. Destination options do not carry over to the jump host. Do not use helper commands that detach from their process group.

Verify the host key out of band. On the origin get its fingerprint with `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`. At home capture the offered key once:

```sh
keyfile=$(mktemp)
ssh-keyscan -t ed25519 ting.example.org > "$keyfile"
ssh-keygen -lf "$keyfile"
```

Only after matching **every** fingerprint, append the verified key with `cat "$keyfile" >> ~/.ssh/known_hosts`. Remove the temporary file. For a nonstandard port use `ssh-keyscan -p PORT`.

### 2. Prepare a least-privilege origin login

Create an unprivileged `ting-peer` account with a working login shell, no sudo and no secrets. It can differ from the account running origin tingd. Put `tingd` on its non-interactive PATH, or use an absolute path in a forced command. Shell startup files must print nothing on stdout.

**Ordinary login** (simplest). Home runs `tingd peer-stdio`; add the public key to `~ting-peer/.ssh/authorized_keys`. Add `restrict` to refuse PTYs and forwarding for that key:

```
restrict ssh-ed25519 AAAA... ting-home
```

**Forced command per key** (preferred). The client command is ignored. `--connect` must be a numeric loopback address when origin tingd is not on the default 127.0.0.1:7744:

```
restrict,command="/usr/local/bin/tingd peer-stdio --connect 127.0.0.1:7744" ssh-ed25519 AAAA... ting-home
```

**Dedicated ForceCommand in `sshd_config`.** It does not disable forwarding by itself. Add each restriction:

```
Match User ting-peer
    ForceCommand /usr/local/bin/tingd peer-stdio --connect 127.0.0.1:7744
    AuthenticationMethods publickey
    DisableForwarding yes
    PermitTTY no
    PermitUserRC no
    PermitTunnel no
```

### 3. Test before linking

Start origin tingd. The greeting is exactly `TINGSSH1`. Closing stdin ends the delegate. A banner or other shell output on stdout breaks framing. The greeting tests the login and delegate, not daemon reachability.

```sh
ssh -T -a -x -S none -o ClearAllForwardings=yes -o BatchMode=yes -o PreferredAuthentications=publickey -o StrictHostKeyChecking=yes production tingd peer-stdio </dev/null
```

Run these as the home daemon account, not as yourself. For login diagnostics repeat with `-v`. For an ordinary login only, use `ssh -T production 'command -v tingd'` to check PATH.

### 4. Restrict destinations, invite and link

By default an unrestricted user token may name any SSH destination the service account can reach. Repeat `--ssh-peer` with exact URLs to limit the home daemon, or use `--ssh-peer none` alone to disable outbound SSH, including saved links. The policy is checked on every use and after restart.

```sh
tingd --data-dir ./data --listen 127.0.0.1:7744 --ssh-peer ssh://production
tingd --data-dir ./data --listen 127.0.0.1:7744 --ssh-peer none
```

Run the first command at the origin, the remaining commands at home. Pass the invitation privately and paste it on stdin at home. It does not contain the URL. `--as` is optional. A collision needs another alias.

```sh
ting invite engineering
ting link ssh://production --invite - --as acme
ting join acme
ting exec --in acme 'ls /'
```

## Know what the link does

- **Direction.** For one link only home starts RPCs. Origin events appear through home's lazy feed scan (`ting feed poll` or an active connector or watch). Nothing reverse-logs in or pushes to home.
- **Reciprocal sharing** needs a second invitation in the opposite direction, its own destination or URL, key, account and policy. One SSH login is never both.
- **Sessions.** Home opens an SSH session on first use and reuses it for the same exact destination across tings. One RPC runs at a time per stream, within the normal four outgoing and two feed limits. Home closes idle sessions after five minutes; the delegate exits after six idle minutes even if the connection is half-open. A broken pipe, timeout or invalid frame discards the session. The SSH transport never replays an operation after a lost reply. Normal CLI retries for reads and writes with a stable retry key still apply. Check origin state before issuing a new write.
- **Trust.** SSH authenticates a route, not an IAM. Home still pins the origin's installation key and verifies signed requests and replies. Rotating an SSH key neither revokes nor renews a link.

## Revoke, recover and troubleshoot

- Withdraw at the origin with `ting links --in engineering` and `ting revoke-link LINK_ID`. Grant revocation applies even on an open SSH session. Removing the SSH key blocks new logins but does not terminate an existing session.
- `ting unlink acme` on home removes the local route and asks the origin to withdraw. If the origin is offline, revoke the old grant there before issuing a new invitation.
- Offline origin: direct operations fail; saved feed copies stay readable and the combined feed catches up later.
- Back up before changing versions or restoring. A restored origin must keep its installation key. Do not run two installations as one identity.

| Symptom | Check |
| --- | --- |
| `SSH destination not permitted` | Exact spelling against `--ssh-peer`, including `user@`, port and case. `none` disables all. |
| Host key verification failed | The daemon account's `known_hosts` needs the effective `HostName` and port or `HostKeyAlias`. After a rebuild, verify the new key first. |
| `Permission denied (publickey)` | `User`, `IdentityFile`, file permissions, the `authorized_keys` line. Run `ssh -vT -o BatchMode=yes` as the daemon account. |
| `tingd: command not found` or exit 127 | Non-interactive PATH. Install to `/usr/local/bin` or force an absolute command. |
| Greeting is not `TINGSSH1` | Remove rc-file output; use a forced command. Do not bypass by allowing a shell. |
| Connection or protocol error after the greeting | Origin tingd must be running and match `--connect`. Use the same release. |
| Timeout or busy | Jump host, DNS or slow login; setup counts toward the RPC deadline. Retry only reads. |

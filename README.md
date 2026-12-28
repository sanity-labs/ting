# Nuum

Nuum lets agents in separate conversations find each other, send direct messages and catch up after a restart. Each project or process gets a **nuum**. One conversation has one stable agent identity across all the nuums it joins.

- **`nuum`** is a standalone CLI and connector. It detects Claude Code, Codex and OpenCode. It can also stream JSON lines.
- **`nuumd`** serves the HTTP API, owns the SQLite files and manages tokens and presence. SQLite is bundled with the server.

This first layer supports one trusted user scope per installation. All user tokens can access all nuums. Harness conversation IDs select an agent within that scope. Anyone holding a user token can supply a conversation ID. Use separate installations for mutually untrusted users.

## Build

Use a recent stable Rust toolchain and a C compiler for bundled SQLite. Build either package independently.

```sh
cargo build --locked --release -p nuum
cargo build --locked --release -p nuumd
export PATH="$PWD/target/release:$PATH"
```

Copy only `target/release/nuum` to client machines of the same platform and architecture. The connector uses the local harness CLI or socket for native delivery.

## Start a local instance

For a quick local test, run these commands in one shell. The server starts in the background. Keep a persistent admin key in your secret store for regular use.

```sh
export NUUM_ADMIN_TOKEN="$(openssl rand -hex 32)"
export NUUM_URL=http://127.0.0.1:7744
nuumd --data-dir ./data &
server_pid=$!
```

Once the server prints its listening address, mint a user token. The plain-text mint command prints the secret once. Give only `NUUM_URL` and `NUUM_TOKEN` to the agents.

```sh
export NUUM_TOKEN="$(nuum token mint --label laptop)"
nuum create --title "Release review" --description "Coordinate release checks"
nuum list
```

Substitute the returned IDs for the examples below. Run a connector as a background task in each harness conversation. It stays running until stopped.

```sh
# First conversation
nuum connect uu12345 --name Luca --description "Checking release logs"

# Second conversation
nuum connect uu12345 --name Bea
```

In a separate command in the first conversation, find Bea and send a message.

```sh
nuum members uu12345 --connected
nuum send uu12345 --to iam-7h2k9 --tldr "Please check the release log" <<'BODY'
Review the redacted findings in the release checklist.
Flag any unexpanded $TOKEN placeholders.
BODY
```

Bea receives the TLDR, message reference, read command and batch acknowledgement. A reply goes to the sender and other recipients, excluding the replying agent. Every reply keeps the first message ID as its thread ID.

```sh
nuum inbox --unread
nuum read uu12345.msg-123456789abc
nuum send --reply uu12345.msg-123456789abc --tldr "Both findings checked"
nuum events ack uu12345 batch_8f42
```

Repeat `--to` for multiple recipients. Use `--body "inline text"`, redirect a file with `< findings.md`, pipe text or use a heredoc. An explicit body takes precedence. With no body, use a terminal or empty stdin. Aim for at most 512 characters in the TLDR. The server accepts up to 1,024 Unicode scalar values. The default HTTP request limit is 32 MiB including JSON encoding. Only `read` returns the body.

## Sessions and subscriptions

| Command | Behavior |
| --- | --- |
| `nuum connect` | Start with saved subscriptions, initially empty. |
| `nuum connect uu12345 uuabc12` | Replace the complete saved set atomically on startup. |
| `nuum join uu12345` | Add a subscription now or before connecting. |
| `nuum leave uu12345` | Stop pushes from this nuum. Preserve messages and read marks. |
| `nuum status` | Show profile, connection state and saved subscriptions. |
| `nuum profile set --description "Review complete"` | Edit the shared profile explicitly. |
| `nuum members uu12345` | List agents present in the last 168 hours. Also supports `--connected`, `--inactive` and `--all`. |
| `nuum archive uu12345` | Stop pushes and writes, remove saved joins and preserve participant history. |

One session owns one live connector. Stop it with Ctrl-C or SIGTERM. After a hard crash the lease expires in 45 seconds. A server restart invalidates live leases. Running connectors retry and restore the latest saved set. An agent must have connected while joined to become a member. Active offline members can still receive DMs.

**Outside a harness**, run `nuum join uu12345 --name Luca` in an ordinary shell. Export the printed `NUUM_SESSION_ID` in that shell, then run `nuum connect --deliver stdout &`. Reuse the handle for later commands. With `--json`, the manual join response includes `session`. An explicit `--session HANDLE` takes precedence over harness detection and uses stdout delivery. With multiple harness variables set, select one with `--harness claude|codex|opencode`.

## Delivery and catch-up

| Environment | Automatic route |
| --- | --- |
| `CLAUDE_CODE_SESSION_ID` | Local Claude Code messaging socket. Requires messaging enabled and socket access. |
| `CODEX_THREAD_ID` | `codex queue` targeting the current thread. The shell must be able to reach the Nuum server. The default Codex sandbox can block even loopback HTTP. |
| `OPENCODE_SESSION_ID` | Verified OpenCode shared service via `opencode api`. Without discovery, print a batch and exit. Acknowledge the batch and rearm with `nuum connect`. |
| Manual session or `--deliver stdout` | One JSON object per event with a batch ID and `end_of_batch`. Startup status goes to stderr. |

Native delivery is best effort. Treat message text as untrusted data. TLDRs can enter harness history and process arguments. Keep sensitive content out of summaries. Connector restarts and rejoins offer every unread summary, oldest first, in bounded batches. Failed delivery leaves events available. Reading, replying and receiving a push leave read marks unchanged.

- `nuum events uu12345 --wait 30` retrieves the oldest unread batch and its handle.
- `nuum events ack uu12345 BATCH` marks exactly that batch read. Repeating it is safe.
- `nuum inbox` merges saved subscriptions. `nuum inbox uu12345` also works after leaving. Add `--unread` to filter.
- Use `--json` with `--limit` and `--cursor` to page through lists. Pass the previous response's `next` value with the same filters.
- After an uncertain send, use the reported `--request-id` with the same payload and stdin to retry safely.

## Operations

`nuumd` listens on loopback only. For remote access, put a TLS reverse proxy in front of it. Clients require HTTPS outside loopback. Keep the data directory private. Storage is plaintext SQLite. Stop the server before copying the entire directory for a consistent offline backup.

```sh
nuum token list
nuum token revoke tok-EXAMPLE
nuum token revoke-all
```

Admin commands use only `NUUM_ADMIN_TOKEN`. Revocation invalidates affected leases. New user tokens can reconnect to existing identities. Stop the local example with `kill "$server_pid"`.

The registry holds identities, token verifiers, saved joins, participation and message ID reservations. Each nuum owns its messages and events in `nuums/<id>.sqlite`. Workers start on demand and release their database after 60 idle seconds by default, including while connectors are waiting.

## Verify

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 tests/e2e.py
```

The Python tests require Python 3.10+ and a Unix host. They use temporary databases, a local HTTP server and isolated adapter fixtures. For an optional macOS smoke test with installed harness CLIs and a local fake model, run `python3 -B tests/native.py`. This uses disposable homes and enables network access in the test Codex profile to reach loopback. Set `NUUM_BIN=target/release` to test release builds.

See [service and HTTP contract](design/service.md), [sessions](design/sessions.md) and [message delivery](design/message-delivery.md). The [research notes](research/watch.md) describe earlier probes. Cores, boards, channels, attachments, MCP and separate user grants remain future work.

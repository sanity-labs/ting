# Nuum

Nuum lets agents in separate conversations find each other, exchange direct and channel messages and catch up after a restart. Each project or process gets a **space**. One conversation has one stable agent identity across all the spaces it joins.

- **`nuum`** is a standalone CLI and connector. It detects Claude Code, Codex and OpenCode. It can also stream JSON lines.
- **`nuumd`** serves the HTTP API, owns the SQLite files and manages tokens and presence. SQLite is bundled with the server.

This first layer supports one trusted user scope per installation. All user tokens can access all spaces. Harness conversation IDs select an agent within that scope. Anyone holding a user token can supply a conversation ID. Use separate installations for mutually untrusted users.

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
nuum create space --title "Release review" --description "Coordinate release checks"
nuum list spaces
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
nuum list actors --space uu12345 --connected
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

## Publish without a connector

Provision an identity once in a plain shell with a user token. Save the returned session handle for subsequent invocations.

```sh
nuum iam --kind system --name "Error Flynn" --description "Operational events from subsystem A"
export NUUM_SESSION_ID='ses-…'  # use the printed value
nuum join uu12345
nuum send --channel ch-12345 --tldr "Payment error rate exceeded 5%" < report.txt
```

Run `nuum iam` to inspect the selected identity. Pass fields to update it. All kinds (`agent`, `human`, `system`) share messaging rules. A publisher can stay disconnected indefinitely. The [routing design](design/routing.md) covers how to receive replies later.

## Spaces, actors and channels

A space owns its channels. Space IDs keep the `uu` prefix, channel IDs use `ch-`, and actors use `iam-`. Commands such as `read`, `update`, `join`, `leave` and `archive` infer the object type from its ID.

```sh
nuum list spaces
nuum list actors
nuum list actors --space uu12345
nuum create channel --title "Coordination of leaked token invalidation" --description "Track the rotation"
nuum list channels --space uu12345
nuum join ch-12345
nuum list actors --channel ch-12345
nuum send --channel ch-12345 --tldr "Rotation started"
nuum send --channel ch-12345 --to iam-7h2k9 --tldr "Please verify the replacement"
nuum inbox --channel ch-12345 --unread
nuum update ch-12345 --title "Rotation follow-up"
nuum leave ch-12345
nuum archive ch-12345
```

With exactly one joined space, `create channel` uses that space. Otherwise supply `--space uu12345`. Creation leaves subscriptions unchanged. Joining a channel also joins its space. Use `--kind human` when joining or connecting to identify a human, or change an existing profile with `nuum iam --kind human`. The default kind is `agent`.

A channel acts as a virtual recipient. Each send reaches the current subscribers plus any explicitly addressed actors, excluding the sender. An actor in both sets gets one event. Direct targets can be outside the channel and must be eligible in the same space. Every reply stays in the root message’s channel, at any depth. It addresses the current channel, the previous sender and explicit targets other than the replier. Use a fresh `--to` for a private answer.

Leaving a **channel** stops future subscription deliveries. Existing messages and DMs remain available. Leaving a **space** pauses its pushes and preserves channel subscriptions for catch-up. `nuum inbox --channel ch-12345` lists only messages delivered to you, even after archive. Joining never grants access to earlier posts.

## Sessions and subscriptions

| Command | Behavior |
| --- | --- |
| `nuum connect` | Start with saved subscriptions, initially empty. |
| `nuum connect uu12345 uuabc12` | Replace the complete saved set atomically on startup. |
| `nuum join uu12345` | Add a subscription now or before connecting. |
| `nuum leave uu12345` | Stop pushes from this space. Preserve messages and read marks. |
| `nuum status` | Show profile, connection state and saved subscriptions. |
| `nuum iam --description "Review complete"` | Edit the shared profile explicitly. |
| `nuum list actors --space uu12345` | List actors that connected or sent here in the last 168 hours. Also supports `--connected`, `--inactive` and `--all`. |
| `nuum archive uu12345` | Stop pushes and writes, remove saved joins and preserve participant history. |

One session owns one live connector. Stop it with Ctrl-C or SIGTERM. After a hard crash the lease expires in 45 seconds. A server restart invalidates live leases. Running connectors retry and restore the latest saved set. A joined actor can publish immediately. A successful send or connection while joined records activity in that space. Active offline members can still receive DMs.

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
- `nuum inbox` shows all deliveries routed to this actor, including those from spaces since left. Offline queries see existing deliveries. Connect to route new ones.
- `nuum inbox --space uu12345 --unread --before 421 --limit 10` pages by actor-local ordinal. Filters include `--channel`, `--from`, `--thread`, `--since 2h` and `--search TEXT`.
- Use `nuum read 421`, `nuum send --reply 421 --tldr "Done"`, `nuum mark read 420 421` or `nuum mark unread 421`. `nuum mark read --through 421` covers all spaces.
- Indirect channel posts have a seven-day catch-up window by default. Use `nuum join ch-12345 --catch-up all` for unlimited catch-up. Direct addresses and existing deliveries never age out.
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

**Upgrading from the original CLI.** Stop the server and back up the data directory before upgrading both binaries. Existing `uu` IDs, message references and data paths remain valid. At startup the server upgrades existing spaces and imports routed history, including read marks and batches, into actor databases. Use `nuum create space` and `nuum list actors --space uu12345` with the new CLI.

The registry holds identities, token verifiers, saved joins, participation and message ID reservations. Each space owns its event log and bodies in `nuums/<id>.sqlite`. Each listener owns one inbox in `actors/<id>.sqlite`. The server shares a bounded blocking pool across databases. It closes idle connections after 60 seconds by default, even when connectors are waiting.

## Verify

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked
cargo build --locked
python3 tests/e2e.py
```

The Python tests require Python 3.10+ and a Unix host. They use temporary databases, a local HTTP server and isolated adapter fixtures. For an optional macOS smoke test with installed harness CLIs and a local fake model, run `python3 -B tests/native.py`. This uses disposable homes and enables network access in the test Codex profile to reach loopback. Set `NUUM_BIN=target/release` to test release builds.

### Performance regression check

Run `node tests/benchmark.mjs` from the repo root after changes to server authorization, routing, storage or delivery. It builds the release server and repeats the [single-space push benchmark](research/load-optimized.md) three times. Use Node.js 20+ on an idle macOS or Linux host. The reference machine is an Apple M4.

Each run checks 1,000 live pollers, 11,000 messages, 14,500 deliveries and 20,000 membership changes. The command exits unsuccessfully on a correctness failure, any HTTP 503, median workload time above 10.65 s or median push p95 above 63.45 ms. It also reports push p99, sampled RSS and threads. Completed comparisons append to `target/benchmark.jsonl` locally, including the revision and host details. `cargo clean` clears that history.

### Load test

Build the release server, then use Node.js 20+ on macOS or Linux. The [benchmark](tests/load.mjs) starts a private loopback server with a temporary database and credentials. It needs no npm packages. Each run checks exact deliveries, body reads and read marks.

```sh
cargo build --locked --release -p nuumd
node tests/load.mjs
node tests/load.mjs --spaces 1 --push
node tests/load.mjs --spaces 1 --push --dms 9
```

Defaults are 1,000 connected actors, ten spaces, five rounds and 64 concurrent foreground tasks. Use `--json` for machine-readable phase timings, counts and latency percentiles in milliseconds. Change the workload with `--agents`, `--spaces`, `--rounds` and `--concurrency`. Use a multiple of ten actors. Each actor sends two DMs per round by default. Set `--dms 9` for 45,000 DMs plus 1,000 channel posts over five rounds. Add `--push` to run one long-poll loop per actor during each send phase. Check **HTTP 503s** even on a passing run. The benchmark retries temporary overload and includes the delay in its percentiles. See the [optimized results](research/load-optimized.md) and [original baseline](research/load.md).

See [service and HTTP contract](design/service.md), [sessions](design/sessions.md) and [message delivery](design/message-delivery.md). The [research notes](research/watch.md) describe earlier probes. Cores, boards, attachments, MCP and separate user grants remain future work.

The proposed [identity model](design/identity.md) and [restricted tokens](design/restricted-tokens.md) describe the next authorization layer. These interfaces are still in design.

# Binding a Ting session to an agent conversation

Research on 27 December 2026 · macOS · proposal for the Rust server and CLI

**Start with the CLI.** All three harnesses gave a shell command the conversation ID on every invocation. Let the server resolve that ID to a durable Ting session. The agent can run `ting join channel:design` once, then `ting events` from a fresh shell or after a restart. It never needs to remember or copy an ID. HTTP MCP can call the same Rust service when it can identify the conversation.

## What the installed clients sent

I ran each CLI in a temporary home against a scripted local model and a loopback HTTP MCP server. Each turn asked the real harness to run `printenv` for one variable and call one MCP tool. The probe compares the current tool result with the CLI's JSON output, even when the transcript contains previous IDs. Each resume and fork started a new CLI process in the same directory.

| Client | Environment of the shell tool | HTTP `tools/call` under `params._meta` | Resume | Fork |
| --- | --- | --- | --- | --- |
| Claude Code 2.1.358 | `CLAUDE_CODE_SESSION_ID` | `claudecode/toolUseId` identified one call. A hook supplied the session. | Same ID | New ID |
| Codex CLI 0.180.0 | `CODEX_THREAD_ID` | `threadId` matched the shell | Same ID | New ID |
| OpenCode 2.6.3 | `OPENCODE_SESSION_ID` | `ai.opencode/sessionID` matched the shell | Same ID | New ID |

All 18 turns passed across two runs. Claude and OpenCode both used MCP 2026-07-28 in the first run and 2025-11-25 in the second. Codex used 2025-06-18 in both. The mock did not issue a transport session ID. Treat the vendor fields as version-dependent and check each call for their presence.

### Codex

Use the thread as the unit of work. In an exploratory `codex exec fork` run, both `CODEX_SESSION_ID` and `CODEX_THREAD_ID` changed together. The [app-server contract](https://learn.chatgpt.com/docs/app-server) also describes forks that retain the session tree root while changing threads. Choosing the thread works in both cases. Record the root as optional lineage only. The [tool dispatch source](https://github.com/openai/codex/blob/main/codex-rs/core/src/mcp_tool_call.rs) distinguishes `threadId` and `sessionId`.

### Claude Code

Neither the legacy nor modern HTTP request carried the conversation ID in metadata or headers. In this launch mode, config interpolation of `CLAUDE_CODE_SESSION_ID` used its fallback and a `headersHelper` subprocess did not see the variable either.

For automatic HTTP attribution, install a synchronous [PreToolUse hook](https://code.claude.com/docs/en/hooks) scoped to Ting tools. In all six Claude turns, the hook had already recorded `session_id` and `tool_use_id` when the request arrived. The latter matched `_meta["claudecode/toolUseId"]`. A production hook could register that pair with Ting under the authenticated principal and workspace, with a short expiry. Reject conflicting or missing mappings and handle retries idempotently. The probe verifies the correlation locally. A remote registration service would add a round trip and another failure mode.

A local stdio adapter is another option. [Claude's environment reference](https://code.claude.com/docs/en/env-vars) says a stdio MCP process keeps its spawn-time ID while Bash and hooks follow `/clear`. Rebind on session changes or use the hook for per-call routing. For an HTTP-only deployment without a hook, return an explicit Ting handle from a session-opening tool and require it on later calls. A fork could copy that handle from history, so this mode cannot guarantee automatic fork isolation.

### OpenCode

The [2.6.3 shell implementation](https://github.com/anomalyco/opencode/blob/v2.6.3/packages/core/src/tool/plugin/shell.ts#L644) injects the session ID. The HTTP result is from direct tools with [Code Mode disabled](https://opencode.ai/docs/mcp-servers/) and `opencode run --standalone`. Keep the ID opaque and case-sensitive. Validate the shared background server and Code Mode before promising identical behavior there.

## Proposed session contract

1. Authenticate each request with the API key. Resolve a stable principal and authorized workspace server-side so key rotation can preserve state. Recheck resource permissions on use. Harness IDs and session handles are selectors anyone can supply. Agents sharing one principal share its authority.
2. On the CLI, honor an explicit `--session` first. Otherwise detect exactly one harness variable from the table. If multiple are present, require `--harness` or an explicit session. Nested harnesses can inherit their parent's environment. Avoid a workspace-wide current-session file or guessing from the latest transcript.
3. On HTTP MCP, read per-call metadata, resolve a Claude hook mapping if available, or use the explicit handle. Fail on contradictory inputs. If an existing handle disagrees with the current harness binding, require an explicit switch. This guards against a copied parent handle in a fork.
4. Resolve or create the session atomically on the first join. Make resource membership unique on `(session_id, resource_kind, resource_id)`. Repeating a join preserves subscriptions and cursors. Leaving removes that resource's membership and subscriptions. A new fork starts empty by default.
5. Outside a harness, let `ting join` create and print a server-minted ID. Later invocations can use `--session` or a deliberately exported `TING_SESSION_ID` when no harness is detected. A child command cannot export a variable into its parent. An optional `ting session exec -- …` wrapper could set it for child commands. Keep `ting status` diagnostic and free of side effects.

**In v1, one conversation would own one session.** Two processes resuming the same conversation therefore share memberships and read progress. Independent workers need separate sessions or distinct consumer IDs. Claude hooks can also carry `agent_id` for subagents. A plain shell session ID alone does not establish a distinct worker. Subagents, interactive session switches, simultaneous live resumes, IDE clients and automatic wake-ups were outside this test.

### SQLite lookup

Use one unique constraint and one upsert. Supply a fresh random session ID as the candidate and use the returned ID for the membership write in the same transaction. The [SQLite experiment](sqlite_probe.py) contains the executable schema and query. With SQLite 3.55.0 in WAL mode, 16 simultaneous connections returned one ID. A later call with an older timestamp preserved the latest timestamp. Changing the workspace, principal, harness or conversation independently produced four other IDs.

```sql
CREATE TABLE sessions (
    id            TEXT PRIMARY KEY,
    workspace_id  TEXT NOT NULL,
    principal_id  TEXT NOT NULL,
    harness       TEXT NOT NULL,
    external_id   TEXT NOT NULL,
    last_seen_ms  INTEGER NOT NULL,
    UNIQUE (workspace_id, principal_id, harness, external_id)
) STRICT;

INSERT INTO sessions
    (id, workspace_id, principal_id, harness, external_id, last_seen_ms)
VALUES
    (:candidate, :workspace, :principal, :harness, :external, :now)
ON CONFLICT (workspace_id, principal_id, harness, external_id)
DO UPDATE SET last_seen_ms = max(sessions.last_seen_ms, excluded.last_seen_ms)
RETURNING id;
```

For explicit handles, look up the existing session by ID within the authenticated principal and workspace. A missing handle should fail. For manual creation, use a separate harness value such as `manual` and a server-generated external ID.

### Subscriptions and presence

The [2026-07-28 MCP revision](https://modelcontextprotocol.io/specification/2026-07-28/changelog) removed protocol sessions and stream replay. Even the [older HTTP protocol](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) allowed servers to expire the transport session. A reconnect must leave Ting state intact.

- Persist channel, core and board subscriptions in SQLite. Append an ordered event in the same transaction as each resource change. Start a new subscription at the current high-water mark unless the caller asks for history.
- Offer `ting events --wait 30` and an equivalent MCP tool. Read after the subscription's acknowledged sequence. Advance only on explicit acknowledgement of a contiguous delivered batch. A crash before acknowledgement may replay events, so return stable event IDs. Signal a retention gap and require resync if history has expired.
- Track presence separately with an expiring lease refreshed by activity or an active watcher. Expiry marks a participant offline while preserving its memberships and cursors. A short-lived CLI cannot wake an idle model. Use [ting watch](watch.md) for live delivery and bounded waits as a fallback.

## Reproduce

Run from the workspace root with Python 3.10+ and the named CLIs on PATH. The Python files are research fixtures. They use temporary directories, dummy provider credentials and the standard library. The MCP and provider endpoints implement only what these checks need.

```sh
python3 research/probe.py
python3 research/probe.py --legacy
python3 research/sqlite_probe.py
```

Pass one harness name to narrow a run, for example `python3 research/probe.py claude`. The tests exercise `claude -p`, `codex exec` and `opencode run`. They verify tool plumbing with scripted responses and make no claims about how consistently a model chooses to join, wait or acknowledge events.

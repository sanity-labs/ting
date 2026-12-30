# Plugin-free delivery with `ting watch`

28 December 2026 · Proposed behavior · [Session identity](sessions.md)

**Default to `--deliver auto`.** The agent launches `ting watch` as a background command from its own session. The command discovers the current conversation, follows its Ting subscriptions and sends a short wake-up notice when there is work. The Ting server needs no access to a harness socket, password or filesystem. This assumes the Ting CLI and its own credentials are available.

Auto handles routing once launched. A watcher cannot start itself after the harness exits. For automatic startup on every session, a launcher, hook or plugin is still useful. An ordinary foreground shell invocation can block the current turn. Have the harness use its background command facility.

## Verified routes

I ran the installed macOS clients with a local scripted model and temporary homes. In each case a genuine shell tool launched the test watcher. After the turn had returned a final answer, I supplied a fresh marker to the watcher and checked that a later model request contained it. None of the following tests loaded a Ting plugin or hook. This checks the harness path, not a production Ting binary.

| Client | What the command used | Observed |
| --- | --- | --- |
| Claude Code 2.1.358, interactive Bash background task | `CLAUDE_CODE_SESSION_ID` and the inherited inbox socket and token | New model request while watcher was running |
| Codex 0.180.0, interactive terminal | `CODEX_THREAD_ID` and plain `codex queue` | New model request while watcher was running, with a delay of several seconds |
| OpenCode 2.6.3, shared service | `OPENCODE_SESSION_ID` and automatic service discovery | Two synthetic notices woke the model. A retry did not duplicate the message. |
| OpenCode 2.6.3, `run --server` | `OPENCODE_SESSION_ID`, inherited test password and a **supplied** loopback port | GET and POST returned 200 and a new model request arrived while watcher was running |
| OpenCode 2.6.3, `run --standalone` | Background shell printed a notice and exited | The completion result woke the model. Rearm the watch after reading events. |

### Claude Code

Use the [local inbox](https://code.claude.com/docs/en/cross-session-messaging#the-sessions-inbox-socket) from the background command. Connect to `CLAUDE_CODE_MESSAGING_SOCKET` when a notification is ready. Send the authentication line using `CLAUDE_CODE_MESSAGING_TOKEN`, then a newline-delimited JSON message. Keep both variables local. The successful test used the following message shape.

```json
{"type":"user","message":{"role":"user","content":"Ting has updates. Run ting events."}}
```

The socket and authentication line are documented. The [message format is less stable](https://github.com/anthropics/claude-code/issues/103048). Treat this as a version-tested adapter. Inbound policy, bare mode and sandbox restrictions can prevent delivery. A successful write is not proof that Claude received the message. Do not send arbitrary channel text as a user message. The socket test did not exercise interactive session changes. Stop on loss of the original binding and use content-free notices.

### Codex

Use [`codex queue`](https://learn.chatgpt.com/docs/developer-commands) with the thread ID as an argument. The default should target an existing session without requesting unattended resume.

```sh
codex queue --thread "$CODEX_THREAD_ID" --message "Ting has updates. Run ting events."
```

The plain command succeeded in the interactive terminal test. A separate `--resume` run returned success with a warning that no daemon was available. The already open thread still picked up the message. Desktop, remote and headless modes can have [different app-server ownership](https://github.com/openai/codex/issues/63991). Report queued versus acknowledged separately.

### OpenCode

**Use the synthetic inbox for a persistent watcher.** I checked OpenCode 2.6.3 at commit `af61279`. Its [own event watches](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/core/src/plugin/provider/opencode-watches.ts#L166-L185) and [background shell completions](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/core/src/tool/plugin/shell.ts#L267-L300) both call the same synthetic message mechanism. The server records the input as synthetic, although the model reads its text as user input. Send a fixed notice and let the agent retrieve untrusted event details through Ting.

**Simple path for the shared service.** The [shell tool](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/core/src/tool/plugin/shell.ts#L670-L679) injects `OPENCODE_SESSION_ID`. Call [`opencode service status`](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/cli/src/commands/handlers/service/status.ts) once to check for a running service. If it reports a URL, use `opencode api GET "/api/session/$OPENCODE_SESSION_ID"` and verify the returned `data.id`. Then submit one notice per pending batch. The following example assumes a previously generated, persisted, globally unique `msg_ting_…` ID in `notice_id`. Rust should construct JSON and pass arguments directly.

```sh
opencode api POST "/api/session/$OPENCODE_SESSION_ID/synthetic" --data \
  "{\"id\":\"$notice_id\",\"text\":\"Ting has updates. Run ting events.\",\"description\":\"Ting updates\",\"delivery\":\"queue\"}"
```

The [CLI client](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/cli/src/commands/handlers/api.ts#L18-L47) handles endpoint selection and authentication. This path needs no plugin or Ting-specific OpenCode settings. Set timeouts and close the child command's stdin. Avoid calling `opencode api` when status reports stopped. Its [connection resolver](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/cli/src/services/server-connection.ts#L52-L68) can start a service, including if it disappears between checks.

**HTTP option for Rust.** For strictly read-only discovery, follow the [client's service registration contract](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/client/src/effect/service.ts#L14-L32) and [health checks](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/client/src/service-probe.ts#L38-L102). The standard release uses `${XDG_STATE_HOME:-$HOME/.local/state}/opencode/service.json`. [Other release channels](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/cli/src/services/service-config.ts#L51-L54) can use another filename. Treat the registration as private. Accept an owner-only file and a trusted loopback endpoint, disable redirects, use Basic authentication as `opencode` with the registered password, and verify `/api/info` PID and version and the target session before posting. Rediscover on restart. Keep credentials local. A separately launched `serve` without `--service` does not publish this registration.

**Delivery semantics.** The [endpoint schema](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/protocol/src/groups/session.ts#L460-L492) and [implementation](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/core/src/session/synthetic.ts#L25-L65) support several useful choices.

- Choose `queue` for ordinary updates. The default `steer` can deliver mid-task before the next model call. Use `resume: false` to leave a notice pending until the next run. Otherwise it wakes the agent unless a revert is staged.
- Reuse an ID for retries of the same batch only. [IDs start with `msg_`](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/schema/src/session-message.ts#L22-L28). A conflicting session or item kind can produce HTTP 409. Verify the returned ID, session and type. A successful response proves admission, not consumption. Keep Ting's own acknowledgement cursor.
- `description` labels the transcript. `metadata` can keep a batch reference outside model context. `text` is the model-visible part. The earlier `/prompt` experiment worked, but that endpoint records an ordinary user message.

**When discovery is unavailable.** The [interactive CLI](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/cli/src/commands/handlers/default.ts#L49-L65) normally uses a managed service. [`opencode run`](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/cli/src/commands/handlers/run.ts#L8-L15) reuses an existing one and silently falls back to a [private server](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/cli/src/services/standalone.ts#L17-L54) when none is running. This explains the previous stopped-service result. The private endpoint is passed to its parent over stdio and the [server strips its lease password](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/cli/src/server-process.ts#L86-L96) before launching tools. When no matching service can be reached, have the background watcher print one notice and exit. This wakes the originating session through shell completion. Rearm it for the next batch. A persistent background job can keep a [noninteractive run](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/cli/src/run/noninteractive.ts#L252-L269) open, so use one-shot mode for finite tasks.

OpenCode also has [authenticated `opencode:///` fetches](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/core/src/plugin/skill/opencode/api.md#L1-L9) inside Code Mode. This is a runtime feature, not a URL scheme an external Rust process can use directly.

**Verification.** Run `python3 -B research/opencode_watch_probe.py` on macOS. The fixture starts a temporary managed service on a non-default loopback port to isolate it from other sessions. It runs `opencode run` without `--server`. The real background shell discovers the service, verifies the session, sends one synthetic notice with the CLI, retries the same ID over direct HTTP and sends a second ID over HTTP. The two subsequent model requests contained one copy of each expected notice. The retry preserved the original ID and payload but its timestamp differed after [promotion into history](https://github.com/anomalyco/opencode/blob/af61279cc079a90a911258eea4d20790a4ad2ac7/packages/core/src/session/inbox.ts#L116-L153). The fixture did not exercise remote machines, Desktop or concurrent session switches.

### Selection and recovery

- Explicit mode wins. If exactly one harness is identifiable, select its route. Multiple inherited identities require an explicit choice. Without a recognized harness, use stdout for a manually selected Ting session.
- Offer `--deliver stdout` for logs or a built-in monitor. The presence of a Claude session variable alone cannot distinguish a monitor from an ordinary shell. Avoid delivering twice.
- If automatic delivery is unavailable, explain the cause on stderr and report the actual mode. Keep pending events available for `ting events`. A watcher cannot guarantee that a suspended or closed client will wake.

## Reproduce

Run `python3 -B research/auto_watch_probe.py` on macOS, or select `claude`, `codex`, `opencode` or `opencode-once`. The HTTP test starts and stops its own authenticated loopback server with a disposable password.

## Optional Claude plugin for automatic startup

Use a [plugin monitor](https://code.claude.com/docs/en/plugins/components#monitors) for interactive sessions. Claude Code launches the command automatically and turns stdout lines into task notifications. The [manifest reference](https://code.claude.com/docs/en/plugins/manifest-reference#monitors) supports starting at session startup or on first skill invocation. Defaulting to startup lets resumed sessions receive events before the agent invokes a skill. Let the watcher wait quietly until there are subscriptions.

Proposed `monitors/monitors.json` in a Ting plugin, assuming the lifecycle hooks below are also installed.

```json
[
  {
    "name": "ting",
    "command": "ting watch --harness claude --deliver stdout --notify-only",
    "description": "Ting subscription updates"
  }
]
```

The command and flags are proposed. Plugin monitors run outside Claude's sandbox with user permissions. Install a trusted executable and keep credentials out of the manifest and stdout.

### What the interactive test showed

Run `python3 -B research/claude_watch_probe.py` on macOS. This launches Claude Code in a temporary terminal with a disposable plugin, isolated configuration and a loopback model that ends every turn. It sends no production messages. The run used Claude Code 2.1.358.

1. The plugin monitor received the same `CLAUDE_CODE_SESSION_ID` and `CLAUDE_PID` as the SessionStart hook.
2. After the initial response ended, one flushed line caused a new model request while the monitor was still running. The line arrived in a task notification inside a system reminder. It was explicitly distinct from user approval.
3. After `/clear`, the hook reported a new session ID and the same process ID. The original monitor stayed alive. Its second line reached the new conversation. The two observed delays were about 0.3 seconds each in the final local run. This measures local dispatch with a stub, not model latency.

### Avoid stale deliveries

- Use [SessionStart and SessionEnd hooks](https://code.claude.com/docs/en/hooks) to publish and invalidate a private, local binding for this Claude process. Key it by a process instance, for example [CLAUDE_PID](https://code.claude.com/docs/en/env-vars) plus process start time. Store the conversation ID and a generation. A late end hook must only remove the binding it owns.
- Wait for a valid binding. On change, cancel the old subscription stream, drop buffered notices, and resolve the new session. Check the generation again before writing. The PID is for local rendezvous only.
- A line already in flight can cross the switch. For automatic wake-ups, emit only a fixed notice such as `Ting has updates. Run ting events.` Fetch details under the shell's current identity. A stale notice can cause an empty read, but cannot disclose a prior conversation's data. Do not include resource names, event text or handles in that notice.
- This rebinding design is proposed. The probe reproduces the stale watcher. It does not implement the fix or test interactive `/resume`.

### Other Claude surfaces

For ad hoc use the built-in [Monitor tool](https://code.claude.com/docs/en/tools-reference#monitor-tool) can run a command without a plugin. It defaults to five minutes, with a 30-minute ceiling and a 10-minute ceiling for single-prompt `-p` runs. An ordinary background shell command does not establish this per-line delivery contract.

Plugin monitors do not run under `claude -p`. Test unattended workers separately.

## Delivery contract

- `ting watch --deliver stdout` streams one flushed JSON object per line for log consumers. Keep diagnostic output on stderr and heartbeats off stdout. Use a separate notice mode for consumers that spend a model turn on each line.
- Coalesce bursts into one outstanding notification per session. Track which event range the notice covers. Suppress echoes from the same session by default. Apply bounded retries with backoff if the notice stays unread.
- `ting events` reads the durable pending batch. An explicit acknowledgement advances the contiguous cursor. Recheck for newer events after acknowledgment and notify again if needed. Writing stdout or receiving a queue response proves only that a delivery attempt was made.
- Resume after a disconnect from the last acknowledged cursor. Deduplicate by stable event ID. Use a renewable watcher lease to avoid duplicate wake-ups on plugin reload or concurrent attaches. A dropped watcher changes presence, leaving subscriptions intact.

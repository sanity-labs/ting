"""Test session identity using installed CLIs, a mock model and a local HTTP MCP server.

Run with Python 3.10+ on macOS or Linux. Only test fixtures live here.
No Nuum server, provider credentials or third-party Python dependencies needed.
"""

import argparse
import json
import os
import subprocess
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

J = json.dumps
SHELL_IDS = {
    "codex": "CODEX_THREAD_ID",
    "opencode": "OPENCODE_SESSION_ID",
    "claude": "CLAUDE_CODE_SESSION_ID",
}
MCP_IDS = {
    "codex": "threadId",
    "opencode": "ai.opencode/sessionID",
    "claude": "claudecode/toolUseId",
}
CLI_IDS = {"codex": "thread_id", "opencode": "sessionID", "claude": "session_id"}


class ProbeServer(ThreadingHTTPServer):
    def handle_error(self, request, client_address):
        # OpenCode sometimes closes the optional GET stream before reading 405.
        import sys

        if not isinstance(sys.exc_info()[1], (ConnectionResetError, BrokenPipeError)):
            super().handle_error(request, client_address)


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        self.send_error(405)

    def do_DELETE(self):
        self.send_error(405)

    def reply(self, body, typ="application/json", status=200):
        self.send_response(status)
        self.send_header("Content-Type", typ)
        self.send_header("Content-Length", str(len(body.encode())))
        self.end_headers()
        self.wfile.write(body.encode())

    def do_POST(self):
        obs = self.server.observation
        body = self.rfile.read(int(self.headers["Content-Length"]))
        x = json.loads(body)
        if self.path == "/mcp":
            m = x["method"]
            p = x.get("params", {})
            meta = p.get("_meta", {})
            if self.server.legacy and m == "server/discover":
                return self.reply("{}", status=400)
            if m == "tools/call":
                obs["meta"] = meta
                obs["headers"] = dict(self.headers)
                obs["revision"] = meta.get(
                    "io.modelcontextprotocol/protocolVersion", obs.get("revision")
                )
                if self.server.app == "claude":
                    # Require the hook record to already exist when the call arrives.
                    record = self.server.home / "calls.txt"
                    if record.exists():
                        obs["hook"] = record.read_text().splitlines()[-1].split()
            if "id" not in x:
                return self.reply("", status=202)
            if m == "initialize":
                obs["revision"] = p.get("protocolVersion")
            result = {
                "server/discover": {
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {}},
                },
                "initialize": {
                    "protocolVersion": p.get("protocolVersion", "2025-11-25"),
                    "serverInfo": {"name": "probe", "version": "1.0.0"},
                    "capabilities": {"tools": {}},
                },
                "tools/list": {
                    "tools": [
                        {
                            "name": "observe",
                            "description": "Read probe",
                            "inputSchema": {"type": "object", "properties": {}},
                            "annotations": {"readOnlyHint": True},
                        }
                    ]
                },
                "tools/call": {"content": [{"type": "text", "text": "ok"}]},
                "resources/list": {"resources": []},
                "prompts/list": {"prompts": []},
                "resources/templates/list": {"resourceTemplates": []},
            }.get(m, {})
            if "io.modelcontextprotocol/protocolVersion" in meta:
                result.update(
                    {
                        "resultType": "complete",
                        "_meta": {
                            "io.modelcontextprotocol/serverInfo": {
                                "name": "probe",
                                "version": "1.0.0",
                            }
                        },
                    }
                )
                if m == "server/discover" or m.endswith("/list"):
                    result.update({"ttlMs": 60000, "cacheScope": "private"})
            return self.reply(J({"jsonrpc": "2.0", "id": x["id"], "result": result}))
        if "count_tokens" in self.path:
            return self.reply('{"input_tokens":123}')
        tools = [t.get("function", t) for t in x.get("tools", [])]
        names = [t.get("name", "") for t in tools]
        # A resumed prompt includes old tool outputs. Only inspect this turn's
        # shell result, identified by the synthetic call ID from the first response.
        for msg in x.get("messages", x.get("input", [])):
            if not obs.get("shell_call"):
                break
            if (
                msg.get("call_id") == obs["shell_call"]
                and msg.get("type") == "function_call_output"
            ):
                obs["out"] = msg["output"]
            if msg.get("tool_call_id") == obs["shell_call"]:
                obs["out"] = msg["content"]
            if isinstance(msg.get("content"), list):
                for part in msg["content"]:
                    if part.get("tool_use_id") == obs["shell_call"]:
                        obs["out"] = part["content"]
        calls = []
        uid = uuid.uuid4().hex[:12]
        if tools and not obs.get("started"):
            obs["started"] = True
            cmd = "printenv " + SHELL_IDS[self.server.app]
            for n in names:
                if n in ["Bash", "shell", "bash", "exec_command", "shell_command"]:
                    obs["shell_call"] = (
                        ("toolu_" if n == "Bash" else "call_") + uid + str(len(calls))
                    )
                    calls.append(
                        (
                            n,
                            {"cmd": cmd}
                            if n == "exec_command"
                            else {"command": cmd, "description": "Check session IDs"},
                        )
                    )
                if n == "mcp__probe":
                    calls.append(("observe", {}))
                if n in ("mcp__probe__observe", "probe_observe"):
                    calls.append((n, {}))
        return self.respond(x, calls, uid)

    def respond(self, x, calls, uid):
        # Stream a minimal scripted turn in the provider format each harness uses.
        ev = []

        def emit(t, **data):
            ev.append("event: " + t + "\ndata: " + J(dict(type=t, **data)) + "\n\n")

        if "messages" in self.path:
            emit(
                "message_start",
                message={
                    "id": "msg_" + uid,
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": x["model"],
                    "stop_reason": None,
                    "stop_sequence": None,
                    "usage": {"input_tokens": 1, "output_tokens": 1},
                },
            )
            for i, (n, a) in enumerate(calls or [(None, None)]):
                block = (
                    {"type": "tool_use", "id": "toolu_" + uid + str(i), "name": n, "input": {}}
                    if n
                    else {"type": "text", "text": ""}
                )
                emit("content_block_start", index=i, content_block=block)
                emit(
                    "content_block_delta",
                    index=i,
                    delta={"type": "input_json_delta", "partial_json": J(a)}
                    if n
                    else {"type": "text_delta", "text": "done"},
                )
                emit("content_block_stop", index=i)
            emit(
                "message_delta",
                delta={"stop_reason": "tool_use" if calls else "end_turn", "stop_sequence": None},
                usage={"output_tokens": 12},
            )
            emit("message_stop")
        elif "responses" in self.path:
            emit("response.created", response={"id": "resp_" + uid})
            for i, (n, a) in enumerate(calls or [(None, None)]):
                item = (
                    {
                        "type": "function_call",
                        "name": n,
                        "call_id": "call_" + uid + str(i),
                        "arguments": J(a),
                    }
                    if n
                    else {
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "done"}],
                    }
                )
                if n == "observe":
                    item["namespace"] = "mcp__probe"
                emit("response.output_item.done", output_index=i, item=item)
            emit(
                "response.completed",
                response={
                    "id": "resp_" + uid,
                    "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15},
                },
            )
        else:

            def chunk(d, f=None):
                ev.append(
                    "data: "
                    + J(
                        {
                            "id": "chatcmpl-" + uid,
                            "object": "chat.completion.chunk",
                            "model": x["model"],
                            "created": int(time.time()),
                            "choices": [{"index": 0, "delta": d, "finish_reason": f}],
                        }
                    )
                    + "\n\n"
                )

            chunk({"role": "assistant"})
            for i, (n, a) in enumerate(calls):
                chunk(
                    {
                        "tool_calls": [
                            {
                                "index": i,
                                "id": "call_" + uid + str(i),
                                "type": "function",
                                "function": {"name": n, "arguments": J(a)},
                            }
                        ]
                    }
                )
            if not calls:
                chunk({"content": "done"})
            chunk({}, "tool_calls" if calls else "stop")
            ev.append("data: [DONE]\n\n")
        return self.reply("".join(ev), "text/event-stream")


def exercise(app, home, server, legacy):
    server.home = home
    server.app = app
    server.legacy = legacy
    url = "http://127.0.0.1:" + str(server.server_port)
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "SHELL": os.environ.get("SHELL", "/bin/sh"),
        "USER": os.environ["USER"],
        "TERM": "dumb",
        "NO_COLOR": "1",
        "CI": "1",
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_CACHE_HOME": str(home / "cache"),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_STATE_HOME": str(home / "state"),
    }

    def run(stage, args):
        obs = server.observation = {}
        r = subprocess.run(
            [app] + args,
            env=env,
            cwd=home,
            text=True,
            capture_output=True,
            check=False,
            timeout=40,
            stdin=subprocess.DEVNULL,
        )
        if r.returncode:
            raise RuntimeError(f"{app} {stage} failed {r.returncode} {r.stderr[-500:]}")
        events = [json.loads(line) for line in r.stdout.splitlines() if line.strip()]
        sid = next((d[CLI_IDS[app]] for d in events if d.get(CLI_IDS[app])), None)
        if not sid or sid not in J(obs.get("out")):
            raise RuntimeError(
                f"{app} {stage} shell ID differs from CLI or missing. Check tool execution. {str(obs.get('out'))[:240]}"
            )
        meta = obs.get("meta", {})
        caller = meta.get(MCP_IDS[app])
        if app == "claude":
            if not caller or obs.get("hook") != [sid, caller, "None", sid]:
                raise RuntimeError("PreToolUse session or tool ID mismatch")
            fields = {k.lower(): v for k, v in obs["headers"].items()}
            print("  Claude session ID in MCP metadata or headers", sid in J([meta, fields]))
            print(
                "  Header config and helper",
                fields.get("x-session-config"),
                fields.get("x-session-helper"),
            )
        elif caller != sid:
            raise RuntimeError(f"{app} {stage} missing or mismatched MCP ID")
        print(app, stage, sid, "MCP", obs.get("revision"), sorted(meta), flush=True)
        return sid

    if app == "claude":
        env.update(
            MCP_PROTOCOL_NEGOTIATION="legacy" if legacy else "auto",
            ANTHROPIC_BASE_URL=url,
            ANTHROPIC_API_KEY="dummy",
            CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
            ENABLE_TOOL_SEARCH="false",
        )
        (home / "header.py").write_text("""import json,os
print(json.dumps({'X-Session-Helper':os.getenv('CLAUDE_CODE_SESSION_ID','none')}))
""")
        (home / "hook.py").write_text("""import sys,json,os
d=json.load(sys.stdin)
with open('calls.txt','a') as f:
 print(d['session_id'],d.get('tool_use_id'),d.get('agent_id'),os.getenv('CLAUDE_CODE_SESSION_ID'),file=f)
""")
        settings = {
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "mcp__probe__observe",
                        "hooks": [{"type": "command", "command": "python3 hook.py"}],
                    }
                ]
            }
        }
        base = [
            "--settings",
            J(settings),
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            J(
                {
                    "mcpServers": {
                        "probe": {
                            "type": "http",
                            "url": url + "/mcp",
                            "headersHelper": "python3 header.py",
                            "headers": {"X-Session-Config": "${CLAUDE_CODE_SESSION_ID:-missing}"},
                        }
                    }
                }
            ),
            "--allowedTools",
            "Bash(printenv CLAUDE_CODE_SESSION_ID)",
            "mcp__probe__observe",
            "--tools",
            "Bash",
            "--output-format",
            "json",
            "-p",
        ]
        sid = run("new", base + ["check"])
        resumed = run("resume", base + ["--resume", sid, "again"])
        forked = run("fork", base + ["--resume", sid, "--fork-session", "branch"])
    elif app == "opencode":
        env.update(
            PROBE_API_KEY="dummy",
            OPENCODE_DISABLE_AUTOUPDATE="1",
            OPENCODE_DISABLE_MODELS_FETCH="1",
        )
        (home / "opencode.json").write_text(
            J(
                {
                    "providers": {
                        "probe": {
                            "name": "Probe",
                            "env": ["PROBE_API_KEY"],
                            "package": "@opencode/ai/providers/openai-compatible",
                            "settings": {"baseURL": url + "/v1"},
                            "models": {"fake": {"name": "Fake"}},
                        }
                    },
                    "mcp": {
                        "servers": {
                            "probe": {
                                "type": "remote",
                                "url": url + "/mcp",
                                "codemode": False,
                                "oauth": False,
                            }
                        }
                    },
                }
            )
        )
        base = ["run", "--standalone", "--format", "json", "-m", "probe/fake", "--title", "probe"]
        sid = run("new", base + ["check"])
        resumed = run("resume", base + ["-s", sid, "again"])
        forked = run("fork", base + ["-s", sid, "--fork", "branch"])
    elif app == "codex":
        env.update(CODEX_HOME=str(home), PROBE_API_KEY="dummy")
        (home / "config.toml").write_text(f'''model_provider="probe"
model="gpt-5.4"
[model_providers.probe]
name="probe"
env_key="PROBE_API_KEY"
base_url="{url}/v1"
wire_api="responses"
[mcp_servers.probe]
url="{url}/mcp"
[analytics]
enabled=false
''')
        base = ["exec", "--skip-git-repo-check", "--json", "--sandbox", "read-only"]
        sid = run("new", base + ["check"])
        resumed = run("resume", base + ["resume", sid, "again"])
        forked = run("fork", base + ["fork", sid, "branch"])
    if sid != resumed or sid == forked:
        raise RuntimeError(f"{app} unexpected resume or fork behavior")
    print(app, "PASS")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("apps", nargs="*", help="claude, codex or opencode. Defaults to all three.")
    parser.add_argument(
        "--legacy",
        action="store_true",
        help="Emulate a legacy MCP server and force Claude to use legacy MCP.",
    )
    args = parser.parse_args()
    for app in args.apps or SHELL_IDS:
        if app not in SHELL_IDS:
            parser.error(f"unknown harness {app}")
        with (
            tempfile.TemporaryDirectory(prefix="nuum-probe-") as root,
            ProbeServer(("127.0.0.1", 0), Fixture) as server,
        ):
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                exercise(app, Path(root).resolve(), server, args.legacy)
            finally:
                server.shutdown()


if __name__ == "__main__":
    main()

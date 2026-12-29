"""Test plugin-free wake-ups on macOS. Requires Python 3.10+ and the installed CLIs.

Runs in temporary homes with synthetic sessions and a loopback model.
OpenCode HTTP uses a test-supplied server port. The opencode-once variant
tests completion of a background job without any endpoint information.
"""

import fcntl
import http.client
import json
import os
import pty
import select
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import uuid
from pathlib import Path

from probe import Fixture, ProbeServer

# This script runs inside the harness. It only posts a freshly generated test notice to the
# synthetic session that launched it. The model never sees the marker on the command line.
CHILD = r"""
import json, os, socket, subprocess, time
from pathlib import Path
env = os.environ
def log(text):
    with open("trace","a") as f:
        print(text,file=f)
def call(args):
    p=subprocess.run(args,stdin=subprocess.DEVNULL,capture_output=True,text=True,timeout=12,check=False)
    log([args[0],p.returncode])
    return p
def run():
    names = ['CODEX_THREAD_ID','OPENCODE_SESSION_ID','CLAUDE_CODE_SESSION_ID']
    present=[key for key in names if env.get(key)]
    log(present)
    if len(present)!=1:raise RuntimeError("Ambiguous harness")
    key=present[0]
    sid=env[key]
    log(sid)
    for i in range(200):
        if Path("ready").exists():break
        time.sleep(.1)
    else:raise RuntimeError("No trigger")
    notice=Path("ready").read_text()
    if key=="CLAUDE_CODE_SESSION_ID":
        with socket.socket(socket.AF_UNIX,socket.SOCK_STREAM) as sock:
            sock.settimeout(2)
            sock.connect(env['CLAUDE_CODE_MESSAGING_SOCKET'])
            auth={"type":"auth","token":env['CLAUDE_CODE_MESSAGING_TOKEN']}
            msg={"type":"user","message":{"role":"user","content":notice}}
            sock.sendall((json.dumps(auth)+"\n"+json.dumps(msg)+"\n").encode())
            time.sleep(.3)
        log("posted to socket")
    elif key=="CODEX_THREAD_ID":
        call(["codex","queue","--thread",sid,"--message",notice])
    else:
        if Path("port").exists():
            import http.client
            log([k for k in env if k.startswith("OPENCODE")])
            conn=http.client.HTTPConnection("127.0.0.1",int(Path("port").read_text()),timeout=4)
            path='/api/session/'+sid
            import base64
            auth="Basic "+base64.b64encode(("opencode:"+env["OPENCODE_PASSWORD"]).encode()).decode()
            conn.request("GET",path,headers={"Authorization":auth})
            resp=conn.getresponse()
            raw=resp.read()
            log(["GET",resp.status])
            if resp.status!=200 or json.loads(raw)["data"]["id"]!=sid: return
            conn.request("POST",path+"/prompt",json.dumps({"text":notice,"delivery":"queue","resume":True}), {"Content-Type":"application/json","Authorization":auth})
            resp=conn.getresponse()
            log(["POST",resp.status]);resp.read()
            conn.close()
            for _ in range(200):
                if Path("stop").exists():break
                time.sleep(.1)
            return
        log("one-shot")
        print(notice,flush=True)
        return
    log("sent")
    for i in range(240):
        if Path("stop").exists():break
        time.sleep(.1)
try:run()
except Exception as exc:log(str(exc))
"""


class Model(Fixture):
    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if "count_tokens" in self.path:
            return self.reply('{"input_tokens":10}')
        tools = [t.get("function", t).get("name") for t in req.get("tools", [])]
        body = json.dumps(req.get("messages", req.get("input", [])))
        calls = []
        if tools and not self.server.started and "nuum-initial" in body:
            cmd = "python3 watch.py"
            if "Bash" in tools:
                calls = [
                    (
                        "Bash",
                        {
                            "command": cmd,
                            "description": "Test notification",
                            "run_in_background": True,
                        },
                    )
                ]
            elif "exec_command" in tools:
                calls = [("exec_command", {"cmd": cmd, "yield_time_ms": 100})]
            elif "shell" in tools or "bash" in tools:
                calls = [
                    (
                        "shell" if "shell" in tools else "bash",
                        {"command": cmd, "description": "Test notification", "background": True},
                    )
                ]
            self.server.started = bool(calls)
        elif (
            self.server.started
            and "nuum-initial" in body
            and tools
            and (
                "tool_result" in body or "function_call_output" in body or '"role": "tool"' in body
            )
        ):
            self.server.finished.set()
        if self.server.marker in body and tools and not self.server.delivered.is_set():
            self.server.delivered.set()
            print("NOTICE IN MODEL REQUEST", time.monotonic() - self.server.trigger)

        return self.respond(req, calls, uuid.uuid4().hex[:12])


def exercise(app, root, server, *, codex_config=''):
    once = app == "opencode-once"
    if once:
        app = "opencode"
    server.marker = "nuum-notice-" + uuid.uuid4().hex
    server.started = False
    server.delivered = threading.Event()
    server.finished = threading.Event()
    url = f"http://127.0.0.1:{server.server_port}"
    (root / "watch.py").write_text(CHILD)
    env = {
        "HOME": str(root),
        "PATH": os.environ["PATH"],
        "TERM": "xterm-256color",
        "SHELL": "/bin/zsh",
        "USER": os.environ["USER"],
        "PROBE_API_KEY": "dummy",
    }
    for k in ["state", "cache", "data", "config"]:
        env["XDG_" + k.upper() + "_HOME"] = str(root / k)
    if app == "claude":
        config = root / ".claude"
        config.mkdir()
        env.update(
            ANTHROPIC_API_KEY="localdummykey",
            ANTHROPIC_BASE_URL=url,
            CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1",
            DISABLE_AUTOUPDATER="1",
            CLAUDE_CONFIG_DIR=str(config),
        )
        (config / ".claude.json").write_text(
            json.dumps(
                {
                    "hasCompletedOnboarding": True,
                    "theme": "dark",
                    "customApiKeyResponses": {"approved": ["localdummykey"]},
                    "projects": {str(root): {"hasTrustDialogAccepted": True}},
                }
            )
        )
        args = [
            app,
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--allowedTools",
            "Bash(python3 watch.py)",
            "--",
            "nuum-initial",
        ]
    elif app == "opencode":
        env.update(OPENCODE_DISABLE_AUTOUPDATE="1", OPENCODE_DISABLE_MODELS_FETCH="1")
        (root / "opencode.json").write_text(
            json.dumps(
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
                    "model": "probe/fake",
                }
            )
        )
        if once:
            args = [
                app,
                "run",
                "--standalone",
                "--format",
                "json",
                "-m",
                "probe/fake",
                "--title",
                "probe",
                "nuum-initial",
            ]
        else:
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                port = sock.getsockname()[1]
            import base64

            env["OPENCODE_PASSWORD"] = uuid.uuid4().hex
            auth = (
                "Basic "
                + base64.b64encode(("opencode:" + env["OPENCODE_PASSWORD"]).encode()).decode()
            )
            (root / "port").write_text(str(port))
            svc = subprocess.Popen(
                [app, "serve", "--hostname", "127.0.0.1", "--port", str(port)],
                cwd=root,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
            server.svc = svc
            for i in range(70):
                if svc.poll() is not None:
                    raise RuntimeError("Local OpenCode server exited")
                try:
                    c = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
                    c.request("GET", "/api/info", headers={"Authorization": auth})
                    r = c.getresponse()
                    print("Info status", r.status)
                    r.read()
                    c.close()
                    break
                except OSError:
                    time.sleep(0.1)
            else:
                raise RuntimeError("OpenCode server startup timed out")
            args = [
                app,
                "run",
                "--server",
                f"http://127.0.0.1:{port}",
                "--format",
                "json",
                "-m",
                "probe/fake",
                "--title",
                "probe",
                "nuum-initial",
            ]
    else:
        env.update(CODEX_HOME=str(root))
        (root / "config.toml").write_text(f'''{codex_config}
model_provider="probe"
model="gpt-5.4"
[model_providers.probe]
name="probe"
env_key="PROBE_API_KEY"
base_url="{url}/v1"
wire_api="responses"
[analytics]
enabled=false
[projects."{root}"]
trust_level="trusted"
''')
        args = [app, "--no-alt-screen", "nuum-initial"]
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 42, 120, 0, 0))
    p = subprocess.Popen(
        args, cwd=root, env=env, stdin=slave, stdout=slave, stderr=slave, start_new_session=True
    )
    os.close(slave)
    begin = time.monotonic()
    deadline = begin + 10
    sent = False
    try:
        while time.monotonic() < deadline:
            if select.select([master], [], [], 0.05)[0]:
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    chunk = b""
                if chunk:
                    if not server.started and b'"type":"error"' in chunk:
                        print("client error")
                        break
                    if b"\x1b[6n" in chunk:
                        os.write(master, b"\x1b[1;1R")
                    if b"\x1b[c" in chunk:
                        os.write(master, b"\x1b[?1;2c")
                else:
                    time.sleep(0.05)
            if server.finished.is_set() and not sent:
                sent = time.monotonic() + 1.5
            if sent and time.monotonic() >= sent and not (root / "ready").exists():
                print("trigger", round(time.monotonic() - begin, 2))
                server.trigger = time.monotonic()
                (root / "trigger").write_text(server.marker)
                (root / "trigger").rename(root / "ready")
                deadline = time.monotonic() + 18
            if server.delivered.is_set():
                time.sleep(0.6)
                break
        print(app, "one-shot" if once else "persistent", "delivered", server.delivered.is_set())
        print(
            "child trace", (root / "trace").read_text() if (root / "trace").exists() else "absent"
        )
        if not server.delivered.is_set():
            raise RuntimeError("No notice reached a model request in the test window")
    finally:
        (root / "stop").touch()
        time.sleep(0.4)
        if p.poll() is None:
            p.terminate()
            try:
                p.wait(timeout=2)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
        os.close(master)


if __name__ == "__main__":
    for app in sys.argv[1:] or ["claude", "opencode", "opencode-once", "codex"]:
        if app not in {"claude", "opencode", "opencode-once", "codex"}:
            raise SystemExit("Unknown harness")
        with (
            tempfile.TemporaryDirectory(prefix="nuum-notify-") as tmp,
            ProbeServer(("127.0.0.1", 0), Model) as server,
        ):
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                exercise(app, Path(tmp).resolve(), server)
            finally:
                if hasattr(server, "svc"):
                    server.svc.terminate()
                    try:
                        server.svc.wait(timeout=2)
                    except subprocess.TimeoutExpired:
                        server.svc.kill()
                        server.svc.wait()
                server.shutdown()

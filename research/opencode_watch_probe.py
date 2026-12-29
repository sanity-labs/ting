"""Test OpenCode 2 shared-service discovery, two wakes and a retry, on a loopback fixture.

This code uses only a disposable service registration inside a private test home.
The real shell child receives neither a server URL nor a password from the probe.
"""

import io
import json
import os
import socket
import subprocess
import tempfile
import threading
import time
import uuid
from pathlib import Path

from auto_watch_probe import Model
from probe import ProbeServer

WATCH = r"""
import base64, http.client, json, os, stat, subprocess, time
from pathlib import Path
from urllib.parse import urlsplit

root = Path.cwd()
state = Path(os.environ["XDG_STATE_HOME"])
assert state == root / "state"
registration = state / "opencode" / "service.json"
assert stat.S_IMODE(registration.stat().st_mode)==0o600
info = json.loads(registration.read_text())
url = urlsplit(info["url"])
assert url.hostname=="127.0.0.1" and url.scheme=="http"
sid=os.environ["OPENCODE_SESSION_ID"]
assert sid.startswith("ses_")
base="/api/session/"+sid
auth=base64.b64encode(("opencode:"+info["password"]).encode()).decode()
def request(path, payload=None):
    conn=http.client.HTTPConnection(url.hostname,url.port,timeout=3)
    conn.request("GET" if payload is None else "POST",path,None if payload is None else json.dumps(payload),
        {"Authorization":"Basic "+auth,"Content-Type":"application/json"})
    res=conn.getresponse()
    assert res.status==200,res.status
    data=json.loads(res.read())
    conn.close()
    return data
def wait(name):
    for _ in range(300):
        if Path(name).exists():return
        time.sleep(.05)
    raise TimeoutError(name)
def run():
    # Read-only check first. The CLI's api command can otherwise start its own service.
    address=subprocess.check_output(["opencode","service","status"],timeout=5,stdin=subprocess.DEVNULL,text=True).strip()
    assert address.rstrip("/")==info["url"].rstrip("/")
    found=subprocess.check_output(["opencode","api","GET",base],timeout=5,stdin=subprocess.DEVNULL,text=True)
    assert json.loads(found)["data"]["id"]==sid
    health=request("/api/info")
    assert (health["pid"],health["version"])==(info["pid"],info["version"])
    assert request(base)["data"]["id"]==sid
    Path("verified").touch()
    wait("ready")
    marker=Path("ready").read_text()
    payload={"id":"msg_nuum_"+marker,"text":marker,"description":"Nuum notice","delivery":"queue","resume":True}
    # First notice uses the bundled CLI without --server, an explicit URL or credentials.
    result=subprocess.run(["opencode","api","POST",base+"/synthetic","--data",json.dumps(payload)],
        capture_output=True,timeout=8,check=True,stdin=subprocess.DEVNULL)
    first=json.loads(result.stdout)["data"]
    assert (first["sessionID"],first["type"],first["id"])==(sid,"synthetic",payload["id"])
    wait("retry")
    replay=request(base+"/synthetic",payload)["data"]
    Path("diff").write_text(str([k for k in set(first)|set(replay) if first.get(k)!=replay.get(k)]))
    assert all(first[k]==replay[k] for k in ("type","id","sessionID","payload"))
    Path("reconciled").touch()
    wait("next")
    second=Path("next").read_text()
    payload.update(id="msg_nuum_"+second,text=second)
    other=request(base+"/synthetic",payload)["data"]
    assert other["id"]==payload["id"] and other["type"]=="synthetic"
    Path("posted").touch()
    wait("stop")
try:run()
except Exception as e:
    import traceback
    Path("error").write_text(type(e).__name__+" at line "+str(traceback.extract_tb(e.__traceback__)[-1].lineno))
    raise
"""


class Observe(Model):
    def do_POST(self):
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        self.rfile = io.BytesIO(raw)
        req = json.loads(raw)
        if req.get("tools"):
            context = json.dumps(req.get("messages", []))
            if self.server.marker in context:
                self.server.welcomes.append(context.count("Nuum connected"))
                self.server.counts.append(
                    (context.count(self.server.marker), context.count(self.server.second))
                )
                if self.server.second in context:
                    self.server.again.set()
        super().do_POST()


def test(root, model, *, native=False):
    model.marker = uuid.uuid4().hex
    model.second = uuid.uuid4().hex
    model.counts = []
    model.welcomes = []
    model.started = False
    model.finished = threading.Event()
    model.delivered = threading.Event()
    model.again = threading.Event()
    env = {
        "HOME": str(root),
        "PATH": os.environ["PATH"],
        "TERM": "dumb",
        "SHELL": "/bin/zsh",
        "USER": os.environ["USER"],
        "PROBE_API_KEY": "dummy",
        "OPENCODE_DISABLE_AUTOUPDATE": "1",
        "OPENCODE_DISABLE_MODELS_FETCH": "1",
    }
    for k in ["state", "cache", "data", "config"]:
        env["XDG_" + k.upper() + "_HOME"] = str(root / k)
    (root / "watch.py").write_text(WATCH)
    provider = {
        "name": "Probe",
        "env": ["PROBE_API_KEY"],
        "package": "@opencode/ai/providers/openai-compatible",
        "settings": {"baseURL": f"http://127.0.0.1:{model.server_port}/v1"},
        "models": {"fake": {"name": "Fake"}},
    }
    (root / "opencode.json").write_text(
        json.dumps({"providers": {"probe": provider}, "model": "probe/fake"})
    )
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]

    def start(*args):
        proc = subprocess.Popen(
            ["opencode", *args],
            env=env,
            cwd=root,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        processes.append(proc)

    def wait(predicate, label):
        for _ in range(250):
            if (root / "error").exists():
                raise RuntimeError((root / "error").read_text())
            if predicate():
                return
            if any(p.poll() is not None for p in processes):
                raise RuntimeError("Process exited while waiting for " + label)
            time.sleep(0.05)
        raise TimeoutError(label)

    processes = []
    try:
        # A non-default port avoids collisions with any user's existing service.
        start("serve", "--service", "--hostname", "127.0.0.1", "--port", str(port))
        wait((root / "state/opencode/service.json").exists, "service registration")
        start("run", "--format", "json", "-m", "probe/fake", "--title", "probe", "nuum-initial")
        wait(lambda: model.finished.is_set() and (root / "verified").exists(), "shell discovery")
        if not native:
            print("Service status, CLI session lookup, registration, PID and version verified by shell child")
        time.sleep(1)
        model.trigger = time.monotonic()
        (root / "trigger").write_text(model.marker)
        (root / "trigger").rename(root / "ready")
        wait(model.delivered.is_set, "CLI notice")
        time.sleep(0.8)
        (root / "retry").touch()
        wait((root / "reconciled").exists, "duplicate acknowledgement")
        print("Retry changed fields", (root / "diff").read_text())
        time.sleep(0.8)
        (root / "trigger").write_text(model.second)
        (root / "trigger").rename(root / "next")
        wait(lambda: model.again.is_set() and (root / "posted").exists(), "HTTP notice")
        print("Marker counts per model request", model.counts)
        if native:
            # A quiet reconnect delivers orientation. The first DM remains
            # in context exactly once throughout all three model requests.
            assert model.counts == [(1, 0), (1, 0), (1, 1)]
            assert model.welcomes == [1, 2, 2], model.welcomes
            print("PASS fresh welcome and two DMs across reconnect without replay")
        else:
            assert model.counts == [(1, 0), (1, 1)]
            print("PASS two notifications via one live watcher, retry returned same inbox item")
    finally:
        (root / "stop").touch()
        time.sleep(0.35)
        for proc in reversed(processes):
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()


if __name__ == "__main__":
    with (
        tempfile.TemporaryDirectory(prefix="nuum-shared-") as tmp,
        ProbeServer(("127.0.0.1", 0), Observe) as server,
    ):
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            test(Path(tmp).resolve(), server)
        finally:
            server.shutdown()

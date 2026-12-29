"""Optional macOS smoke test. Real harness clients use isolated homes and a local fake model."""

import json
import secrets
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

from e2e import BIN, ENV, ROOT, line, stop

sys.path.insert(0, str(ROOT / "research"))
import auto_watch_probe as probe
import opencode_watch_probe as shared

# Only the connector runs under the harness identity. The other actor has an
# explicit test handle. Nothing from the user's Nuum configuration is inherited.
WATCH = r"""
from pathlib import Path
import json, os, subprocess, time
cfg = json.loads(Path("fixture.json").read_text())
os.environ.update(NUUM_URL=cfg["url"], NUUM_TOKEN=cfg["token"])

def wait(name):
    for _ in range(400):
        if Path(name).exists():
            return
        time.sleep(.05)
    raise TimeoutError(name)

def send(name):
    address = [cfg["uu"], "--to", cfg["resource"] or agent]
    if cfg["resource"] and cfg["mode"] == "claude":
        address.extend(["--to", agent])  # Immediate priority even on a resource post.
    subprocess.run(["./nuum", "--session", cfg["session"], "send", *address,
                    "--tldr", Path(name).read_text()], check=True, capture_output=True,
                   stdin=subprocess.DEVNULL, timeout=5)

def start():
    return subprocess.Popen(["./nuum","--json","connect",cfg["uu"]], stdin=subprocess.DEVNULL,
                            stderr=trace)
def finish(p):
    if p.poll() is None:
        p.terminate()
        p.wait(timeout=4)

with open("trace","w") as trace:
    p=start()
    try:
        for _ in range(100):
            output=subprocess.run(["./nuum","--json","status"],capture_output=True,timeout=3)
            if output.returncode==0 and json.loads(output.stdout)["connected"]:
                agent=json.loads(output.stdout)["actor_id"]
                break
            time.sleep(.05)
        else:
            raise RuntimeError("Connector failed")
        if cfg["resource"]:
            subprocess.run(["./nuum","feed","subscribe",cfg["resource"]], check=True, capture_output=True, timeout=5)
        Path("verified").touch()
        wait("ready")
        send("ready")
        if cfg["mode"] == "opencode-once":
            p.wait(timeout=10)
        else:
            if cfg["mode"] == "opencode":
                wait("retry")
                finish(p)
                p=start()
                time.sleep(1)
                Path("diff").write_text("resumed after successful delivery through nuum connect")
                Path("reconciled").touch()
                wait("next")
                send("next")
                Path("posted").touch()
            wait("stop")
    except Exception as e:
        Path("error").write_text(type(e).__name__)
        raise
    finally:
        finish(p)
"""


def spinor(root, mock):
    (root / "watch.py").write_text(WATCH)
    (root / "config.toml").write_text(
        f"""version = 1
builtin_roles = false
[providers.local]
protocol = "openai-chat"
adapter = "generic-openai-chat"
base_url = "http://127.0.0.1:{mock.server_port}/v1"
anonymous = true
"""
        + "".join(
            f'[roles.{role}]\nprovider = "local"\nmodel = "fake"\n'
            for role in ("epic", "frontier", "workhorse", "flash")
        )
    )
    mock.started = False
    mock.finished = threading.Event()
    mock.delivered = threading.Event()
    mock.marker = "nuum-notice-" + secrets.token_hex(16)
    owner = subprocess.Popen(
        ["spinor", "--rpc", "--local-only", "--config", "config.toml", "--data-dir", "data"],
        cwd=root,
        env=dict(ENV, HOME=str(root)),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        bufsize=0,
    )

    def rpc(i, method, **params):
        request = dict(jsonrpc="2.0", id=i, method=method, params=params)
        owner.stdin.write((json.dumps(request) + "\n").encode())
        reply = json.loads(line(owner.stdout))
        assert reply["id"] == i and "result" in reply, reply

    try:
        rpc(1, "initialize", version="2026-11-01", client=dict(name="nuum", version="1"))
        rpc(2, "session.open", mode="create", cwd=str(root))
        rpc(3, "prompt.submit", request_id="initial", prompt="nuum-initial", mode="direct")
        assert mock.finished.wait(10), "Spinor did not run the background command"
        mock.trigger = time.monotonic()
        (root / "ready").write_text(mock.marker)
        assert mock.delivered.wait(15), "Spinor did not deliver the notice to the model"
    finally:
        (root / "stop").touch()
        owner.stdin.close()
        stop(owner)


def test(mode, tmp):
    root = tmp / "home"
    root.mkdir()
    shutil.copy(BIN / "nuum", root)
    env = dict(ENV, NUUM_ADMIN_TOKEN=secrets.token_hex(32))
    server = subprocess.Popen(
        [BIN / "nuumd", "--listen", "127.0.0.1:0", "--data-dir", tmp / "data"],
        env=env,
        stderr=subprocess.PIPE,
        bufsize=0,
    )
    sender = None
    try:
        env["NUUM_URL"] = line(server.stderr).split()[-1]

        def call(*args):
            return json.loads(
                subprocess.check_output([BIN / "nuum", "--json", *args], env=env)
            )

        env["NUUM_TOKEN"] = call("token", "mint", "--label", "native-test")["token"]
        uu = call("create", "space", "--title", "Test")["id"]
        handle = call("join", uu)["session"]
        resource = None
        if mode in ("claude", "opencode-once"):
            resource = "/test"
            call("--session", handle, "exec", "echo test >/test")
        sender = subprocess.Popen(
            [BIN / "nuum", "--json", "--session", handle, "connect"],
            env=env,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        assert json.loads(line(sender.stderr))["connected"]
        (root / "fixture.json").write_text(
            json.dumps(
                {
                    "mode": mode,
                    "uu": uu,
                    "session": handle,
                    "resource": resource,
                    "token": env["NUUM_TOKEN"],
                    "url": env["NUUM_URL"],
                }
            )
        )
        probe.CHILD = shared.WATCH = WATCH
        model = shared.Observe if mode == "opencode" else probe.Model
        with probe.ProbeServer(("127.0.0.1", 0), model) as mock:
            threading.Thread(target=mock.serve_forever, daemon=True).start()
            try:
                if mode == "spinor":
                    spinor(root, mock)
                elif mode == "opencode":
                    shared.test(root, mock, native=True)
                else:
                    probe.exercise(
                        mode,
                        root,
                        mock,
                        codex_config=(
                            'sandbox_mode="workspace-write"\n'
                            "sandbox_workspace_write.network_access=true"
                        ),
                    )
            finally:
                mock.shutdown()
    finally:
        if sender:
            stop(sender)
        stop(server)


if __name__ == "__main__":
    modes = ["claude", "codex", "opencode", "opencode-once", "spinor"]
    for mode in sys.argv[1:] or modes:
        assert mode in modes
        with tempfile.TemporaryDirectory(prefix="nuum-") as tmp:
            print("Checking", mode, flush=True)
            test(mode, Path(tmp).resolve())

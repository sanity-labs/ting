"""Check Claude Code plugin monitor delivery before and after /clear on macOS.

Uses a synthetic conversation in a fresh temporary home and the local model stub
from probe.py. No Ting daemon, API credentials or external model needed.
"""

import fcntl
import io
import json
import os
import pty
import select
import struct
import subprocess
import tempfile
import termios
import threading
import time
import uuid
from http.server import ThreadingHTTPServer
from pathlib import Path

from probe import Fixture

# The real monitor is a persistent command. This deliberately keeps the original
# binding across /clear so that the test can expose stale event delivery.
WATCH = """
import json, os, time
from pathlib import Path
root = Path(__file__).parent
with (root / "monitors").open("a") as log:
    print(os.getenv("CLAUDE_PID"), os.getenv("CLAUDE_CODE_SESSION_ID"), os.getpid(), file=log)
for i in (1, 2):
    event = root / f"emit-{i}"
    for _ in range(400):
        if event.exists():
            print(event.read_text(), flush=True)
            break
        time.sleep(0.05)
    else:
        raise SystemExit(0)
# Ensure the second turn is triggered by stdout, not command completion.
time.sleep(15)
"""

HOOK = """
import json, os, sys
data = json.load(sys.stdin)
with open("sessions", "a") as log:
    print(os.getenv("CLAUDE_PID"), data["session_id"], data["source"], file=log)
"""


class Model(Fixture):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        request = json.loads(body)
        messages = json.dumps(request.get("messages", []))
        self.rfile = io.BytesIO(body)
        super().do_POST()
        if "messages" not in self.path or "count_tokens" in self.path:
            return
        if "ting-initial" in messages:
            self.server.initial.set()
        for marker, ack in self.server.arrivals.items():
            if f"<event>{marker}</event>" in messages and "<task-notification>" in messages:
                ack.set()


def wait_until(master, process, predicate, timeout=8):
    deadline = time.monotonic() + timeout
    while not predicate():
        if process.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError(
                "Claude did not reach the expected state. Check the installed version and plugin support."
            )
        if select.select([master], [], [], 0.05)[0]:
            chunk = os.read(master, 65536)
            if not chunk:
                raise RuntimeError("Claude closed the terminal")
            if b"\x1b[6n" in chunk:
                os.write(master, b"\x1b[1;1R")


def records(path):
    return (
        [line.split() for line in path.read_text().splitlines() if len(line.split()) == 3]
        if path.exists()
        else []
    )


def exercise(root, server):
    session = str(uuid.uuid4())
    plugin = root / "plugin"
    (plugin / ".claude-plugin").mkdir(parents=True)
    command = 'python3 "${CLAUDE_PLUGIN_ROOT}/watch.py"'
    monitor = {"name": "ting-watch", "command": command, "description": "Local watch test"}
    manifest = {"name": "ting-probe", "version": "0.1.0", "experimental": {"monitors": [monitor]}}
    (plugin / ".claude-plugin/plugin.json").write_text(json.dumps(manifest))
    (plugin / "watch.py").write_text(WATCH)
    (root / "hook.py").write_text(HOOK)
    settings = {
        "hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "python3 hook.py"}]}]}
    }
    config = root / ".claude"
    config.mkdir()
    env = {
        "HOME": str(root),
        "PATH": os.environ["PATH"],
        "TERM": "xterm-256color",
        "SHELL": "/bin/zsh",
        "USER": os.environ["USER"],
        "ANTHROPIC_API_KEY": "localdummykey",
        "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{server.server_port}",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        "DISABLE_AUTOUPDATER": "1",
        "CLAUDE_CONFIG_DIR": str(config),
    }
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
    server.observation = {"started": True}  # The model always answers "done" without using tools.
    server.initial = threading.Event()
    server.arrivals = {"ting-event-" + uuid.uuid4().hex: threading.Event() for _ in range(2)}
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 42, 120, 0, 0))
    args = [
        "claude",
        "--settings",
        json.dumps(settings),
        "--setting-sources",
        "",
        "--strict-mcp-config",
        "--session-id",
        session,
        "--plugin-dir",
        str(plugin),
        "--",
        "ting-initial",
    ]
    process = subprocess.Popen(
        args, cwd=root, env=env, stdin=slave, stdout=slave, stderr=slave, start_new_session=True
    )
    os.close(slave)
    try:

        def wait_for(predicate):
            wait_until(master, process, predicate)

        def settle():
            end = time.monotonic() + 1.5
            wait_for(lambda: time.monotonic() >= end)

        def sessions():
            return records(root / "sessions")

        def monitors():
            return records(plugin / "monitors")

        wait_for(lambda: server.initial.is_set() and monitors() and sessions())
        pid, original, _ = monitors()[0]
        if original != session or sessions()[0][:2] != [pid, session] or pid == "None":
            raise RuntimeError("Initial monitor and hook do not share a binding")
        print("Plugin monitor and SessionStart agree on session ID and Claude PID")
        for i, (marker, ack) in enumerate(server.arrivals.items(), 1):
            settle()
            if i == 2:
                os.write(master, b"/clear")
                time.sleep(0.15)
                os.write(master, b"\r")
                wait_for(lambda: any(row[2] == "clear" for row in sessions()))
                settle()
                if sessions()[-1][1] == session or sessions()[-1][0] != pid:
                    raise RuntimeError("Expected a different conversation inside the same process")
            sent = time.monotonic()
            (plugin / f"emit-{i}").write_text(marker)
            wait_for(ack.is_set)
            print(
                f"Event {i} reached model as a task notification after {time.monotonic() - sent:.2f}s"
            )
        if len(monitors()) == 1:
            print(
                "Stale binding reproduced. Original monitor survived /clear and delivered to new session."
            )
        else:
            print("Multiple monitors started. Check whether this version rebinds after /clear.")
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        os.close(master)


if __name__ == "__main__":
    with (
        tempfile.TemporaryDirectory(prefix="ting-watch-") as tmp,
        ThreadingHTTPServer(("127.0.0.1", 0), Model) as server,
    ):
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(Path(tmp).resolve(), server)
        finally:
            server.shutdown()

"""End-to-end tests for `ting tui` running in a real pseudo-terminal against tingd."""

import fcntl
import json
import os
import pty
import re
import secrets
import select
import socket
import struct
import subprocess
import tempfile
import termios
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("TING_BIN", ROOT / "target/debug"))
ENV = {"PATH": os.environ["PATH"], "TERM": "xterm-256color"}


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=4)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    for stream in (proc.stdout, proc.stderr):
        if stream:
            stream.close()


def read_line(stream):
    assert select.select([stream], [], [], 8)[0], "Timed out waiting for tingd"
    raw = stream.readline()
    assert raw, "Unexpected EOF from tingd"
    return raw.decode().strip()


class VtScreen:
    """Minimal VT100/ANSI screen tracker sufficient for Ratatui's PTY output."""

    CSI = re.compile(r"\x1b\[([0-9;?]*)([A-Za-z])")
    OSC = re.compile(r"\x1b\]([^\x07\x1b]*)(?:\x07|\x1b\\)")

    def __init__(self, cols, rows):
        self.cols = cols
        self.rows = rows
        self.grid = [[" "] * cols for _ in range(rows)]
        self.r = 0
        self.c = 0
        self._buf = ""

    def feed(self, text, reply=None):
        self._buf += text
        i = 0
        s = self._buf
        n = len(s)
        while i < n:
            ch = s[i]
            if ch == "\x1b":
                if i + 1 >= n:
                    break
                nxt = s[i + 1]
                if nxt == "[":
                    m = self.CSI.match(s, i)
                    if not m:
                        if n - i < 32:
                            break
                        i += 1
                        continue
                    params, cmd = m.group(1), m.group(2)
                    if reply and cmd == "n" and params == "?996":
                        reply(b"\x1b[?997;1n")
                    elif reply and cmd == "c" and params in ("", "0"):
                        reply(b"\x1b[?1;2c")
                    else:
                        self._handle_csi(params, cmd)
                    i = m.end()
                    continue
                if nxt == "]":
                    m = self.OSC.match(s, i)
                    if not m:
                        if n - i < 128:
                            break
                        i += 1
                        continue
                    if reply and m.group(1).startswith("11;?"):
                        reply(b"\x1b]11;rgb:1010/1212/1616\x1b\\")
                    i = m.end()
                    continue
                i += 2
                continue
            if ch == "\r":
                self.c = 0
            elif ch == "\n":
                self.r = min(self.rows - 1, self.r + 1)
            elif ch == "\x08":
                self.c = max(0, self.c - 1)
            elif ch >= " ":
                if 0 <= self.r < self.rows and 0 <= self.c < self.cols:
                    self.grid[self.r][self.c] = ch
                self.c = min(self.cols - 1, self.c + 1)
            i += 1
        self._buf = s[i:]

    def _handle_csi(self, params, cmd):
        parts = [int(p) for p in params.split(";") if p.isdigit()]
        if cmd in ("H", "f"):
            row = (parts[0] if len(parts) >= 1 else 1) - 1
            col = (parts[1] if len(parts) >= 2 else 1) - 1
            self.r = max(0, min(self.rows - 1, row))
            self.c = max(0, min(self.cols - 1, col))
        elif cmd == "J":
            mode = parts[0] if parts else 0
            if mode in (2, 3):
                self.grid = [[" "] * self.cols for _ in range(self.rows)]
        elif cmd == "K":
            mode = parts[0] if parts else 0
            if mode == 0:
                for x in range(self.c, self.cols):
                    self.grid[self.r][x] = " "
            elif mode == 2:
                self.grid[self.r] = [" "] * self.cols
        elif cmd == "A":
            self.r = max(0, self.r - (parts[0] if parts else 1))
        elif cmd == "B":
            self.r = min(self.rows - 1, self.r + (parts[0] if parts else 1))
        elif cmd == "C":
            self.c = min(self.cols - 1, self.c + (parts[0] if parts else 1))
        elif cmd == "D":
            self.c = max(0, self.c - (parts[0] if parts else 1))

    def text(self):
        return "\n".join("".join(row).rstrip() for row in self.grid)


class PtySession:
    def __init__(self, args, env, cols=120, rows=40):
        self.master, slave = pty.openpty()
        winsz = struct.pack("HHHH", rows, cols, 0, 0)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, winsz)
        self.screen = VtScreen(cols, rows)
        self.proc = subprocess.Popen(
            args,
            stdin=slave,
            stdout=slave,
            stderr=slave,
            env=env,
            close_fds=True,
        )
        os.close(slave)

    def send(self, data):
        if isinstance(data, str):
            data = data.encode()
        os.write(self.master, data)

    def drain(self, timeout=0.05):
        end = time.monotonic() + timeout
        while True:
            left = end - time.monotonic()
            if left <= 0:
                break
            r, _, _ = select.select([self.master], [], [], left)
            if not r:
                break
            try:
                chunk = os.read(self.master, 8192)
            except OSError:
                break
            if not chunk:
                break
            self.screen.feed(chunk.decode("utf-8", errors="replace"), reply=self.send)

    def wait_for(self, needle, timeout=8.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.drain(0.05)
            txt = self.screen.text()
            if needle in txt:
                return txt
            if self.proc.poll() is not None:
                break
        self.drain(0.05)
        raise AssertionError(
            f"Timed out waiting for {needle!r} (rc={self.proc.poll()}).\nScreen:\n{self.screen.text()}"
        )

    def wait_absent(self, needle, timeout=8.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.drain(0.05)
            txt = self.screen.text()
            if needle not in txt:
                return txt
            if self.proc.poll() is not None:
                break
        raise AssertionError(
            f"Timed out waiting for {needle!r} to disappear.\nScreen:\n{self.screen.text()}"
        )

    def wait_exit(self, timeout=5.0):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.drain(0.05)
            rc = self.proc.poll()
            if rc is not None:
                return rc
        raise AssertionError(f"Process did not exit cleanly.\nScreen:\n{self.screen.text()}")

    def close(self):
        stop(self.proc)
        try:
            os.close(self.master)
        except OSError:
            pass


class TuiE2E(unittest.TestCase):
    def start_server(self, addr="127.0.0.1:0"):
        self.server = subprocess.Popen(
            [
                BIN / "tingd",
                "--data-dir",
                self.tmp,
                "--listen",
                addr,
                "--idle-seconds",
                "1",
            ],
            env=self.env,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self.addCleanup(stop, self.server)
        ready = read_line(self.server.stderr)
        self.assertIn("listening on", ready)
        self.env["TING_URL"] = ready.split()[-1]
        self.listen_addr = self.env["TING_URL"].split("//")[1]

    def call(self, *args, identity=None, data=""):
        env = dict(self.env)
        if identity is not None:
            env["TING_IDENTITY"] = identity
        p = subprocess.run(
            [BIN / "ting", "--json", *args],
            env=env,
            input=data,
            text=True,
            capture_output=True,
            timeout=8,
            check=False,
        )
        self.assertEqual(p.returncode, 0, f"ting {args} failed: {p.stderr}")
        return json.loads(p.stdout) if p.stdout.strip() else {}

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = directory.name
        self.env = dict(
            ENV,
            TING_CONFIG_DIR=str(Path(self.tmp) / "config"),
            TING_ADMIN_TOKEN=secrets.token_hex(32),
        )
        self.start_server()
        token = self.call("token", "mint", "--label", "tui-test")
        self.env["TING_TOKEN"] = token["token"]

        # Seed one actor and one ting with files and a message.
        self.call(
            "iam",
            "--name",
            "Luca",
            "--kind",
            "agent",
            identity="seed:luca",
        )
        ting = self.call(
            "create",
            "--title",
            "Release review",
            "--slug",
            "release-review",
            identity="seed:luca",
        )
        self.ting_id = ting["id"]
        self.call("join", self.ting_id, identity="seed:luca")
        self.call(
            "exec",
            "--in",
            self.ting_id,
            "mkdir -p /design && printf '# Overview\\n\\nInitial body text\\n' > /README.md && printf 'alpha\\nbeta\\n' > /design/notes.txt && printf '# Review\\n\\nCheck examples\\n' > /design/review.md",
            identity="seed:luca",
        )
        self.call(
            "send",
            "--in",
            self.ting_id,
            "--to",
            "/",
            "--tldr",
            "Welcome to release review",
            identity="seed:luca",
        )

    def spawn_tui(self, *args, identity=None, cols=120, rows=40):
        env = dict(self.env)
        env.pop("TING_IDENTITY", None)
        env.pop("TING_IN", None)
        if identity is not None:
            env["TING_IDENTITY"] = identity
        sess = PtySession([BIN / "ting", "tui", *args], env, cols=cols, rows=rows)
        self.addCleanup(sess.close)
        return sess

    def test_requires_interactive_terminal(self):
        p = subprocess.run(
            [BIN / "ting", "tui"],
            env=self.env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("interactive terminal", p.stderr)

    def test_anonymous_browsing_file_view_quick_open_and_help(self):
        tui = self.spawn_tui(cols=120, rows=40)
        tui.wait_for("release-review")
        tui.wait_for("Read-only · set TING_IDENTITY to join")
        tui.wait_for("Welcome to release review")
        tui.wait_for("README.md")

        # Open Quick open (Ctrl+P), search for review.md inside collapsed /design.
        tui.send("\x10")
        tui.wait_for("Quick open")
        tui.send("review")
        tui.wait_for("/design/review.md")
        tui.send("\r")
        tui.wait_for("Check examples")

        # Switch to Chat stop with Right and back to File stop with Left.
        tui.send("\x1b[C")
        tui.wait_for("No messages yet.")
        tui.send("\x1b[D")
        tui.wait_for("Check examples")

        # Open Help with `?` and close with Esc.
        tui.send("?")
        tui.wait_for("Keys")
        tui.send("\x1b")
        tui.wait_absent("File ↔ Chat")

        # Esc back to tree, `q` quits cleanly.
        tui.send("\x1b")
        tui.wait_for("←→ file/chat")
        tui.send("q")
        self.assertEqual(tui.wait_exit(), 0)

    def test_registration_sending_live_updates_and_reconnect(self):
        # 1. Unregistered identity: Esc continues read-only without creating an IAM.
        tui = self.spawn_tui(identity="human:ada", cols=120, rows=40)
        tui.wait_for("Register human identity")
        tui.send("\x1b")
        tui.wait_for("Read-only · not registered")
        tui.wait_for("Welcome to release review")
        tui.send("\x03")
        self.assertEqual(tui.wait_exit(), 0)

        # 2. Register as human `Ada`, verify presence, send a message, watch live updates.
        tui = self.spawn_tui(identity="human:ada", cols=120, rows=40)
        tui.wait_for("Register human identity")
        tui.send("Ada")
        tui.send("\t")
        tui.send("Reviewer")
        tui.send("\r")
        tui.wait_for("1 online · Ada")
        tui.wait_for("Message release-review")

        # Verify server sees Ada as a connected human actor.
        actors = self.call("list", "actors", "--in", self.ting_id, identity="seed:luca")
        ada = next(a for a in actors["items"] if a["name"] == "Ada")
        self.assertEqual(ada["kind"], "human")
        self.assertTrue(ada["connected"])

        # Enter canvas on `/` and send a message from the TUI.
        tui.send("\r")
        tui.send("Hello from ting tui")
        tui.send("\r")
        tui.wait_for("Hello from ting tui")

        # Verify message landed on server.
        msgs = self.call("messages", "--in", self.ting_id, identity="seed:luca")
        self.assertTrue(
            any(m["tldr"] == "Hello from ting tui" for m in msgs["items"]),
            f"sent message not found in {msgs}",
        )

        # Add Luca via the @ recipient picker and verify Luca receives it in his feed
        # with NO `@Luca` in the message text.
        tui.send("@Lu")
        tui.wait_for("Luca")
        tui.send("\t")
        tui.wait_for("To / · Luca")
        tui.send("please check")
        tui.send("\r")
        # Wait for the composer to clear (placeholder returns), confirming the send succeeded.
        tui.wait_for("Message release-review")
        tui.wait_for("please check")
        feed = self.call("feed", "poll", "--wait", "0", identity="seed:luca")
        self.assertTrue(
            any(
                ev.get("tldr") == "please check"
                for ev in (feed or {}).get("events", [])
            ),
            f"direct message not found in Luca's feed (or contained @Luca): {feed}",
        )

        # Jump to /README.md in File view and verify live content edit appears automatically.
        tui.send("\x10")
        tui.wait_for("Quick open")
        tui.send("README")
        tui.wait_for("/README.md")
        tui.send("\r")
        tui.wait_for("Initial body text")

        self.call(
            "exec",
            "--in",
            self.ting_id,
            "printf '# Overview\\n\\nLive updated content!\\n' > /README.md",
            identity="seed:luca",
        )
        tui.wait_for("Live updated content!")

        # Switch back to root chat to observe live incoming message + reconnect.
        tui.send("\x1b")  # return to tree
        tui.wait_for("←→ file/chat")
        tui.send("\x1b[D")  # Left -> parent `/`
        tui.drain(0.1)
        tui.send("\r")
        tui.wait_for("Hello from ting tui")

        # Stop tingd -> TUI shows `reconnecting` while preserving last data.
        stop(self.server)
        tui.wait_for("reconnecting")
        self.assertIn("Hello from ting tui", tui.screen.text())

        # Restart tingd on the same address -> TUI reconnects and receives new live message.
        self.start_server(addr=self.listen_addr)
        tui.wait_absent("reconnecting", timeout=10.0)
        self.call(
            "send",
            "--in",
            self.ting_id,
            "--to",
            "/",
            "--tldr",
            "After restart live message",
            identity="seed:luca",
        )
        tui.wait_for("After restart live message", timeout=10.0)

        # Clean exit via Ctrl+C releases lease.
        tui.send("\x03")
        self.assertEqual(tui.wait_exit(), 0)
        actors_after = self.call("list", "actors", "--in", self.ting_id, identity="seed:luca")
        ada_after = next(a for a in actors_after["items"] if a["name"] == "Ada")
        self.assertFalse(ada_after["connected"])

    def test_bare_ting_launches_tui_or_prints_help(self):
        # 1. Non-TTY -> prints help and exits with code 2.
        proc = subprocess.run(
            [str(BIN / "ting")],
            env=self.env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 2)
        self.assertIn("Usage:", proc.stderr)

        # 2. TTY with agent harness env var -> prints help and exits with code 2.
        harness_env = dict(self.env)
        harness_env["CLAUDE_CODE_SESSION_ID"] = "session-123"
        tui_harness = PtySession([str(BIN / "ting")], harness_env, rows=24, cols=100)
        self.addCleanup(tui_harness.close)
        self.assertEqual(tui_harness.wait_exit(), 2)
        self.assertIn("Usage:", tui_harness.screen.text())

        # 3. TTY with --json -> prints help and exits with code 2.
        tui_json = PtySession([str(BIN / "ting"), "--json"], self.env, rows=24, cols=100)
        self.addCleanup(tui_json.close)
        self.assertEqual(tui_json.wait_exit(), 2)
        self.assertIn("Usage:", tui_json.screen.text())

        # 4. TTY without TING_TOKEN -> shows TING_TOKEN error + ting --help pointer.
        no_token_env = {k: v for k, v in self.env.items() if k != "TING_TOKEN"}
        tui_no_tok = PtySession([str(BIN / "ting")], no_token_env, rows=24, cols=100)
        self.addCleanup(tui_no_tok.close)
        self.assertNotEqual(tui_no_tok.wait_exit(), 0)
        no_tok_text = tui_no_tok.screen.text()
        self.assertIn("TING_TOKEN", no_tok_text)
        self.assertIn("ting --help", no_tok_text)

        # 5. Clean TTY -> opens the TUI directly and exits cleanly on `q`.
        tui = PtySession([str(BIN / "ting")], self.env, rows=32, cols=120)
        self.addCleanup(tui.close)
        tui.wait_for("release-review")
        tui.wait_for("Read-only")
        tui.send("q")
        self.assertEqual(tui.wait_exit(), 0)

    def test_closing_terminal_exits_promptly(self):
        tui = self.spawn_tui(self.ting_id, cols=100, rows=28)
        self.addCleanup(tui.close)
        tui.wait_for("release-review")
        # Close the master PTY fd to simulate closing the terminal window / losing SSH.
        os.close(tui.master)
        tui.master = -1
        # Process must exit within a few seconds rather than spinning at 100% CPU.
        rc = tui.proc.wait(timeout=5)
        self.assertIsNotNone(rc)

    def test_closed_folder_counts_and_subtree_chat_follow_moves(self):
        # Create /one/a.md, /one/sub (folder), /two/k.md and send messages to them.
        self.call(
            "exec",
            "--in",
            self.ting_id,
            "mkdir -p /one/sub /two && printf 'A' > /one/a.md && printf 'X' > /one/sub/x.md && printf 'K' > /two/k.md",
            identity="seed:luca",
        )
        self.call("send", "--in", self.ting_id, "--to", "/one/a.md", "--tldr", "msg-a1", identity="seed:luca")
        self.call("send", "--in", self.ting_id, "--to", "/one/a.md", "--tldr", "msg-a2", identity="seed:luca")
        self.call("send", "--in", self.ting_id, "--to", "/one/sub", "--tldr", "msg-sub", identity="seed:luca")
        self.call("send", "--in", self.ting_id, "--to", "/two/k.md", "--tldr", "msg-k", identity="seed:luca")

        # Move /one/a.md -> /two/a.md and /one/sub -> /two/sub.
        self.call(
            "exec",
            "--in",
            self.ting_id,
            "mv /one/a.md /two/a.md && mv /one/sub /two/sub",
            identity="seed:luca",
        )

        def query(body):
            import urllib.request

            req = urllib.request.Request(
                f"http://{self.listen_addr}/v1/query",
                data=json.dumps(body).encode(),
                headers={
                    "Content-Type": "application/json",
                    "Authorization": f"Bearer {self.env['TING_TOKEN']}",
                },
                method="POST",
            )
            with urllib.request.urlopen(req, timeout=5) as resp:
                return json.loads(resp.read().decode())

        # Check messages.total on /one, /two, and /two/sub.
        rows = query({
            "type": "resources",
            "ting": self.ting_id,
            "path": "/*",
            "include": ["messages"],
        })["items"]
        by_path = {r["path"]: r["messages"] for r in rows}
        self.assertEqual(by_path["/one"]["total"], 0)
        self.assertEqual(by_path["/two"]["total"], 4)

        sub_rows = query({
            "type": "resources",
            "ting": self.ting_id,
            "path": "/two/*",
            "include": ["messages"],
        })["items"]
        sub_by_path = {r["path"]: r["messages"] for r in sub_rows}
        self.assertEqual(sub_by_path["/two/sub"]["total"], 1)

        # Check subtree: true message listing matches messages.total for /one, /two, and /two/sub.
        one_msgs = query({
            "type": "messages",
            "ting": self.ting_id,
            "to": "/one",
            "subtree": True,
        })["items"]
        self.assertEqual(len(one_msgs), 0)

        two_msgs = query({
            "type": "messages",
            "ting": self.ting_id,
            "to": "/two",
            "subtree": True,
        })["items"]
        self.assertEqual(len(two_msgs), 4)
        current_by_tldr = {
            m["tldr"]: [r.get("current_path") for r in m["resources"]] for m in two_msgs
        }
        self.assertEqual(current_by_tldr["msg-a1"], ["/two/a.md"])
        self.assertEqual(current_by_tldr["msg-sub"], ["/two/sub"])
        # Historical reference remains unchanged for event-log fidelity.
        refs_by_tldr = {
            m["tldr"]: [r["reference"] for r in m["resources"]] for m in two_msgs
        }
        self.assertEqual(refs_by_tldr["msg-a1"], [f"{self.ting_id}:/one/a.md"])
        self.assertEqual(refs_by_tldr["msg-sub"], [f"{self.ting_id}:/one/sub"])

        sub_msgs = query({
            "type": "messages",
            "ting": self.ting_id,
            "to": "/two/sub",
            "subtree": True,
        })["items"]
        self.assertEqual(len(sub_msgs), 1)

    def test_live_subtree_chat_reset_on_moves_and_deletes(self):
        # Set up /mv (closed folder) and /src with older and newer messages.
        self.call(
            "exec",
            "--in",
            self.ting_id,
            "mkdir -p /mv /src/sub && echo a > /src/older.md && echo b > /mv/base.md && echo c > /src/newer.md && echo d > /src/sub/deep.md",
            identity="seed:luca",
        )
        self.call("send", "--in", self.ting_id, "--to", "/src/older.md", "--tldr", "older-from-src", identity="seed:luca")
        self.call("send", "--in", self.ting_id, "--to", "/mv/base.md", "--tldr", "mv-base-msg", identity="seed:luca")
        self.call("send", "--in", self.ting_id, "--to", "/src/newer.md", "--tldr", "newer-from-src-1", identity="seed:luca")
        self.call("send", "--in", self.ting_id, "--to", "/src/newer.md", "--tldr", "newer-from-src-2", identity="seed:luca")
        self.call("send", "--in", self.ting_id, "--to", "/src/sub/deep.md", "--tldr", "deep-sub-msg", identity="seed:luca")

        tui = self.spawn_tui(cols=120, rows=40)
        tui.wait_for("▸ mv")
        # Navigate to closed /mv (2 rows below /: design, then mv).
        tui.send("\x1b[B\x1b[B")
        tui.wait_for("mv-base-msg")

        # 1. Move in a file whose messages are NEWER than /mv's: server sends
        #    `reset: true` and the open chat updates immediately.
        self.call("exec", "--in", self.ting_id, "mv /src/newer.md /mv/newer.md", identity="seed:luca")
        tui.wait_for("newer-from-src-1")
        tui.wait_for("newer-from-src-2")

        # 2. Move in a file whose message is OLDER than /mv's.
        self.call("exec", "--in", self.ting_id, "mv /src/older.md /mv/older.md", identity="seed:luca")
        tui.wait_for("older-from-src")

        # 3. Move in a subfolder (/src/sub -> /mv/sub).
        self.call("exec", "--in", self.ting_id, "mv /src/sub /mv/sub", identity="seed:luca")
        tui.wait_for("deep-sub-msg")

        # 4. Move out /mv/newer.md -> its messages disappear immediately.
        self.call("exec", "--in", self.ting_id, "mv /mv/newer.md /src/newer.md", identity="seed:luca")
        tui.wait_absent("newer-from-src-1")
        tui.wait_absent("newer-from-src-2")

        # 5. Delete /mv/older.md -> its message disappears immediately.
        self.call("exec", "--in", self.ting_id, "rm /mv/older.md", identity="seed:luca")
        tui.wait_absent("older-from-src")
        # Remaining messages stay visible.
        tui.wait_for("mv-base-msg")
        tui.wait_for("deep-sub-msg")

        tui.send("q")
        self.assertEqual(tui.wait_exit(), 0)


if __name__ == "__main__":
    unittest.main()

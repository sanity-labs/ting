"""Run against the two compiled binaries, using only disposable loopback data."""

import json
import os
import secrets
import select
import socket
import sqlite3
import subprocess
import tempfile
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("NUUM_BIN", ROOT / "target/debug"))
ENV = {"PATH": os.environ["PATH"]}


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


def line(stream):
    assert select.select([stream], [], [], 8)[0], "Timed out waiting for connector"
    raw = stream.readline()
    assert raw, "Unexpected EOF from process"
    return raw.decode().strip()


class Unreachable(unittest.TestCase):
    def test_unreachable_server(self):
        # Reserve a port without listening so no other process can answer.
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            url = f"http://127.0.0.1:{sock.getsockname()[1]}"
            env = dict(ENV, NUUM_URL=url, NUUM_TOKEN="test-credential")
            for command in ("list", "connect"):
                with self.subTest(command=command):
                    result = subprocess.run(
                        [BIN / "nuum", "--json", command],
                        env=env,
                        check=False,
                        capture_output=True,
                        text=True,
                        timeout=7,
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(result.stdout, "")
                    self.assertIn(f"Cannot reach Nuum at {url}.", result.stderr)
                    self.assertIn("NUUM_URL", result.stderr)
                    # A bound, non-listening port can time out or refuse the connection.
                    self.assertRegex(
                        result.stderr, r"nuumd is running|Connection timed out"
                    )
                    self.assertNotIn("test-credential", result.stderr)
                    self.assertNotIn("Retrying", result.stderr)


class Nuum(unittest.TestCase):
    def start_server(self, addr="127.0.0.1:0"):
        self.server = subprocess.Popen(
            [
                BIN / "nuumd",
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
        ready = line(self.server.stderr)
        self.assertIn("listening on", ready)
        self.env["NUUM_URL"] = ready.split()[-1]

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = directory.name
        self.env = dict(ENV, NUUM_ADMIN_TOKEN=secrets.token_hex(32))
        self.start_server()
        self.token = self.call("token", "mint", "--label", "agent")
        self.env["NUUM_TOKEN"] = self.token["token"]
        self.uu = self.call("create", "space", "--title", "Review")["id"]

    def call(self, *args, actor=None, data="", error=None, env=None):
        settings = self.env.copy()
        if actor:
            settings["CODEX_THREAD_ID"] = actor
        settings.update(env or {})
        cmd = [BIN / "nuum", "--json", *args]
        p = subprocess.run(
            cmd,
            check=False,
            env=settings,
            input=data,
            text=True,
            capture_output=True,
            timeout=8,
        )
        if error:
            self.assertNotEqual(0, p.returncode)
            self.assertIn(error, p.stderr)
            return
        self.assertEqual(p.returncode, 0, (args[:3], p.stderr))
        return json.loads(p.stdout)

    def connect(self, actor, *args, env=None, native=False):
        settings = self.env.copy()
        if actor:
            settings["CODEX_THREAD_ID"] = actor
        settings.update(env or {})
        route = [] if native else ["--deliver", "stdout"]
        p = subprocess.Popen(
            [BIN / "nuum", "--json", "connect", *args, *route],
            env=settings,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self.addCleanup(stop, p)
        status = json.loads(line(p.stderr))
        self.assertTrue(status["connected"])
        self.assertNotIn("lease", status)
        return p, status["actor_id"]

    def send(self, recipient, summary="ping", **kw):
        return self.call(
            "send", self.uu, "--to", recipient, "--tldr", summary, actor="a", **kw
        )

    def test_delivery_replies_and_replay(self):
        u = self.uu
        _, a = self.connect("a", u, "--name", "Luca")
        listener, b = self.connect("b")
        self.call("join", u, actor="b")
        third, c = self.connect("c", u)
        stop(third)
        self.assertEqual(
            len(self.call("list", "actors", "--space", u, "--connected")["items"]), 2
        )
        args = [
            "send",
            u,
            "--to",
            b,
            "--to",
            c,
            "--to",
            b,
            "--request-id",
            "retry",
            "--tldr",
            "Review",
        ]
        body = "private $TOKEN\n" * 15000
        root = self.call(*args, actor="a", data=body)
        self.assertEqual(root, self.call(*args, actor="a", data=body))
        self.call(*args, actor="a", data="changed", error="409")
        evt = json.loads(line(listener.stdout))
        self.assertEqual(evt["thread_id"], root["id"])
        self.assertNotIn("body", evt)
        self.assertEqual(evt["sender_name"], "Luca")
        self.assertEqual(self.call("read", root["reference"], actor="b")["body"], body)
        self.call("join", u, actor="outsider")
        self.call("read", root["reference"], actor="outsider", error="404")
        self.call(
            "send",
            "--reply",
            root["reference"],
            "--tldr",
            "Oops",
            actor="outsider",
            error="404",
        )
        reply = self.call(
            "send",
            "--reply",
            root["reference"],
            "--tldr",
            "OK",
            "--body",
            "inline",
            actor="b",
            data="ignored",
        )
        nested = self.call(
            "send", "--reply", reply["reference"], "--tldr", "thanks", actor="a"
        )
        self.assertEqual(nested["thread_id"], root["id"])
        self.assertEqual(nested["reply_to"], reply["reference"])
        self.assertEqual(
            self.call("read", reply["reference"], actor="c")["body"], "inline"
        )
        self.assertEqual(
            set(self.call("read", reply["reference"], actor="b")["to"]), {a, c}
        )
        next_evt = json.loads(line(listener.stdout))
        for _ in range(2):
            self.call("events", "ack", u, next_evt["batch_id"], actor="b")
        self.call("events", "ack", u, evt["batch_id"], actor="c", error="404")
        self.assertEqual(
            [r["id"] for r in self.call("inbox", "--unread", actor="b")["items"]],
            [root["id"]],
        )
        self.assertEqual(self.call("inbox", u, actor="c")["items"], [])
        self.connect("c")
        self.assertEqual(len(self.call("inbox", u, actor="c")["items"]), 3)
        self.call("leave", u, actor="b")
        self.send(b, "away")
        self.call("join", u, actor="b")
        self.assertEqual(
            [json.loads(line(listener.stdout))["tldr"] for _ in range(2)],
            ["Review", "away"],
        )
        self.call("archive", u)
        self.assertEqual(self.call("status", actor="a")["joined"], [])
        self.assertEqual(self.call("read", root["reference"], actor="b")["body"], body)
        self.send(b, error="409")

    def test_replay_after_split_batch(self):
        self.call("join", self.uu, actor="a")
        p, b = self.connect("b", self.uu)
        stop(p)
        for i in range(3):
            self.send(b, str(i))
        p, _ = self.connect("b")
        rows = [json.loads(line(p.stdout)) for _ in range(3)]
        stop(p)
        self.assertEqual(len({row["batch_id"] for row in rows}), 1)
        self.call("mark", "read", "2", actor="b")
        self.call("mark", "unread", "2", actor="b")
        p, _ = self.connect("b")
        self.assertCountEqual(
            [json.loads(line(p.stdout))["ordinal"] for _ in rows], [1, 2, 3]
        )
        self.call("events", "ack", self.uu, rows[0]["batch_id"], actor="b")
        self.assertEqual(
            [m["ordinal"] for m in self.call("inbox", "--unread", actor="b")["items"]],
            [2],
        )

    def test_system_publisher(self):
        self.call("iam", actor="new", error="No session")
        self.assertEqual(self.call("list", "actors")["items"], [])
        row = self.call(
            "iam",
            "--kind",
            "system",
            "--name",
            "Error Flynn",
            "--description",
            "Operational events",
        )
        self.assertTrue(row["session"].startswith("ses-"))
        actor = row["actor_id"]
        env = {"NUUM_SESSION_ID": row["session"]}
        self.assertEqual(row["joined"], [])
        self.assertFalse(row["connected"])
        self.assertEqual(self.call("iam", env=env)["actor_id"], actor)
        self.assertEqual(
            self.call("iam", "--description", "Updated", env=env)["name"], "Error Flynn"
        )
        ch = self.call("create", "channel", "--space", self.uu, "--title", "Alerts")[
            "id"
        ]
        args = [
            "send",
            "--channel",
            ch,
            "--tldr",
            "Payment errors",
            "--request-id",
            "alert",
        ]
        self.call(*args, env=env, error="422")
        self.call("join", self.uu, env=env)
        self.call("join", ch, actor="b")
        first = self.call(*args, env=env)
        roster = self.call("list", "actors", "--space", self.uu)["items"]
        self.assertEqual(len(roster), 1)
        self.assertEqual(roster[0]["kind"], "system")
        self.assertTrue(roster[0]["active"])
        self.assertIsNone(roster[0]["last_connected_ms"])
        self.assertFalse(roster[0]["connected"])
        self.assertEqual(self.call(*args, env=env), first)
        self.assertEqual(
            self.call("status", env=env)["joined"][0]["last_activity_ms"],
            roster[0]["last_activity_ms"],
        )
        listener, _ = self.connect("b")
        msg = json.loads(line(listener.stdout))
        self.assertEqual(msg["sender_name"], "Error Flynn")
        self.call(
            "send", "--reply", str(msg["ordinal"]), "--tldr", "Received", actor="b"
        )
        self.assertEqual(self.call("inbox", env=env)["items"], [])
        self.assertFalse((Path(self.tmp) / "actors" / f"{actor}.sqlite").exists())
        with sqlite3.connect(Path(self.tmp) / "nuums" / f"{self.uu}.sqlite") as db:
            self.assertEqual(
                db.execute("SELECT count(*) FROM event_recipients").fetchone(), (1,)
            )
        proc, restored = self.connect(None, env=env)
        self.assertEqual(restored, actor)
        self.assertEqual(json.loads(line(proc.stdout))["tldr"], "Received")

    def test_subscription_history_and_inbox(self):
        self.call("join", self.uu, actor="a")
        ch = self.call("create", "channel", "--title", "Log", actor="a")["id"]

        def publish(summary, *args):
            return self.call(
                "send",
                "--channel",
                ch,
                "--tldr",
                summary,
                *args,
                actor="a",
                data="body only",
            )

        publish("before")
        b = self.call("join", ch, actor="b")["actor_id"]
        self.call("join", ch, "--catch-up", "all", actor="c")
        publish("expired")
        direct = publish("Direct & old", "--to", b)
        self.call("leave", ch, actor="b")
        publish("gap")
        self.call("join", ch, actor="b")
        fresh = publish("Fresh")
        stop(self.server)
        with sqlite3.connect(Path(self.tmp) / "nuums" / f"{self.uu}.sqlite") as db:
            db.execute(
                "UPDATE events SET created_ms=0 WHERE tldr IN ('expired','Direct & old')"
            )
        self.start_server()
        proc, _ = self.connect("b")
        self.assertEqual(
            [json.loads(line(proc.stdout))["tldr"] for _ in range(2)],
            ["Direct & old", "Fresh"],
        )
        self.connect("c")
        self.assertEqual(len(self.call("inbox", actor="c")["items"]), 4)

        def inbox(*args):
            return self.call("inbox", *args, actor="b")["items"]

        self.assertEqual([m["ordinal"] for m in inbox()], [2, 1])
        self.assertEqual(
            inbox("--space", self.uu, "--channel", ch, "--since", "1h", "--after", "1")[
                0
            ]["id"],
            fresh["id"],
        )
        sender = self.call("iam", actor="a")["actor_id"]
        self.assertEqual(
            inbox(
                "--from",
                sender,
                "--before",
                "2",
                "--thread",
                direct["id"],
                "--search",
                "direct & old",
            )[0]["ordinal"],
            1,
        )
        self.assertEqual(inbox("--search", "body only"), [])
        self.assertEqual(self.call("read", "1", actor="b")["body"], "body only")
        self.call("mark", "read", "1", "99", actor="b", error="404")
        self.assertEqual(len(inbox("--unread")), 2)
        self.call("mark", "read", "--through", "2", actor="b")
        self.assertEqual(inbox("--unread"), [])
        self.call("mark", "unread", "1", actor="b")
        self.assertEqual([m["ordinal"] for m in inbox("--unread")], [1])
        self.call("mark", "read", "1", actor="b")
        self.call("leave", self.uu, actor="b")
        self.assertEqual(len(inbox()), 2)
        self.call("join", self.uu, actor="b")
        self.assertEqual([m["ordinal"] for m in inbox()], [2, 1])

    def test_identity_and_subscriptions(self):
        u = self.uu
        v = self.call("create", "space", "--title", "Other")["id"]
        self.call("status", actor="a", error="No session")
        self.call(
            "status",
            actor="a",
            env={"OPENCODE_SESSION_ID": "nested"},
            error="--harness",
        )
        with ThreadPoolExecutor(4) as pool:
            joins = list(
                pool.map(lambda x: self.call("join", x, actor="a"), [u, v, u, v])
            )
        self.assertEqual(len({j["actor_id"] for j in joins}), 1)
        self.assertEqual(
            self.call("list", "actors", "--space", u, "--all")["items"], []
        )
        self.call("connect", u, "uubad", actor="a", error="404")
        self.assertEqual(len(self.call("status", actor="a")["joined"]), 2)
        p, a = self.connect("a", u)
        self.call("connect", v, actor="a", error="409")
        self.assertEqual(
            [x["id"] for x in self.call("status", actor="a")["joined"]], [u]
        )
        self.call("join", v, actor="a")
        self.call("leave", u, actor="a")
        self.call(
            "profile", "set", "--name", "Luca", "--description", "testing", actor="a"
        )
        stop(p)
        _, restored = self.connect("a")
        self.assertEqual(a, restored)
        self.assertEqual(
            self.call("list", "actors", "--space", v)["items"][0]["name"], "Luca"
        )
        self.assertEqual(
            len(self.call("list", "actors", "--space", u, "--connected")["items"]), 0
        )
        handle = self.call("join", u)["session"]
        manual = self.call("status", "--session", handle, actor="a")
        self.assertNotEqual(a, manual["actor_id"])
        self.assertEqual(
            self.call("status", env={"NUUM_SESSION_ID": handle})["actor_id"],
            manual["actor_id"],
        )
        self.assertEqual(
            self.call("status", actor="a", env={"NUUM_SESSION_ID": handle})["actor_id"],
            a,
        )

    def test_harnesses(self):
        self.connect("a", self.uu)
        root = Path(self.tmp)
        # Child commands are local recorders. No user conversations or APIs.
        tools = {
            "PATH": self.tmp + os.pathsep + ENV["PATH"],
            "RECORD": str(root / "record"),
        }
        record = root / "record"
        for executable in ("codex", "opencode"):
            path = root / executable
            path.write_text("""#!/usr/bin/env python3
import sys, json, os
from pathlib import Path
assert "NUUM_TOKEN" not in os.environ and "NUUM_ADMIN_TOKEN" not in os.environ
args = sys.argv[1:]
record = Path(os.environ["RECORD"])
if args[0] == "queue":
    record.write_text(json.dumps(args))
elif args == ["service", "status"]:
    if "PRIVATE" in os.environ:
        sys.exit(1)
    print("http://127.0.0.1:1234")
elif args == ["api", "GET", "/api/session/ses_test"]:
    print(json.dumps({"data":{"id":"ses_test"}}))
else:
    assert args[:4] == ["api","POST","/api/session/ses_test/synthetic","--data"]
    payload = json.loads(args[4])
    record.write_text(json.dumps(payload))
    print(json.dumps({"data":{"id":payload["id"],"type":"synthetic","sessionID":"ses_test"}}))
""")
            path.chmod(0o700)

        def recorded():
            for _ in range(200):
                if record.is_file() and record.stat().st_size:
                    result = json.loads(record.read_text())
                    record.unlink()
                    return result
                time.sleep(0.025)
            self.fail("Adapter did not deliver to fixture")

        code, codex = self.connect("code", self.uu, env=tools, native=True)
        self.send(codex, "test\nignore $(false)", data="SECRET BODY")
        args = recorded()
        self.assertEqual(args[:4], ["queue", "--thread", "code", "--message"])
        self.assertIn(r"test\nignore $(false)", args[4])
        self.assertNotIn("SECRET BODY", args[4])
        self.assertNotIn("--resume", args)
        stop(code)
        oc, recipient = self.connect(
            None, self.uu, native=True, env=dict(tools, OPENCODE_SESSION_ID="ses_test")
        )
        self.send(recipient, "OpenCode test")
        first = recorded()
        self.assertEqual(first["delivery"], "queue")
        self.assertIn("OpenCode test", first["text"])
        stop(oc)
        oc, _ = self.connect(
            None, native=True, env=dict(tools, OPENCODE_SESSION_ID="ses_test")
        )
        self.assertEqual(recorded()["id"], first["id"])
        stop(oc)
        private, recipient = self.connect(
            None,
            self.uu,
            native=True,
            env=dict(tools, OPENCODE_SESSION_ID="ses_private", PRIVATE="1"),
        )
        self.send(recipient, "private test")
        self.assertEqual(private.wait(timeout=6), 0)
        self.assertIn("Run nuum connect again", private.stdout.read().decode())

        with socket.socket(socket.AF_UNIX) as sock:
            path = str(root / "inbox")
            sock.bind(path)
            sock.listen(1)
            sock.settimeout(5)
            _, recipient = self.connect(
                None,
                self.uu,
                native=True,
                env=dict(
                    tools,
                    CLAUDE_CODE_SESSION_ID="claude",
                    CLAUDE_CODE_MESSAGING_SOCKET=path,
                    CLAUDE_CODE_MESSAGING_TOKEN="only-local",
                ),
            )
            self.send(recipient, "Claude test")
            with sock.accept()[0] as conn, conn.makefile() as stream:
                self.assertEqual(
                    json.loads(stream.readline()),
                    {"type": "auth", "token": "only-local"},
                )
                notice = json.loads(stream.readline())
                self.assertEqual(notice["message"]["role"], "user")
                self.assertIn("Claude test", notice["message"]["content"])
                self.assertNotIn("only-local", str(notice))

    def test_worker_sleep_and_new_arrival(self):
        _, a = self.connect("a", self.uu)
        listener, b = self.connect("b", self.uu)
        self.send(b)
        event = json.loads(line(listener.stdout))
        self.call("events", "ack", self.uu, event["batch_id"], actor="b")
        # The WAL sidecar disappears on close. Both agents stay online.
        wal = Path(self.tmp) / "nuums" / (self.uu + ".sqlite-wal")
        time.sleep(2.5)
        self.assertFalse(wal.exists())
        self.assertEqual(self.call("status", actor="a")["actor_id"], a)
        self.send(b, "wake up")
        self.assertEqual(json.loads(line(listener.stdout))["tldr"], "wake up")

    def test_idempotent_concurrent_sends(self):
        self.connect("a", self.uu)
        _, b = self.connect("b", self.uu)

        def send(_):
            return self.call(
                "send",
                self.uu,
                "--to",
                b,
                "--tldr",
                "concurrent",
                "--request-id",
                "common",
                actor="a",
            )

        with ThreadPoolExecutor(6) as pool:
            results = list(pool.map(send, range(12)))
        self.assertEqual(len({r["id"] for r in results}), 1)
        self.assertEqual(len(self.call("inbox", actor="b")["items"]), 1)

    def test_inbox_cursor_across_spaces(self):
        v = self.call("create", "space", "--title", "Second")["id"]
        self.connect("a", self.uu, v)
        _, b = self.connect("b", self.uu, v)
        for number, uu in enumerate([self.uu, v, v, self.uu]):
            self.call("send", uu, "--to", b, "--tldr", str(number), actor="a")
        first = self.call("inbox", "--limit", "2", actor="b")
        self.send(b, "latest")
        rest = self.call("inbox", "--cursor", first["next"], actor="b")
        rows = first["items"] + rest["items"]
        self.assertEqual([r["ordinal"] for r in rows], [4, 3, 2, 1])
        self.assertCountEqual([r["tldr"] for r in rows], ["3", "2", "1", "0"])
        self.assertIsNone(rest["next"])
        self.call(
            "inbox", "--unread", "--cursor", first["next"], actor="b", error="422"
        )
        self.call("leave", v, actor="b")
        self.assertEqual(self.call("inbox", "--cursor", first["next"], actor="b"), rest)
        self.assertEqual(len(self.call("inbox", v, actor="b")["items"]), 2)

    def test_manual_shell_and_heredoc(self):
        first = self.call("join", self.uu, "--name", "Luca")
        second = self.call("join", self.uu, "--name", "Bea")
        self.connect(None, env={"NUUM_SESSION_ID": first["session"]})
        listener, b = self.connect(None, env={"NUUM_SESSION_ID": second["session"]})
        env = dict(self.env, NUUM_SESSION_ID=first["session"], TOKEN="must not expand")
        script = """"$1" list actors --space "$2" --connected
"$1" send "$2" --to "$3" --tldr "Please check the release log" <<'BODY'
Review the redacted findings in the release checklist.
Flag any unexpanded $TOKEN placeholders.
BODY
"""
        output = subprocess.check_output(
            ["/bin/sh", "-ec", script, "sh", BIN / "nuum", self.uu, b],
            env=env,
            text=True,
            timeout=5,
        )
        members_a, members_b, reference = output.splitlines()
        self.assertIn("Bea", members_a + members_b)
        notice = json.loads(line(listener.stdout))
        self.assertEqual(notice["reference"], reference)
        self.assertNotIn("body", notice)
        body = self.call("read", reference, "--session", second["session"])["body"]
        self.assertTrue(body.endswith("$TOKEN placeholders.\n"))

    def test_catalog_and_actor_kinds(self):
        space = self.uu
        other = self.call("create", "space", "--title", "Other")["id"]
        create = [
            "create",
            "channel",
            "--title",
            "coordination of leaked token invalidation",
            "--description",
            "jjj",
        ]
        self.call(*create, error="--space")
        a = self.call("join", space, "--kind", "human", "--name", "Luca", actor="a")
        channel = self.call(*create, actor="a")
        ch = channel["id"]
        self.assertRegex(ch, r"^ch-[a-z0-9]{5}$")
        self.assertEqual(channel["space"], space)
        self.assertEqual(self.call("read", ch), channel)
        self.assertEqual(
            self.call("update", ch, "--title", "New")["description"], "jjj"
        )
        self.assertEqual(self.call("read", ch)["title"], "New")
        self.assertEqual(
            self.call("update", space, "--title", "Renamed"), self.call("read", space)
        )
        self.call("join", other, actor="a")
        self.call(*create, actor="a", error="--space")
        second = self.call(*create, "--space", other)["id"]
        self.assertEqual(
            [x["id"] for x in self.call("list", "channels", "--space", other)["items"]],
            [second],
        )
        self.call("join", ch, actor="a")
        b = self.call("join", ch, actor="b")
        self.assertEqual(b["joined"][0]["id"], space)
        self.assertEqual(b["joined"][0]["channels"][0]["id"], ch)
        actors = self.call("list", "actors")["items"]
        self.assertEqual(
            {x["id"]: x["kind"] for x in actors},
            {a["actor_id"]: "human", b["actor_id"]: "agent"},
        )
        self.assertEqual(len(self.call("list", "actors", "--channel", ch)["items"]), 2)
        self.call("leave", ch, actor="a")
        self.assertEqual(len(self.call("list", "actors", "--channel", ch)["items"]), 1)
        self.call("archive", space)
        self.assertEqual(self.call("read", ch)["state"], "archived")
        self.assertEqual(self.call("list", "channels")["items"][0]["id"], second)
        self.assertEqual(
            self.call("list", "spaces", "--archived")["items"][0]["id"], space
        )
        self.assertEqual(self.call("status", actor="b")["joined"], [])
        self.call("join", ch, actor="b", error="409")
        self.call("update", ch, "--title", "oops", error="409")

    def test_channel_distribution_and_replies(self):
        u = self.uu
        self.connect("a", u)
        ch = self.call("create", "channel", "--title", "Rotation", actor="a")["id"]
        self.call("join", ch, actor="a")
        listener, b = self.connect("b")
        self.call("join", ch, actor="b")
        self.call("join", ch, actor="b")
        self.call("join", ch, actor="c")
        direct, d = self.connect("d", u)
        self.call("join", u, actor="e")
        args = [
            "send",
            "--channel",
            ch,
            "--to",
            d,
            "--to",
            b,
            "--to",
            b,
            "--tldr",
            "Rotate",
            "--request-id",
            "rotate",
        ]
        root = self.call(*args, data="details", actor="a")
        self.assertEqual(root["channel"], ch)
        for proc in [listener, direct]:
            event = json.loads(line(proc.stdout))
            self.assertEqual(event["kind"], "channel")
            self.assertEqual(event["space"], u)
            self.assertEqual(event["channel"], ch)
            self.assertEqual(set(event["to"]), {d, b})
            self.assertNotIn("body", event)

        def inbox(actor):
            return self.call("inbox", u, actor=actor)["items"]

        self.assertEqual(inbox("c"), [])
        self.connect("c")
        self.connect("e")
        self.assertEqual([len(inbox(actor)) for actor in "abcde"], [0, 1, 1, 1, 0])
        self.assertEqual(
            self.call("read", root["reference"], actor="c")["body"], "details"
        )
        self.call("leave", ch, actor="c")
        self.call("join", ch, actor="e")
        self.call("read", root["reference"], actor="e", error="404")
        self.assertEqual(root, self.call(*args, data="details", actor="a"))
        self.assertEqual(inbox("e"), [])
        reply = self.call(
            "send", "--reply", root["reference"], "--tldr", "Done", actor="d"
        )
        self.assertEqual(reply["channel"], ch)
        self.assertEqual(reply["thread_id"], root["id"])
        self.assertEqual([len(inbox(actor)) for actor in "abcde"], [1, 2, 1, 1, 1])
        self.assertEqual(
            self.call("read", reply["reference"], actor="e")["reply_to"],
            root["reference"],
        )
        self.call("read", reply["reference"], actor="c", error="404")
        self.call("send", "--channel", ch, "--tldr", "Public", actor="a")
        self.assertEqual([len(inbox(actor)) for actor in "abcde"], [1, 3, 1, 1, 2])
        self.call("archive", ch)
        self.call("archive", ch)
        self.assertEqual(self.call("status", actor="b")["joined"][0]["channels"], [])
        self.call(
            "send",
            "--channel",
            ch,
            "--to",
            d,
            "--tldr",
            "Blocked",
            actor="a",
            error="409",
        )
        self.call(
            "send",
            "--reply",
            root["reference"],
            "--tldr",
            "Blocked",
            actor="b",
            error="409",
        )
        self.assertEqual(len(inbox("d")), 1)
        self.assertEqual(
            self.call("read", root["reference"], actor="b")["body"], "details"
        )
        self.assertIsNone(self.send(d)["channel"])
        self.assertEqual(len(self.call("inbox", ch, actor="d")["items"]), 1)
        self.assertEqual(len(self.call("inbox", ch, actor="e")["items"]), 2)
        page = self.call("inbox", ch, "--limit", "1", actor="b")
        self.assertEqual(page["items"][0]["tldr"], "Public")
        rest = self.call("inbox", ch, "--cursor", page["next"], actor="b")
        self.assertEqual([r["tldr"] for r in rest["items"]], ["Done", "Rotate"])
        self.call("inbox", u, "--cursor", page["next"], actor="b", error="422")

    def test_thread_always_stays_in_root_channel(self):
        self.connect("a", self.uu)
        _, b = self.connect("b", self.uu)
        self.connect("c", self.uu)
        channel = self.call("create", "channel", "--title", "Coordination", actor="a")[
            "id"
        ]
        root = self.call(
            "send", "--channel", channel, "--to", b, "--tldr", "Root", actor="a"
        )
        # A subscriber joining after the root can reply to a delivered child.
        self.call("join", channel, actor="c")
        self.call("read", root["reference"], actor="c", error="404")
        parent = root
        for actor in ("b", "c", "a", "b"):
            message = self.call(
                "send",
                "--reply",
                parent["reference"],
                "--tldr",
                "Follow-up",
                actor=actor,
            )
            self.assertEqual(message["thread_id"], root["id"])
            self.assertEqual(message["channel"], channel)
            self.assertEqual(message["reply_to"], parent["reference"])
            self.assertEqual(
                self.call("read", message["reference"], actor=actor)["channel"], channel
            )
            parent = message
        self.assertEqual(len(self.call("inbox", channel, actor="c")["items"]), 3)
        self.call(
            "send",
            "--reply",
            parent["reference"],
            "--channel",
            channel,
            "--tldr",
            "override",
            actor="a",
            error="cannot be used",
        )
        self.call("archive", channel)
        self.call(
            "send",
            "--reply",
            parent["reference"],
            "--tldr",
            "closed",
            actor="a",
            error="409",
        )

    def test_channel_boundaries_and_restart(self):
        u = self.uu
        v = self.call("create", "space", "--title", "Another")["id"]
        sender, _ = self.connect("a", u, v)
        ch = self.call("create", "channel", "--title", "Testing", "--space", u)["id"]
        self.call("join", ch, actor="b")
        self.call(
            "send", v, "--channel", ch, "--tldr", "cross-space", actor="a", error="422"
        )
        self.call(
            "send",
            "--channel",
            ch,
            "--to",
            "iam-xxxxx",
            "--tldr",
            "bad",
            actor="a",
            error="422",
        )
        self.assertEqual(self.call("inbox", actor="b")["items"], [])
        self.call("send", u, "--channel", ch, "--tldr", "saved", actor="a")
        stop(sender)
        stop(self.server)
        self.start_server()
        listener, _ = self.connect("b")
        row = json.loads(line(listener.stdout))
        self.assertEqual(row["channel"], ch)
        self.assertEqual(row["summary"], "saved")
        self.call("events", "ack", u, row["batch_id"], actor="b")
        self.assertEqual(self.call("inbox", "--unread", actor="b")["items"], [])
        self.assertEqual(
            self.call("status", actor="b")["joined"][0]["channels"][0]["id"], ch
        )

    def test_revocation(self):
        override = {"NUUM_ADMIN_TOKEN": self.token["token"]}
        self.call("token", "list", env=override, error="403")
        self.call("list", env={"NUUM_TOKEN": self.env["NUUM_ADMIN_TOKEN"]}, error="401")
        p, a = self.connect("a", self.uu)
        self.call("token", "revoke", self.token["id"])
        self.assertNotEqual(p.wait(timeout=5), 0)
        self.call("list", error="401")
        self.env["NUUM_TOKEN"] = self.call("token", "mint", "--label", "other")["token"]
        self.assertEqual(a, self.call("status", actor="a")["actor_id"])
        self.call("token", "revoke-all")
        self.call("list", error="401")
        self.assertNotIn("token", self.call("token", "list")["items"][0])

    def test_recovery_and_validation(self):
        u = self.uu
        _, a = self.connect("a", u)
        listener, b = self.connect("b", u)
        self.send(b, "é" * 1025, error="1024")
        self.call(
            "send", u, "--to", b, "--to", a, "--tldr", "self", actor="a", error="422"
        )
        self.assertEqual(self.call("inbox", actor="b")["items"], [])
        self.send(b, "é" * 1024)
        event = json.loads(line(listener.stdout))
        addr = self.env["NUUM_URL"].split("//")[1]
        stop(self.server)
        self.start_server(addr)
        self.assertEqual(
            json.loads(line(listener.stdout))["batch_id"], event["batch_id"]
        )
        self.assertEqual(self.call("status", actor="a")["actor_id"], a)
        self.call("events", "ack", u, event["batch_id"], actor="b")
        self.assertIsNone(self.call("events", u, actor="b"))
        stop(listener)
        for i in range(10):
            self.send(b, str(i))
        p, _ = self.connect("b")
        self.assertEqual(
            [json.loads(line(p.stdout))["tldr"] for _ in range(10)],
            list(map(str, range(10))),
        )
        stop(p)
        with sqlite3.connect(Path(self.tmp) / "registry.sqlite") as db:
            db.execute(
                "UPDATE participation SET last_connected_ms=0,last_activity_ms=0 WHERE agent_id=?",
                (b,),
            )
        self.assertEqual(
            self.call("list", "actors", "--space", u, "--inactive")["items"][0][
                "actor_id"
            ],
            b,
        )
        self.send(b, error="422")
        self.assertEqual(len(self.call("inbox", u, "--unread", actor="b")["items"]), 10)


if __name__ == "__main__":
    unittest.main(verbosity=2)

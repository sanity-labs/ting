"""Run against the two compiled binaries, using only disposable loopback data."""

import base64
import http.client
import json
import os
import secrets
import select
import socket
import sqlite3
import subprocess
import sys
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


def local(binary, *args, data=""):
    return subprocess.run(
        [BIN / binary, *args],
        env=ENV,
        input=data,
        capture_output=True,
        text=True,
        check=True,
        timeout=5,
    ).stdout


class Guides(unittest.TestCase):
    def test_offline_discovery(self):
        shown = set()
        for binary, first, hidden in [
            ("nuum", "start", "admin"),
            ("nuumd", "admin", "send"),
        ]:
            index = json.loads(local(binary, "skill", "--json"))
            self.assertEqual(index["items"][0]["topic"], first)
            short = local(binary, "skill")
            help_text = local(binary, "skill", "--help")
            self.assertIn(index["intro"], short)
            for item in index["items"]:
                shown.add(item["topic"])
                self.assertIn(item["title"], short)
                self.assertIn(item["title"], help_text)
            other = json.loads(local(binary, "skill", hidden, "--json"))
            self.assertNotIn(other["title"], short)
            self.assertNotIn(other["title"], help_text)
            self.assertIn(other["title"], local(binary, "skill", hidden, "--help"))
        self.assertEqual(shown, {f.stem for f in (ROOT / "skills/topics").glob("*.md")})

    def test_stateless_resources(self):
        def request(n, method, version="2026-07-28"):
            params = {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": version,
                    "io.modelcontextprotocol/clientCapabilities": {},
                    "io.modelcontextprotocol/clientInfo": {
                        "name": "test",
                        "version": "1",
                    },
                }
            }
            if method == "resources/read":
                params["uri"] = "nuum://skills/send"
            return (
                json.dumps(
                    {"jsonrpc": "2.0", "id": n, "method": method, "params": params}
                )
                + "\n"
            )

        data = (
            request(1, "resources/read")
            + request(2, "server/discover")
            + request(3, "resources/list", "unknown")
            + request(4, "resources/list")
        )
        for binary in ("nuum", "nuumd"):
            doc, discovery, wrong, items = map(
                json.loads, local(binary, "mcp", data=data).splitlines()
            )
            self.assertEqual(
                doc["result"]["contents"][0]["text"], local(binary, "skill", "send")
            )
            self.assertIn("2026-07-28", discovery["result"]["supportedVersions"])
            self.assertEqual(wrong["error"]["code"], -32022)
            for response in [doc, discovery, items]:
                self.assertEqual(response["result"]["resultType"], "complete")
                self.assertGreaterEqual(response["result"]["ttlMs"], 0)
                self.assertEqual(response["result"]["cacheScope"], "public")

    def test_stdio_resources(self):
        for binary in ("nuum", "nuumd"):
            index = json.loads(local(binary, "skill", "--json"))
            uri = index["items"][0]["uri"]
            requests = [
                {
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "clientInfo": {"name": "test", "version": "1"},
                    },
                },
                {"method": "notifications/initialized"},
                {"id": 2, "method": "resources/list"},
                {"id": "read", "method": "resources/read", "params": {"uri": uri}},
                {
                    "id": 4,
                    "method": "resources/read",
                    "params": {"uri": "nuum://skills/unknown"},
                },
                {"id": 5, "method": "tools/call"},
                {"id": 6, "method": "ping"},
            ]
            data = "".join(json.dumps({"jsonrpc": "2.0", **r}) + "\n" for r in requests)
            lines = local(binary, "mcp", data=data).splitlines()
            self.assertEqual(len(lines), 6)
            init, resources, doc, missing, tools, ping = map(json.loads, lines)
            self.assertEqual(init["result"]["capabilities"], {"resources": {}})
            self.assertEqual(init["result"]["instructions"], index["intro"])
            self.assertEqual(
                [r["uri"] for r in resources["result"]["resources"]],
                [i["uri"] for i in index["items"]],
            )
            self.assertEqual(doc["id"], "read")
            self.assertEqual(
                doc["result"]["contents"],
                [
                    {
                        "uri": uri,
                        "mimeType": "text/markdown",
                        "text": local(binary, "skill", index["items"][0]["topic"]),
                    }
                ],
            )
            self.assertEqual(missing["error"]["code"], -32002)
            self.assertEqual(tools["error"]["code"], -32601)
            self.assertEqual(ping["result"], {})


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
        if error is not None:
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

    def http(
        self, method, path, body=None, *, token=None, identity=None, code=200, **headers
    ):
        headers["Authorization"] = "Bearer " + (token or self.env["NUUM_TOKEN"])
        if identity:
            headers["X-Nuum-Identity"] = identity
        conn = http.client.HTTPConnection(
            self.env["NUUM_URL"].split("//")[1], timeout=6
        )
        try:
            conn.request(
                method,
                "/v1/" + path,
                json.dumps(body) if body is not None else None,
                headers,
            )
            response = conn.getresponse()
            value = json.load(response)
            self.assertEqual(
                response.status,
                code,
                (path, value.get("message") if isinstance(value, dict) else value),
            )
            return value
        finally:
            conn.close()

    def restrict(self, **manifest):
        return self.http("POST", "tokens/restrict", manifest)["token"]

    def test_space_shell(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        run("join", self.uu)
        script = """set -e -o pipefail
mkdir -p /docs/sub
echo 'draft text' >/docs/a.md
echo 'draft text' >/docs/sub/b.md
nuum search draft '/docs/**' --json | jq -r '.items[].path'
"""
        result = run("exec", data=script)
        self.assertEqual(result["stdout"], "/docs/a.md\n/docs/sub/b.md\n")
        original = run("meta", "/docs/a.md")
        rid = original["id"]
        run("meta", rid, "--set", "title=Runbook")
        run("assign", rid, "me")
        run("track", rid)
        edited = run("exec", """set -e
sed -i 's/draft/final/' /docs/a.md
nuum search final /docs/a.md
nuum search draft /docs/a.md
echo after >>/docs/a.md
""", "--request-id", "edit-1")
        self.assertEqual(edited["stdout"].count(":/docs/a.md"), 1)
        self.assertIn("final", edited["stdout"])
        self.assertNotIn("draft", edited["stdout"])
        rev = run("meta", rid)["revision"]
        self.assertEqual(len(run("history", rid)["items"]), 2)
        self.assertEqual(run("history", rid, "--revision", "1")["content"], "draft text\n")
        run("exec", "mv /docs /design")
        self.assertEqual(run("exec", "rg -n after /design/a.md")["stdout"], "2:after\n")
        meta = run("meta", self.uu + ":" + rid)
        self.assertEqual(meta["reference"], self.uu + ":/design/a.md")
        self.assertEqual(meta["assignee"], original["owner"])
        self.assertEqual(meta["trackers"], [original["owner"]])
        self.assertEqual(meta["fields"]["title"], "Runbook")
        hits = run("search", "runbook", "--assigned-to", "me", "/design/**")
        self.assertEqual(hits["items"][0]["id"], rid)
        self.assertEqual(len(run("search", "/design/*", "--ext", "md")["items"]), 1)
        self.assertEqual(len(run("search", "/design/**/*.md")["items"]), 2)
        run("exec", "cp /design/a.md /copy; rm /design/a.md")
        self.assertNotEqual(run("meta", "/copy")["id"], rid)
        run("exec", "echo other >/design/a.md")
        run("restore", rid, "--revision", str(rev), error="409")
        run("restore", rid, "--revision", "1", "--dest", "/saved")
        self.assertEqual(run("meta", "/saved")["id"], rid)
        self.assertEqual(run("exec", "cat /saved")["stdout"], "draft text\n")
        self.assertEqual(run("exec", "cat /design/a.md")["stdout"], "other\n")

    def test_resource_archive(self):
        self.call("join", self.uu, actor="a")
        self.call("exec", "mkdir /docs; echo kept >/docs/a", actor="a")
        item = self.call("archive", self.uu + ":/docs", actor="a")
        self.assertTrue(item["archived"])
        self.call("exec", "echo edit >/docs/a", actor="a", error="")
        self.call("send", "--to", "/docs/a", "--tldr", "blocked", actor="a", error="409")
        self.assertEqual(self.call("exec", "cat /docs/a", actor="a")["stdout"], "kept\n")

    def test_tree_transfers(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        run("join", self.uu)
        root = Path(self.tmp) / "source"
        root.mkdir()
        (root / "empty").mkdir()
        (root / "plain").write_bytes(b"")
        data = ("ø" * 32762 + "\r\n terminal!").encode()
        self.assertEqual(len(data), 65536)
        (root / "big").write_bytes(data)
        run("cp", "-r", str(root), ":/docs")
        self.assertEqual(len(run("search", "terminal")["items"]), 1)
        run("exec", "echo y >>/docs/big", error="65536")
        run("exec", r"printf 'a\0b' >/docs/plain", error="NUL")
        dst = Path(self.tmp) / "export"
        run("cp", "-r", ":/docs", str(dst))
        self.assertEqual((dst / "big").read_bytes(), data)
        self.assertTrue((dst / "empty").is_dir())
        for bad in (b"\xff", b"\0", data + b"!"):
            (root / "invalid").write_bytes(bad)
            run("cp", "-r", str(root), ":/reject", error="invalid")
            run("meta", "/reject", error="404")
        other = self.call("create", "space", "--title", "Copy")["id"]
        run("join", other)
        run("meta", "/", error="Select one")
        run("cp", "-r", self.uu + ":/docs", other + ":/copy")
        a = run("meta", self.uu + ":/docs/big")
        b = run("meta", other + ":/copy/big")
        self.assertNotEqual(a["id"], b["id"])
        run("cp", self.uu + ":/docs/plain", b["reference"])
        self.assertEqual(b["id"], run("meta", b["reference"])["id"])
        run("cp", "-r", other + ":/copy", other + ":/copy/x", error="itself")
        run("exec", "--space", other, "nuum meta " + a["reference"], error="")

    def test_resource_delivery(self):
        self.call("join", self.uu, actor="a")
        b = self.call("join", self.uu, actor="b")["actor_id"]
        self.call("exec", "mkdir /d; echo test >/d/a; echo test >/d/b", actor="a")
        self.call("track", "/d/**", actor="b")
        self.call("track", "/d/a", actor="b")
        script = "echo hello | nuum send --to /d/a --to /d/b --to " + b + " --tldr hi"
        first = self.call("exec", script, "--request-id", "ok", actor="a")
        self.assertEqual(first, self.call("exec", script, "--request-id", "ok", actor="a"))
        self.call("exec", "echo other >/d/b; " + script + "; exit 2", actor="a", error="")
        self.call("exec", "printf 'x' >/d/b; " + script, "--request-id", "ok", actor="a", error="409")
        post = self.call("send", "--to", "/d/a", "--to", "/d/b", "--tldr", "second", actor="a")
        self.call("exec", "mv /d/a /moved; echo fresh >/d/a", actor="a")
        self.call("untrack", "/d/**", actor="b")
        self.call("send", "--to", "/d/b", "--tldr", "late", actor="a")
        self.call("assign", "/d/b", b, actor="a")
        self.connect("b", self.uu)
        items = self.call("inbox", actor="b")["items"]
        messages = [e for e in items if e["type"] == "message"]
        self.assertEqual([e["tldr"] for e in messages], ["second", "hi"])
        self.assertEqual(self.call("read", str(messages[1]["ordinal"]), actor="b")["body"], "hello\n")
        self.assertIn("resource.assigned", [e["type"] for e in items])
        reply = self.call("send", "--reply", post["reference"], "--tldr", "ok", actor="b")
        self.assertEqual(reply["thread_id"], post["id"])
        viewed = self.call("read", reply["reference"], actor="a")
        self.assertEqual({r["reference"] for r in viewed["resources"]},
                         {self.uu + ":/moved", self.uu + ":/d/b"})

    def test_live_resource_changes(self):
        self.call("join", self.uu, actor="a")
        self.call("join", self.uu, actor="b")
        self.call("track", "/docs/**", actor="b")
        listener, _ = self.connect("b", self.uu)
        time.sleep(0.15)
        self.call("exec", "mkdir /docs; echo received >/docs/info", actor="a")
        event = json.loads(line(listener.stdout))
        self.assertEqual(event["type"], "resource.created")
        self.assertIn("/docs/info", event["tldr"])

    def test_shell_permissions(self):
        self.call("join", self.uu, actor="a")
        self.call("exec", "echo old >/f", actor="a")
        url = "spaces/" + self.uu + "/exec"
        restricted = self.restrict(identity="codex:a", spaces=[self.uu], actions=["resource.read"])
        def run(script, **extra):
            return self.http("POST", url, {"script": script, **extra}, token=restricted)

        self.assertEqual(run("cat /f")["stdout"], "old\n")
        self.assertEqual(run("echo ok >/tmp/x && cat /tmp/x", read_only=True)["stdout"], "ok\n")
        self.assertNotEqual(run("cat /tmp/x")["exit_code"], 0)
        for cmd in ["echo changed >/f", "rm /f", "mv /f /new", "nuum meta /f --set title=a",
                    "nuum send --to /f --tldr no", "nuum track /f", "cat /etc/passwd",
                    "git status", "x=curl; $x --version", "command python3", "eval 'git status'"]:
            self.assertNotEqual(run(cmd)["exit_code"], 0, cmd)
        self.assertEqual(run("cat /f")["stdout"], "old\n")
        self.http("POST", url, {"script": "cat /f"}, token=self.restrict(
            identity="codex:a", spaces=[self.uu], actions=["message.send"]), code=403)

    def test_skill_catalog(self):
        self.http("GET", "skills", token="bogus", code=401)
        self.http("GET", "skills/missing", code=404)
        index = self.http("GET", "skills", token=self.restrict())
        self.assertCountEqual(
            [item["topic"] for item in index["items"]],
            [path.stem for path in (ROOT / "skills/topics").glob("*.md")],
        )
        for item in index["items"]:
            slug = item["topic"]
            source = (ROOT / "skills/topics" / (slug + ".md")).read_text()
            document = self.http("GET", "skills/" + slug)
            self.assertEqual(document, {**item, "markdown": source})
            for binary in ("nuum", "nuumd"):
                self.assertEqual(local(binary, "skill", slug), source)
                self.assertEqual(
                    json.loads(local(binary, "skill", slug, "--json")), document
                )

    def test_restricted_management(self):
        empty = self.restrict()
        self.assertEqual(self.http("GET", "spaces", token=empty)["items"], [])
        self.assertEqual(self.http("GET", "actors", token=empty)["items"], [])
        self.http("POST", "connect", {"instance": "test"}, token=empty, code=403)
        self.http("GET", "inbox", token=empty, code=403)
        self.http("POST", "spaces", {"title": "no"}, token=empty, code=403)
        self.http("POST", "tokens/restrict", {}, token=empty, code=403)
        self.http(
            "POST", "tokens/restrict", {}, token=self.env["NUUM_ADMIN_TOKEN"], code=401
        )
        for bad in [
            {"iam": "*"},
            {"actions": ["unsupported"]},
            {"channels": ["bad"]},
            {"users": "subscribed"},
            {"spaces": "channel"},
            {"identity": None},
            {"manage": {"everything": True}},
            {"manage": [True]},
            {"expires": "2000-01-01T00:00:00Z"},
        ]:
            self.http("POST", "tokens/restrict", bad, code=422)
        manager = self.restrict(manage={"spaces": True})
        space = self.http("POST", "spaces", {"title": "Managed"}, token=manager)["id"]
        self.assertEqual(len(self.http("GET", "spaces", token=manager)["items"]), 2)
        self.http("GET", f"spaces/{space}/actors", token=manager, code=403)
        self.http(
            "POST", "channels", {"title": "No", "space": space}, token=manager, code=403
        )
        self.http("PUT", f"spaces/{space}/join", {}, token=manager, code=403)
        self.http(
            "GET", f"spaces/{space}/messages/msg-123456789012", token=manager, code=403
        )
        cm = self.restrict(manage={"channels": True}, spaces=[space])
        self.http(
            "POST", "channels", {"space": self.uu, "title": "No"}, token=cm, code=403
        )
        ch = self.http(
            "POST", "channels", {"space": space, "title": "Managed"}, token=cm
        )["id"]
        self.http("POST", f"channels/{ch}/archive", {}, token=cm)
        self.http("POST", f"spaces/{space}/archive", {}, token=manager)
        self.assertEqual(self.call("list", "actors")["items"], [])
        auto = self.restrict(
            identity="app:new",
            spaces="subscribed",
            channels="subscribed",
            manage={"spaces": True, "channels": True, "subscriptions": True},
        )
        space = self.http("POST", "spaces", {"title": "Auto"}, token=auto)["id"]
        ch = self.http(
            "POST", "channels", {"space": space, "title": "Auto"}, token=auto
        )["id"]
        joined = self.http("GET", "status", token=auto)["joined"]
        self.assertEqual(joined[0]["channels"][0]["id"], ch)
        self.http("PUT", f"spaces/{self.uu}/join", {}, token=auto, code=403)

    def test_identity_grants(self):
        identity = "cottn:agent:1234"
        token = self.restrict(
            identity=identity, name="Luca", description="Monitor", spaces=[self.uu]
        )
        self.http("GET", "status", token=token, code=404)
        self.http(
            "POST", "connect", {"spaces": [], "instance": "test"}, token=token, code=403
        )
        self.http(
            "POST",
            "connect",
            {"name": "Other", "instance": "test"},
            token=token,
            code=403,
        )
        self.http("GET", "status", token=token, identity="codex:a", code=403)
        self.http("POST", "iam", {"name": "Other"}, token=token, code=403)
        self.assertEqual(self.call("list", "actors")["items"], [])
        env = {"NUUM_TOKEN": token}
        actor = self.call("iam", "--kind", "system", actor="a", env=env)
        self.assertEqual((actor["name"], actor["description"]), ("Luca", "Monitor"))
        self.assertEqual(
            self.call("iam", env={**env, "OPENCODE_SESSION_ID": "other"})["actor_id"],
            actor["actor_id"],
        )
        self.call("iam", "--identity", "other", env=env, error="403")
        self.call("join", self.uu, env=env, error="403")
        self.call("iam", "--name", "bad", env=env, error="403")
        self.http("PATCH", "me", {"description": "bad"}, token=token, code=403)
        self.http(
            "POST",
            "iam",
            {"name": "bad"},
            token=self.restrict(identity=identity),
            code=403,
        )
        self.call("join", self.uu, "--identity", identity)
        self.assertEqual(self.call("status", env=env)["joined"][0]["id"], self.uu)
        self.call("leave", self.uu, env=env, error="403")
        self.call("iam", "--name", "New", "--identity", identity)
        self.http("GET", "status", token=token, code=409)
        self.assertEqual(self.call("iam", "--identity", identity)["name"], "New")
        legacy = {"X-Nuum-Harness": "codex", "X-Nuum-External": "legacy"}
        old = self.http("PUT", f"spaces/{self.uu}/join", {}, **legacy)
        self.assertEqual(
            self.call("iam", "--identity", "codex:legacy")["actor_id"], old["actor_id"]
        )
        self.http("GET", "status", identity="other", code=422, **legacy)

    def test_managed_subscriptions_and_direct_grants(self):
        u = self.uu
        ch = self.call("create", "channel", "--title", "Managed", "--space", u)["id"]
        self.call("join", ch, actor="a")
        b = self.http(
            "POST", "connect", {"instance": "b", "spaces": [u]}, identity="app:b"
        )["actor_id"]
        c = self.http(
            "POST", "connect", {"instance": "c", "spaces": [u]}, identity="app:c"
        )["actor_id"]
        role = {
            "identity": "codex:a",
            "spaces": "subscribed",
            "channels": "subscribed",
            "users": [b],
        }
        limited = self.restrict(**role)
        self.send(b, env={"NUUM_TOKEN": limited}, error="403")
        granted = self.restrict(**role, actions=["message.send"])
        env = {"NUUM_TOKEN": granted}
        self.send(b, env=env)
        self.send(c, env=env, error="403")
        self.call("send", "--channel", ch, "--tldr", "yes", env=env)
        self.call("leave", ch, actor="a")
        self.call("send", "--channel", ch, "--tldr", "no", env=env, error="403")
        self.assertEqual(self.call("list", "channels", env=env)["items"], [])
        self.call("leave", u, actor="a")
        self.assertEqual(self.call("list", "spaces", env=env)["items"], [])
        self.send(b, env=env, error="403")
        self.call("join", ch, actor="a")
        self.assertEqual(self.call("list", "channels", env=env)["items"][0]["id"], ch)

    def test_restricted_routing_and_copies(self):
        u = self.uu
        other = self.call("create", "space", "--title", "Hidden")["id"]

        def channel(title):
            return self.call("create", "channel", "--space", u, "--title", title)["id"]

        visible, hidden = channel("Visible"), channel("Hidden")
        self.call("join", visible, "--name", "Original", actor="a")
        self.call("join", hidden, actor="a")
        for resource in [visible, hidden, other]:
            b = self.call("join", resource, actor="b")["actor_id"]
        a = self.call("iam", actor="a")["actor_id"]
        token = self.restrict(
            identity="codex:b",
            spaces=[u],
            channels=[visible],
            users="channel",
            actions=["message.send"],
            manage={"subscriptions": True},
        )
        env = {"NUUM_TOKEN": token}
        self.assertEqual(len(self.call("list", "channels", env=env)["items"]), 1)
        self.assertEqual(len(self.call("status", env=env)["joined"]), 1)
        self.call("read", hidden, env=env, error="403")
        self.call("list", "actors", "--channel", hidden, env=env, error="403")

        def publish(ch):
            return self.call(
                "send", "--channel", ch, "--tldr", ch, actor="a", data="Body " + ch
            )["reference"]

        skipped = publish(hidden)
        ref = publish(visible)
        lease = self.http(
            "POST", "connect", {"instance": "b", "spaces": [u]}, token=token
        )["lease"]
        self.assertEqual(len(self.call("status", actor="b")["joined"]), 2)
        batch = self.http(
            "GET", "connection/events", token=token, **{"X-Nuum-Lease": lease}
        )
        self.assertEqual([x["reference"] for x in batch["events"]], [ref])
        self.assertNotIn("body_id", json.dumps(batch))
        self.assertNotIn("body", batch["events"][0])
        self.call("read", skipped, env=env, error="403")
        self.call("send", "--reply", "1", "--tldr", "allowed", env=env)
        no_users = {
            "NUUM_TOKEN": self.restrict(
                identity="codex:b", spaces="*", channels="*", actions="*"
            )
        }
        self.call("send", "--reply", "1", "--tldr", "denied", env=no_users, error="403")
        self.call(
            "send",
            "--channel",
            visible,
            "--to",
            a,
            "--tldr",
            "denied",
            env=no_users,
            error="403",
        )
        self.call("send", "--channel", visible, "--tldr", "allowed", env=no_users)
        self.call("send", u, "--to", a, "--tldr", "denied", env=no_users, error="403")
        self.call("leave", visible, actor="a")
        self.call("iam", "--name", "Renamed", actor="a")
        self.call("send", "--reply", "1", "--tldr", "denied", env=env, error="403")
        self.assertEqual(
            [x["id"] for x in self.call("list", "actors", env=env)["items"]], [b]
        )
        self.call("leave", visible, actor="b")
        narrow = {"NUUM_TOKEN": self.restrict(identity="codex:b")}
        for key in ["1", ref]:
            copy = self.call("read", key, env=narrow)
            self.assertEqual(
                (copy["sender_name"], copy["body"]), ("Original", "Body " + visible)
            )
            self.assertNotIn("body_id", copy)
        self.call("mark", "read", "--through", "1", env=narrow)
        self.http("DELETE", "connection", token=token, **{"X-Nuum-Lease": lease})
        self.http("POST", "connect", {"instance": "full"}, identity="codex:b")
        items = self.call("inbox", "--unread", actor="b")["items"]
        self.assertEqual([row["reference"] for row in items], [skipped])
        self.http(
            "POST",
            f"spaces/{u}/messages",
            {"body_id": "x", "tldr": "x", "to": [a]},
            identity="codex:b",
            code=422,
        )
        with sqlite3.connect(Path(self.tmp) / "actors" / (b + ".sqlite")) as db:
            body_id = db.execute(
                "SELECT body_id FROM inbox WHERE ordinal=1"
            ).fetchone()[0]
            self.assertEqual(len(body_id), 64)
        with sqlite3.connect(Path(self.tmp) / "nuums" / (u + ".sqlite")) as db:
            self.assertEqual(
                db.execute(
                    "SELECT body FROM event_bodies WHERE body_id=?", (body_id,)
                ).fetchone()[0],
                "Body " + visible,
            )
        for action in ["join", "leave"]:
            event = self.call(action, visible, "--body", "control body", actor="b")[
                "event"
            ]
            self.assertEqual(
                self.call("read", event, actor="b")["body"], "control body"
            )
            self.call("read", event, actor="a", error="404")

    def test_upgrade_identity_and_copies(self):
        u = self.uu
        sender = self.call("join", u, "--name", "Old name", actor="a")["actor_id"]
        manual = self.call("join", u)
        self.assertEqual(manual["identity"], manual["session"])
        recipient = manual["actor_id"]
        identity = manual["identity"]
        self.http("POST", "connect", {"instance": "fixture"}, identity=identity)
        self.send(recipient, data="original body")
        self.http("GET", "inbox", identity=identity)
        self.http("POST", "inbox/mark", {"read": True, "through": 1}, identity=identity)
        token = self.restrict(identity=identity)
        stop(self.server)
        # Restore the on-disk shapes and binding fields used by v3.
        root = Path(self.tmp)
        with sqlite3.connect(root / "registry.sqlite") as db:
            db.executescript("""
                DROP INDEX by_identity;
                ALTER TABLE agents DROP COLUMN identity;
                UPDATE agents SET harness='codex',external_id='a' WHERE external_id='codex:a';
                ALTER TABLE pending_subscriptions DROP COLUMN body;
                DROP TABLE legacy_actors;
                PRAGMA user_version=3;
            """)
        with sqlite3.connect(root / "nuums" / (u + ".sqlite")) as db:
            db.executescript("""
                ALTER TABLE event_bodies RENAME TO tmp_bodies;
                CREATE TABLE event_bodies(event_seq INTEGER PRIMARY KEY REFERENCES events(seq),body TEXT NOT NULL) STRICT;
                INSERT INTO event_bodies SELECT event_seq,body FROM tmp_bodies;
                DROP TABLE tmp_bodies;
                PRAGMA user_version=3;
            """)
        with sqlite3.connect(root / "actors" / (recipient + ".sqlite")) as db:
            db.executescript("""
                DROP INDEX inbox_reference;
                ALTER TABLE inbox DROP COLUMN body_id;
                UPDATE inbox SET envelope=json_remove(envelope,'$.sender_name');
                PRAGMA user_version=1;
            """)
        self.start_server()
        self.assertEqual(self.call("iam", "--identity", "codex:a")["actor_id"], sender)
        self.assertEqual(self.call("iam", "--session", identity)["actor_id"], recipient)
        self.call("iam", "--name", "New name", actor="a")
        env = {"NUUM_TOKEN": token}
        item = self.call("inbox", env=env)["items"][0]
        self.assertEqual((item["ordinal"], item["sender_name"]), (1, "Old name"))
        self.assertIsNotNone(item["read_at_ms"])
        self.assertEqual(self.call("read", "1", env=env)["body"], "original body")
        stop(self.server)
        self.env["NUUM_ADMIN_TOKEN"] = secrets.token_hex(32)
        self.start_server()
        self.http("GET", "status", token=token, code=401)
        self.assertEqual(
            self.call("read", "1", "--identity", identity)["sender_name"], "Old name"
        )

    def test_expiry_during_wait(self):
        result = subprocess.run(
            [BIN / "nuum", "restricted", "--identity", "app:wait", "--expires", "1s"],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=5,
            check=True,
        )
        token = result.stdout.strip()
        lease = self.http("POST", "connect", {"instance": "test"}, token=token)["lease"]
        headers = {"X-Nuum-Lease": lease}
        self.http("GET", "connection/events?wait=10", token=token, code=401, **headers)
        self.assertFalse(self.http("GET", "status", identity="app:wait")["connected"])

    def test_restricted_wrapper(self):
        parent = dict(
            self.env,
            NUUM_IDENTITY="stale",
            NUUM_SESSION_ID="old",
            CODEX_THREAD_ID="current",
        )

        def run(*args, data=""):
            return subprocess.run(
                [BIN / "nuum", "restricted", *args],
                env=parent,
                check=False,
                input=data,
                text=True,
                capture_output=True,
                timeout=5,
            )

        p = run(data='{"identity":"*","spaces":"*"}')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(p.stdout.startswith("nuum_"))
        self.assertEqual(
            self.http("GET", "spaces", token=p.stdout.strip())["items"][0]["id"],
            self.uu,
        )
        child = """import os,sys
assert os.environ["NUUM_IDENTITY"]=="app:agent"
assert "NUUM_ADMIN_TOKEN" not in os.environ and "NUUM_SESSION_ID" not in os.environ
assert os.environ["CODEX_THREAD_ID"]=="current"
assert os.environ["NUUM_TOKEN"].startswith("nuum_")
assert sys.argv[1:]==["one two","--json","$HOME"]
assert sys.stdin.read()=="child data"
sys.exit(17)"""
        p = run(
            "--identity",
            "app:agent",
            "--space",
            self.uu,
            "--users",
            "*",
            "--channel",
            "subscribed",
            "--action",
            "message.send",
            "--expires",
            "24h",
            "--",
            sys.executable,
            "-c",
            child,
            "one two",
            "--json",
            "$HOME",
            data="child data",
        )
        self.assertEqual(p.returncode, 17, p.stderr)
        self.assertEqual(p.stdout + p.stderr, "")
        self.assertNotEqual(run("--manifest", "{}", "--identity", "*").returncode, 0)
        self.assertNotEqual(run("--manifest", '{"users":[],"users":"*"}').returncode, 0)
        p = run("--manifest", '{"bad":true}', "--", sys.executable, "-c", "print(1)")
        self.assertNotEqual(p.returncode, 0)
        self.assertEqual(p.stdout, "")

    def test_restricted_revocation(self):
        token = self.restrict(identity="app:b", spaces="*")
        altered = json.loads(base64.urlsafe_b64decode(token[5:] + "=="))
        altered["c"][0]["i"] = '{"identity":"*"}'
        fake = "nuum_" + base64.urlsafe_b64encode(
            json.dumps(altered).encode()
        ).decode().rstrip("=")
        self.http("GET", "spaces", token=fake, code=401)
        lease = self.http("POST", "connect", {"instance": "test"}, token=token)["lease"]
        with ThreadPoolExecutor(1) as pool:
            waiting = pool.submit(
                self.http,
                "GET",
                "connection/events?wait=10",
                token=token,
                code=401,
                **{"X-Nuum-Lease": lease},
            )
            time.sleep(0.1)
            self.call("token", "revoke", self.token["id"])
            waiting.result(timeout=3)
        self.http("GET", "status", token=token, code=401)
        self.env["NUUM_TOKEN"] = self.call("token", "mint", "--label", "new")["token"]
        self.assertFalse(self.http("GET", "status", identity="app:b")["connected"])
        token = self.restrict(identity="app:b")
        self.call("token", "revoke-all")
        self.http("GET", "status", token=token, code=401)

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
        self.call("iam", actor="new", error="No identity")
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
        self.call("status", actor="a", error="No identity")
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

"""Run against the two compiled binaries, using only disposable loopback data."""

import base64
import http.client
import json
import os
import secrets
import shutil
import select
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import re
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

from automations import AutomationTests
from federation_tests import FederationTests
from ssh_federation import SshFederationTests
from automation_models import AutomationModels
from model_catalogue import ModelCatalogueTests
from restart_tests import CommandRetries, ConnectRestarts  # noqa: F401

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("TING_BIN", ROOT / "target/debug"))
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
            ("ting", "start", "admin"),
            ("tingd", "admin", "send"),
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
                params["uri"] = "ting://skills/send"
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
        for binary in ("ting", "tingd"):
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
        for binary in ("ting", "tingd"):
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
                    "params": {"uri": "ting://skills/unknown"},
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
            env = dict(ENV, TING_URL=url, TING_TOKEN="test-credential", TING_IDENTITY="agent:x")
            # One-shot commands retry within their budget, then fail with a safe endpoint diagnostic.
            short_env = dict(
                env,
                TING_TEST_ONE_SHOT_BUDGET_MS="500",
                TING_TEST_ONE_SHOT_BACKOFF_MS="50",
            )
            result = subprocess.run(
                [BIN / "ting", "--json", "list"],
                env=short_env,
                check=False,
                capture_output=True,
                text=True,
                timeout=7,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, "")
            self.assertIn(f"Cannot reach Ting at {url}.", result.stderr)
            self.assertIn("GET /v1/tings", result.stderr)
            self.assertIn("TING_URL", result.stderr)
            # A bound, non-listening port can time out or refuse the connection.
            self.assertRegex(
                result.stderr, r"tingd is running|Connection timed out"
            )
            self.assertNotIn("test-credential", result.stderr)
            self.assertNotIn("Retrying", result.stderr)

            # `ting connect` retries silently on startup until the outage notice
            # threshold and exits cleanly when signaled.
            proc = subprocess.Popen(
                [BIN / "ting", "--json", "connect", "--deliver", "stdout"],
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                time.sleep(0.5)
                self.assertIsNone(proc.poll())
                proc.terminate()
                out, err = proc.communicate(timeout=3)
            finally:
                stop(proc)
            self.assertEqual(proc.returncode, 0)
            self.assertEqual(out, "")
            self.assertEqual(err, "")


class Ting(FederationTests, SshFederationTests, AutomationTests, AutomationModels, ModelCatalogueTests, unittest.TestCase):
    line = staticmethod(line)
    stop = staticmethod(stop)

    def start_server(self, addr="127.0.0.1:0"):
        if addr == "127.0.0.1:0" and "TING_URL" in self.env:
            addr = self.env["TING_URL"].split("//")[1]
        self.server = subprocess.Popen(
            [
                BIN / "tingd",
                "--data-dir",
                self.tmp,
                "--listen",
                addr,
                "--idle-seconds",
                "1",
                *getattr(self, "server_args", ()),
            ],
            env=self.env,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self.addCleanup(stop, self.server)
        ready = line(self.server.stderr)
        self.assertIn("listening on", ready)
        self.env["TING_URL"] = ready.split()[-1]

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = directory.name
        self.env = dict(ENV, TING_CONFIG_DIR=str(Path(self.tmp)/"config"), TING_ADMIN_TOKEN=secrets.token_hex(32))
        self.start_server()
        self.token = self.call("token", "mint", "--label", "agent")
        self.env["TING_TOKEN"] = self.token["token"]
        self.ting_id = self.call("create", "--title", "Review")["id"]

    def call(self, *args, actor=None, data="", error=None, env=None):
        settings = self.env.copy()
        if actor:
            settings["CODEX_THREAD_ID"] = actor
        settings.update(env or {})
        cmd = [BIN / "ting", "--json", *args]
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
            return p.stderr
        self.assertEqual(p.returncode, 0, (args[:3], p.stderr))
        return json.loads(p.stdout)

    def connect(self, actor, *args, env=None, native=False):
        settings = self.env.copy()
        if actor:
            settings["CODEX_THREAD_ID"] = actor
        settings.update(env or {})
        route = [] if native else ["--deliver", "stdout"]
        p = subprocess.Popen(
            [BIN / "ting", "--json", "connect", *args, *route],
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

    def wait_for_cursor(self, actor_id, ordinal):
        with sqlite3.connect(Path(self.tmp) / "actors" / (actor_id + ".sqlite")) as db:
            for _ in range(100):
                if db.execute("SELECT delivered FROM identity").fetchone()[0] == ordinal:
                    return
                time.sleep(.025)
        self.fail("Delivery cursor did not advance")

    def send(self, recipient, summary="ping", **kw):
        return self.call(
            "send", "--in", self.ting_id, "--to", recipient, "--tldr", summary, actor="a", **kw
        )

    def signed(self, method, path, headers, body=""):
        payload = dict(method=method, path=path, headers=headers)
        if isinstance(body, (bytes, bytearray)):
            payload["body_b64"] = base64.b64encode(body).decode()
        else:
            payload["body"] = body
        proof = subprocess.check_output(
            ["node", ROOT / "tests/proof.mjs"], env=self.env, text=True,
            input=json.dumps(payload))
        return {**headers, **json.loads(proof)}

    def raw_http(
        self, method, path, body=b"", *, token=None, identity=None, code=200, sign=True, **headers
    ):
        headers["Authorization"] = "Bearer " + (token or self.env["TING_TOKEN"])
        if identity:
            headers["X-Ting-Identity"] = identity
        target = "/v1/" + path
        raw = body.encode() if isinstance(body, str) else body
        send_headers = self.signed(method, target, headers, raw) if sign else headers
        conn = http.client.HTTPConnection(
            self.env["TING_URL"].split("//")[1], timeout=6
        )
        try:
            conn.request(method, target, raw if (raw or method == "PUT") else None, send_headers)
            response = conn.getresponse()
            data = response.read()
            self.assertIn(
                response.status,
                code if isinstance(code, tuple) else (code,),
                (method, path, response.status, data),
            )
            return data, response.headers
        finally:
            conn.close()

    def http(
        self, method, path, body=None, *, token=None, identity=None, code=200, **headers
    ):
        headers["Authorization"] = "Bearer " + (token or self.env["TING_TOKEN"])
        if identity:
            headers["X-Ting-Identity"] = identity
        conn = http.client.HTTPConnection(
            self.env["TING_URL"].split("//")[1], timeout=6
        )
        try:
            conn.request(
                method,
                "/v1/" + path,
                json.dumps(body) if body is not None else None,
                self.signed(method, "/v1/" + path, headers, json.dumps(body) if body is not None else ""),
            )
            response = conn.getresponse()
            value = json.load(response)
            self.assertIn(
                response.status,
                code if isinstance(code, tuple) else (code,),
                (path, value.get("message") if isinstance(value, dict) else value),
            )
            return value
        finally:
            conn.close()

    def test_sigterm_drains_long_polls_and_exits(self):
        self.call("join", self.ting_id, actor="b")
        self.call("feed", "poll", "--wait", "0", actor="b")
        token = self.restrict(identity="codex:b", tings=[self.ting_id], actions=["message.send"])
        self.assertIsNone(self.http("GET", "feed/poll?after=0&wait=0", token=token))
        result = {}

        def poll():
            started = time.monotonic()
            result["value"] = self.http("GET", "feed/poll?after=0&wait=5", token=token)
            result["elapsed"] = time.monotonic() - started

        waiter = threading.Thread(target=poll)
        waiter.start()
        time.sleep(0.5)
        started = time.monotonic()
        self.server.send_signal(signal.SIGTERM)
        waiter.join(6)
        self.assertIsNone(result.get("value", "missing"))
        self.assertLess(result["elapsed"], 3)
        self.assertEqual(self.server.wait(timeout=5), 0)
        self.assertLess(time.monotonic() - started, 3)
        self.assertIn("shutting down", self.server.stderr.read().decode())
        # The data directory lock is released for the next process.
        self.start_server()
        self.assertIsNone(self.http("GET", "feed/poll?after=0&wait=0", token=token))

    def restrict(self, **manifest):
        return self.http("POST", "tokens/restrict", manifest)["token"]

    def structured(self):
        self.call("join", self.ting_id, actor="a")
        folder = Path(self.tmp) / "structure"
        files = {
            "root.yaml": """
projects/:
  "{slug}/": {$use: project}
knowledge/: {$use: knowledge}
open/: {$additional: true}
data.json: {$format: json, $schema: schemas/status.json}
data.yaml: {$format: yaml, $schema: schemas/status.json}
""",
            "patterns.yaml": "slug: '[a-z0-9]+(-[a-z0-9]+)*'\nissue-id: 'ISS-\\d{4,}'\n",
            "project.yaml": """
$purpose: A project.
README.md: {$presence: required, $format: markdown}
design/: {$presence: required}
issues/: {$presence: recommended, $use: issues}
knowledge/: {$use: knowledge}
assets/: {$additional: true}
""",
            "issues.yaml": '"{issue-id}-{slug}/": {$use: issue}',
            "issue.yaml": """
$addressable: true
$usage: Send to this folder.
issue.md: {$format: markdown, $frontmatter: schemas/article.yaml, $presence: required}
""",
            "knowledge.yaml": """
index.md: {$format: markdown, $presence: recommended}
"{slug}.md": {$use: article}
"{slug}/": {$use: knowledge}
""",
            "article.yaml": """
$kind: file
$format: markdown
$frontmatter: schemas/article.yaml
$addressable: true
""",
            "unbound.yaml": "{}",
            "schemas/article.yaml": """
type: object
required: [title, status]
properties:
  title: {type: string}
  status: {enum: [open, closed]}
""",
            "schemas/status.json": '{"$ref":"article.yaml"}',
            "templates/project/software/template.yaml": """
description: Start software
default: true
parameters:
  name: {type: string, required: true, example: BashKit}
  stage: {enum: [alpha, beta], default: alpha}
  slug: {type: string, default: readme}
""",
            "templates/project/software/content/README.md": "# {{name}} ({{stage}})\n",
            "templates/project/software/content/assets/{{slug}}.txt": "test",
            "templates/project/software/content/assets/static.txt": "static",
            "templates/project/software/content/assets/blob": b"\0{{missing}}\xff",
            "templates/project/basic/template.yaml": "description: Minimal",
            "templates/project/basic/content/README.md": "basic",
            "templates/article/tutorial/template.yaml": """
description: Article
parameters:
  title: {type: string, required: true, example: Login}
""",
            "templates/article/tutorial/content.md": "---\ntitle: {{title}}\nstatus: open\n---\n",
        }
        for rel, data in files.items():
            file = folder / rel
            file.parent.mkdir(exist_ok=True, parents=True)
            file.write_bytes(data if isinstance(data, bytes) else data.encode())
        for name in ["software", "basic"]:
            (folder / f"templates/project/{name}/content/design").mkdir()
        self.call("exec", "mkdir /.config", actor="a")
        self.call("cp", "-r", str(folder), ":/.config/", actor="a")
        return lambda *args, **kw: self.call(*args, actor="a", **kw)

    def test_overview(self):
        self.call("join", self.ting_id, actor="a")
        empty = self.text("overview", actor="a")
        self.assertIn(self.ting_id, empty.stdout)
        self.assertIn("No declared structure", empty.stdout)
        self.assertIn("/  empty", empty.stdout)
        self.call("update", self.ting_id, "--slug", "review", "--description", "Shared research",
                  "--welcome", "Start with the guide", actor="a")
        self.shell("""set -e
mkdir -p /plans /empty /.secret /.config/scripts/bin
echo secret > /.secret/private
echo old > /plans/old.md
cat > /.config/scripts/bin/issues <<'EOF'
# List issues
#
# issues inbox [project]    Show suggested work
echo BODY
EOF""")
        self.shell("echo X >/plans/a; echo Y >/plans/b; echo Z >'/plans/c d'")
        before = self.call("history", "current", actor="a")
        out = self.call("overview", "--in", "review", actor="a")
        self.assertEqual((out["ting"], out["current"]), (self.ting_id, before["current"]))
        self.assertIsNone(out["rules"])
        self.assertFalse(out["truncated"])
        self.assertEqual(out["commands"][0]["command"], "issues")
        plans = next(d for d in out["directories"] if d["path"] == "/plans")
        self.assertEqual(plans["files"], 4)
        self.assertEqual(plans["latest"], ["a", "b", "c d"])
        self.assertEqual(json.loads(self.shell("ting --json overview", read_only=True)["stdout"]), out)
        text = self.text("overview", actor="a", env={"TING_IN": "review"}).stdout
        self.assertEqual(self.shell("ting overview", read_only=True)["stdout"], text)
        for s in ["review · v", "Shared research", "Start with the guide", "issues inbox",
                  "plans/  4", "empty/  empty", "… +1"]:
            self.assertIn(s, text)
        for s in [".secret", "private", "old.md", "BODY", ".config", "tmp/"]:
            self.assertNotIn(s, text)
        self.assertEqual(self.call("history", "current", actor="a"), before)
        token = self.restrict(identity="codex:a", tings=[self.ting_id], actions=["message.send"])
        self.http("POST", f"tings/{self.ting_id}/resources", {"op":"overview"}, token=token, code=403)
        staged = self.shell("mv /plans /new; rm -r /empty; ting overview")
        self.assertIn("new/  4", staged["stdout"])
        self.assertNotIn("plans/", staged["stdout"])
        self.assertNotIn("empty/", staged["stdout"])

    def test_overview_rules(self):
        run = self.structured()
        out = run("overview")
        self.assertNotIn("unbound", json.dumps(out))
        rows = out["rules"]["entries"]
        self.assertIn("<knowledge>/{slug}/", [p for r in rows for p in r["paths"]])
        text = self.text("overview", actor="a").stdout
        for s in ["/projects/{slug}/", "<issue>/issue.md", "status open | closed", "required"]:
            self.assertIn(s, text)
        self.assertIn("/  empty", text)
        self.assertNotIn("template", text)
        self.assertEqual(out, run("overview"))

    def test_overview_shared_type_and_overrides(self):
        self.call("join", self.ting_id, actor="a")
        self.shell("""set -e
mkdir -p /.config/structure /alpha /beta
cat > /.config/structure/root.yaml <<'EOF'
$usage: Check workflow state.
alpha/: {$use: project}
beta/: {$use: project}
archive/: {$use: project, $purpose: Previous projects}
EOF
cat > /.config/structure/project.yaml <<'EOF'
$purpose: Current project
issue.md: {$format: markdown, $workflows: [task]}
EOF""")
        out = self.call("overview", actor="a")
        rules = out["rules"]["entries"]
        self.assertEqual([r["paths"] for r in rules if r["type"] == "project"],
                         [["/alpha/", "/beta/"], ["/archive/"]])
        self.assertEqual([r["purpose"] for r in rules[:2]], ["Current project", "Previous projects"])
        self.assertEqual(rules[2]["workflows"], ["task"])
        text = self.text("overview", actor="a").stdout
        self.assertEqual(text.count("<project>/issue.md"), 1)
        self.assertIn("Check workflow state.", text)
        self.assertNotIn("archive", text.split("Visible tree")[-1])

    def test_overview_limits(self):
        self.call("join", self.ting_id, actor="a")
        self.shell("mkdir -p /a/b/c/d; echo test >/a/b/c/d/hidden")
        out = self.call("overview", actor="a")
        self.assertTrue(out["truncated"])
        self.assertEqual(out["directories"][-1]["omitted_folders"], 1)
        self.assertNotIn("hidden", json.dumps(out))
        self.shell("mkdir " + " ".join(f"/project-{i:03}" for i in range(100)))
        out = self.call("overview", actor="a")
        self.assertEqual(len(out["directories"]), 40)
        self.assertEqual(out["directories"][0]["omitted_folders"], 62)
        self.assertTrue(out["truncated"])

    def test_structure_guides(self):
        """Run embedded authoring examples in a disposable ting, never a host shell."""
        import re
        import shlex

        def run(*args, **kwargs):
            return self.call(*args, actor="a", **kwargs)

        run("join", self.ting_id)
        self.assertFalse(run("structure")["defined"])

        def examples(topic):
            guide = local("ting", "skill", topic)
            return re.findall(r"^ting exec << 'TING'\n(.*?)^TING$", guide, re.M | re.S)

        for topic, count in [("structure-rules", 2), ("structure-templates", 1)]:
            scripts = examples(topic)
            self.assertEqual(len(scripts), count)
            for script in scripts:
                result = run("exec", data=script)
                self.assertIn("Structure valid", result["stdout"])
                self.assertIn("version", result)
        self.assertEqual(run("structure", "/status.json", "--schema")["required"],
                         ["title", "status"])
        guide = local("ting", "skill", "structure-templates")
        commands = [shlex.split(line) for line in guide.splitlines()
                    if line.startswith("ting structure create ")]
        self.assertEqual(len(commands), 3)
        for command in commands:
            result = run(*command[1:])
            self.assertEqual("version" in result, "--dry-run" not in command)
        project = "/projects/bashkit"
        self.assertTrue(run("structure", project + "/design")["exists"])
        self.assertTrue(run("structure", project + "/channels/general.ch")["addressable"])
        self.assertEqual(run("structure", project + "/knowledge/setup.md")["type"], "article")
        for title in ['Fix "login": retry', "123"]:
            preview = run("structure", "create", "article", "/knowledge/title.md",
                          "--template", "tutorial", "--title", title, "--dry-run")
            self.assertIn(title, preview["paths"][-1]["content"])
        issue, = examples("structure")
        self.assertIn("version", run("exec", data=issue))
        self.assertEqual(len(run("messages")["items"]), 1)
        folder = project + "/issues/ISS-0042-login"
        self.assertEqual(run("workflow", "list")["items"][0]["path"], folder)
        self.assertEqual(run("structure", folder)["workflows"], ["task"])
        self.assertEqual(run("structure", folder + "/issue.md")["workflows"], [])
        self.assertFalse(run("structure", folder + "/issue.md")["addressable"])
        self.assertTrue(run("structure", "validate")["valid"])

    def test_structure_catalog(self):
        run = self.structured()
        listing = run("structure", "--in", self.ting_id)
        types = {t["name"]: t for t in listing["types"]}
        self.assertEqual(sorted(types), ["article", "issue", "issues", "knowledge", "project"])
        self.assertEqual(listing["unbound"][0]["name"], "unbound")
        self.assertTrue(any("recursive" in s for s in types["knowledge"]["bindings"]))
        self.assertEqual(types["project"]["bindings"], ["/projects/{slug}/"])
        self.assertEqual([t["default"] for t in types["project"]["templates"]], [False, True])
        self.assertEqual(len(run("structure", "templates")["types"]), 2)
        self.assertEqual(run("structure", "templates", "project")["types"], [types["project"]])
        info = run("structure", "template", "project/software")
        self.assertIn("--dry-run", info["preview"])
        self.assertEqual(info["parameters"]["name"]["example"], "BashKit")
        self.assertIn("design/", info["paths"])
        root = run("structure", self.ting_id + ":/")
        self.assertIn("projects/", [c["matched"] for c in root["children"]])
        issue = run("structure", "/projects/bash/issues/ISS-0042-new-thing")
        self.assertFalse(issue["exists"])
        self.assertEqual(issue["values"], {"slug":"new-thing", "issue-id":"ISS-0042"})
        self.assertTrue(issue["addressable"])
        self.assertFalse(issue["children"][0]["addressable"])
        schema = run("structure", "type", "article", "--schema")
        self.assertEqual(schema["required"], ["title", "status"])
        self.assertEqual(run("structure", "/knowledge/one/two/login.md", "--schema"), schema)
        run("structure", "/projects/bash/issues/oops", error="ISS-")
        self.assertTrue(run("structure", "validate")["valid"])
        raw = local("ting", "structure", "--help")
        self.assertIn("validate", raw)

    def test_structure_preview_suggestion(self):
        import shlex
        run = self.structured()

        def check_preview(prefix):
            command = run("structure", "template", "article/tutorial")["preview"]
            args = shlex.split(command)
            self.assertTrue(args[4].startswith(prefix), command)
            self.assertTrue(run(*args[1:])["dry_run"])

        # A generated project name alone cannot satisfy its required siblings.
        check_preview("/knowledge/")
        run("exec", "sed -i '/^knowledge/d' /.config/structure/root.yaml")
        self.assertNotIn("preview", run("structure", "template", "article/tutorial"))
        run("structure", "create", "project", "/projects/cloud", "--template", "basic")
        check_preview("/projects/cloud/knowledge/")

    def test_structure_create(self):
        run = self.structured()
        create = ("structure", "create", "project", "/projects/bashkit")
        before = run("history", "current")
        preview = run(*create, "--dry-run")
        self.assertEqual(preview["examples"], ["name"])
        self.assertIn("# BashKit (alpha)\n", [p.get("content") for p in preview["paths"]])
        self.assertEqual(run("history", "current"), before)
        run(*create, error="--name")
        run(*create, "--name", "--dry-run", error="--name")
        self.assertEqual(run("history", "current"), before)
        for key, value, err in [
            ("stage", "wrong", "beta"), ("slug", "../escape", "segment"),
            ("slug", "static", "collides"), ("oops", "x", "Unknown")
        ]:
            run(*create, "--name", "hello", "--"+key, value, error=err)
        result = run(*create, "--name", "BashKit", "--stage=beta", "--in", self.ting_id)
        self.assertEqual(result["template"], "project/software")
        self.assertEqual(result["findings"][0]["severity"], "recommended")
        self.assertEqual(run("exec", "cat /projects/bashkit/README.md")["stdout"], "# BashKit (beta)\n")
        self.assertEqual(run("meta", "/projects/bashkit/design")["revision"], result["version"])
        dest = Path(self.tmp)/"binary"
        run("cp", ":/projects/bashkit/assets/blob", str(dest))
        self.assertEqual(dest.read_bytes(), b"\0{{missing}}\xff")
        run(*create, "--name", "x", error="already exists")
        run("structure", "create", "project", "/projects/two", "--template", "basic")
        article = ("structure", "create", "article")
        run(*article, "/knowledge/index.md", "--template", "tutorial", "--title", "T", error="Does not accept")
        run(*article, "/knowledge/t.md", "--title", "T", error="--template tutorial")
        run(*article, "/knowledge/t.md", "--template", "tutorial", "--title", "123", error="string")
        run(*article, "/knowledge/a/b/t.md", "--template", "tutorial", "--title", "Topic")
        self.assertTrue(run("structure", "/knowledge/a/b/t.md")["exists"])
        shell = run("exec", "set -e\nting structure create project /projects/new --name New\nting structure validate\ncat /projects/new/README.md")
        self.assertIn("# New (alpha)", shell["stdout"])

    def test_structure_recovery(self):
        import shlex
        run = self.structured()
        script = """echo provisional
mkdir -p /projects/bashkit/issues/ISS-42-sync /projects/bashkit/issues/ISS-0044-login
echo bad > /projects/bashkit/issues/ISS-0044-login/oops; echo bad > /bad
echo '{}' > /data.json
echo 'status: wrong' > /data.yaml
ting send --to /projects/bashkit/issues/ISS-0044-login --tldr staged >/tmp/msg
"""
        before = run("history", "current")
        message = "It's $HOME 'quoted'"
        for args, data in [([], script), ([script], "")]:
            report = json.loads(run("exec", *args, "--message", message, data=data, error="Nothing committed"))
            self.assertFalse(report["committed"])
            self.assertEqual(report["stdout"], "provisional\n")
            self.assertEqual(run("history", "current"), before)
            findings = report["findings"]
            self.assertGreaterEqual(len(findings), 8)
            self.assertIn("/status", [f.get("field") for f in findings])
            self.assertIn("issue.md", report["message"])
            self.assertIn("ISS-", report["message"])
            recovery = report["recovery"]
            path = Path(recovery["path"])
            self.addCleanup(path.unlink, missing_ok=True)
            self.assertEqual(path.parent, Path("/tmp"))
            self.assertEqual(path.read_text(), script)
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertEqual(shlex.split(recovery["command"]), ["ting", "exec", "--in", self.ting_id, "--message="+message, "<", str(path)])
        self.assertEqual(run("messages")["items"], [])

    def test_structure_recovery_with_slug_warning(self):
        run = self.structured()
        self.call("update", self.ting_id, "--slug", "review")
        self.call("update", "review", "--slug", "final")
        self.assertEqual(run("structure", "final:/projects")["path"], "/projects")
        script = "set -e; ting structure review:/projects; echo bad > /unexpected"
        report = json.loads(run("exec", "--in", "final", script, error="Nothing committed"))
        saved = Path(report["recovery"]["path"])
        self.addCleanup(saved.unlink, missing_ok=True)
        self.assertIn("'review' is deprecated. Use 'final'", report["stderr"])
        self.assertIn("/projects", report["stdout"])
        self.assertIn("/unexpected", report["message"])
        self.assertEqual(saved.read_text(), script)

    def test_structure_messages(self):
        run = self.structured()
        _, b = self.connect("b", self.ting_id)
        run("exec", "mkdir -p /open/deep; echo x > /open/deep/file")
        self.send(b)
        self.send("/open/deep/file", error="addressable")
        self.send("/", error="addressable")
        create = ("structure", "create", "article", "/knowledge/a.md")
        run(*create, "--template", "tutorial", "--title", "Hello")
        rid = run("meta", "/knowledge/a.md")["id"]
        msg = self.send(rid)
        self.call("exec", "sed -i 's/true/false/' /.config/structure/article.yaml", actor="b")
        self.send(rid, error="addressable")
        self.call("send", "--reply", msg["reference"], "--tldr", "blocked", actor="b", error="addressable")
        self.call("exec", "sed -i 's/false/true/' /.config/structure/article.yaml", actor="b")
        rejected = json.loads(run("exec", "ting send --to /knowledge/a.md --tldr moved; mv /knowledge/a.md /open/a.md", error="/open/a.md"))
        Path(rejected["recovery"]["path"]).unlink()
        self.assertEqual(run("meta", rid)["path"], "/knowledge/a.md")

    def test_structure_workflow_targets(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        run("join", self.ting_id)
        result = run("exec", """set -e
mkdir -p /.config/structure /board /open
cat > /.config/structure/root.yaml <<'YAML'
board/:
  $workflows: [task]
  note: {$addressable: true}
  item: {$use: brief}
  locked: {$use: brief, $workflows: []}
  extra: {$use: plain, $workflows: [task]}
open/: {$additional: true}
YAML
echo '$kind: file' > /.config/structure/plain.yaml
cat > /.config/structure/brief.yaml <<'YAML'
$kind: file
$workflows: [task]
YAML
echo x > /board/note
echo x > /open/anything
""")
        self.assertEqual(result["exit_code"], 0, result)
        self.assertEqual(run("structure", "type", "brief")["workflows"], ["task"])
        board = run("structure", "/board")
        self.assertEqual(board["workflows"], ["task"])
        self.assertEqual({c["matched"]: c["workflows"] for c in board["children"]},
                         {"note": [], "item": ["task"], "locked": [], "extra": ["task"]})
        self.assertIn("Workflows  task", run("exec", "ting structure /board")["stdout"])
        self.assertEqual(run("structure", "/open/anything")["workflows"], [])
        run("workflow", "start", "/open/anything", error="$workflows")
        self.send("/board/note")
        rid = run("meta", "/board/note")["id"]
        denial = json.loads(run("workflow", "start", rid, "--state", "completed", error="$workflows"))
        finding, = denial["findings"]
        self.assertEqual(finding["path"], "/board/note")
        self.assertEqual(finding["actual"], "task")
        self.assertEqual(finding["expected"], [])
        self.assertIn("/board", finding["suggestion"])
        denial = json.loads(run("workflow", "create", "/board/locked", data="x", error="$workflows"))
        self.assertIn("root.yaml#board/locked", denial["findings"][0]["source"])
        self.assertFalse(run("structure", "/board/locked")["exists"])
        self.send("/board", error="addressable")
        unknown = self.http("POST", f"tings/{self.ting_id}/resources", {
            "op": "workflow", "query": {"kind": "start", "target": "/board", "type": "taks"}
        }, identity="codex:a", code=422)
        self.assertIn("Expected workflow type task", unknown["message"])
        run("workflow", "start", board["id"], "--type", "task")
        for name in ["item", "extra"]:
            run("workflow", "create", "/board/" + name, data="brief")
        self.assertEqual(len(run("workflow", "list", "--all")["items"]), 3)

    def test_structure_workflow_transactions(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        run("join", self.ting_id)
        root = "/.config/structure/root.yaml"
        run("exec", f"""set -e
mkdir -p /.config/structure
echo 'a: {{$workflows: [task]}}
b: {{$addressable: true}}' > {root}
echo content > /a
""")
        before = run("history", "current")
        for script in [
            "ting workflow start /a; mv /a /b; ting send --to /b --tldr provisional",
            f"ting workflow start /a; echo 'a: {{}}' > {root}",
            "echo x | ting workflow create /b --state cancelled; echo changed > /a",
            "id=$(echo x | ting --json workflow create /b | jq -r .id); "
            'ting workflow update "$id" --state completed',
        ]:
            with self.subTest(script=script):
                rejection = self.http("POST", f"tings/{self.ting_id}/exec",
                                      {"script": "set -e\n" + script}, identity="codex:a", code=422)
                self.assertIn("$workflows", rejection["message"])
                self.assertEqual(run("history", "current"), before)
                self.assertEqual(run("workflow", "list", "--all")["items"], [])
                self.assertEqual(run("messages")["items"], [])
        run("exec", "mv /a /b")
        run("exec", "set -e; ting workflow start /b; mv /b /a")
        task, = run("workflow", "list")["items"]
        self.assertEqual(task["path"], "/a")
        run("exec", f"echo 'a: {{}}' > {root}")
        self.assertTrue(run("structure", "validate")["valid"])
        run("workflow", "claim", task["id"])
        run("workflow", "update", task["id"], "--state", "completed")
        run("workflow", "start", "/a", error="$workflows")

    def test_structure_permissions_and_migration(self):
        run = self.structured()
        action = f"tings/{self.ting_id}/resources"
        reader = self.restrict(identity="codex:a", tings=[self.ting_id], actions=["resource.read"])
        query = {"op": "structure", "query": {"kind": "create", "name": "project",
                 "target": "/projects/one", "template": "basic", "dry_run": True}}
        self.assertTrue(self.http("POST", action, query, token=reader)["dry_run"])
        query["query"]["dry_run"] = False
        self.http("POST", action, query, token=reader, code=422)
        self.assertFalse(run("structure", "/projects/one")["exists"])
        original = run("exec", """echo '{"title":"A","status":"open"}' >/data.json""")
        script = """set -e
echo '{}' >/data.json
if ting structure validate; then exit 9; fi
echo '{"title":"B","status":"closed"}' >/data.json
ting structure validate
"""
        result = run("exec", script)
        self.assertIn("Missing /title", result["stderr"])
        self.assertIn("Structure valid", result["stdout"])
        schema = "/.config/structure/schemas/status.json"
        script = f"""set -e
echo '{{"type":"integer"}}' >{schema}
echo 42 >/data.json
"""
        run("exec", script)
        run("restore", "/data.json", "--revision", str(original["version"]), error="integer")
        self.assertEqual(run("exec", "cat /data.json")["stdout"], "42\n")
        self.assertTrue(run("structure", "validate")["valid"])
        stop(self.server)
        self.start_server()
        run("cp", "-", ":/data.json", data="false", error="integer")
        self.assertEqual(run("structure", "/data.json", "--schema"), {"type": "integer"})

    def test_structure_plain_output(self):
        run = self.structured()
        def plain(*args):
            return subprocess.run([BIN / "ting", *args], env=dict(self.env, CODEX_THREAD_ID="a"),
                                  capture_output=True, text=True, input="", timeout=8)
        self.assertIn("software (default)", plain("structure").stdout)
        self.assertIn("Example", plain("structure", "template", "project/software").stdout)
        self.assertIn("ISS-", plain("structure", "type", "issues").stdout)
        self.assertIn("No messages", plain("structure", "/data.json").stdout)
        result = plain("exec", "echo keep; mkdir -p /projects/a/issues/ISS-42-a /projects/a/issues/ISS-43-b")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "keep\n")
        self.assertIn("Provisional shell output", result.stderr)
        self.assertIn("Nothing committed. No messages sent.", result.stderr)
        self.assertNotIn("error[", result.stderr)
        for part in ["ISS-42-a", "ISS-43-b", "ISS-0000-a", "Contents unchecked", "README.md"]:
            self.assertIn(part, result.stderr)
        self.assertEqual(result.stderr.count("issue-id ="), 1)
        saved = Path(result.stderr.split()[-1])
        self.addCleanup(saved.unlink, missing_ok=True)
        self.assertIn(f"ting exec --in {self.ting_id} < {saved}", result.stderr)
        self.assertFalse(run("structure", "/projects/a")["exists"])


    def test_structure_template_validation(self):
        run = self.structured()
        base = "/.config/structure/templates/project/"
        for script, expected in [
            ("echo 'default: true' > basic/template.yaml", "already default"),
            ("echo '{{undeclared}}' > basic/content/README.md", "Undeclared"),
            ("rm -r basic/content/design", "design"),
            ("sed -i 's/example: BashKit/example: 42/' software/template.yaml", "example"),
            ("sed -i 's/default: alpha/default: broken/' software/template.yaml", "default"),
            ("echo x > basic/content/extra.txt", "extra.txt"),
        ]:
            with self.subTest(script=script):
                report = self.http("POST", f"tings/{self.ting_id}/exec", {"script":f"cd {base}; {script}"}, identity="codex:a", code=422)
                self.assertIn(expected, report["message"])
                self.assertIn(base, report["message"])
        run("cp", "-", ":/data.json", data='{"status":"open","title":"T"}')
        run("cp", "-", ":/data.json", data="{}", error="title")
        run("cp", ":/data.json", ":/oops", error="Unexpected")
        self.assertTrue(run("structure", "validate")["valid"])


    def test_workflow_board(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)
        a = run("join", self.ting_id)["actor_id"]
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        result = run("exec", """set -e
mkdir /tasks
echo first | ting workflow create /tasks/a.md
ting workflow create /tasks/b.md <<'TASK'
second
TASK
ting --json workflow list '/tasks/**' --unassigned | jq '.items | length'
""")
        self.assertEqual(result["exit_code"], 0, result)
        self.assertEqual(result["stdout"].splitlines()[-1], "2")
        self.assertEqual(run("exec", "cat /tasks/*.md")["stdout"], "first\nsecond\n")
        board = run("workflow", "list", self.ting_id + ":/tasks/**", "--unassigned")["items"]
        self.assertEqual([w["state"] for w in board], ["pending", "pending"])
        task = board[0]["id"]
        run("workflow", "create", board[0]["path"], data="replace", error="409")
        run("workflow", "start", board[0]["resource"], "--state", "completed", error=task)
        run("workflow", "update", task, "--state", "in-progress", error="assignee")
        run("workflow", "update", task, "--assign", "none:me", "--state", "pending:in_progress",
            "--description", "Review")
        run("workflow", "update", task, "--assign", "me:" + b, "--state", "pending:completed",
            "--description", "Oops", error="state=in-progress")
        run("workflow", "update", task, "--assign", "none:me", "--state", "completed", error=a)
        actual = run("workflow", "show", board[0]["reference"])
        self.assertEqual((actual["assignee"], actual["description"]), (a, "Review"))
        run("workflow", "update", task, "--assign", "me:none", "--state", "pending", "--description", "")
        self.assertIsNone(run("workflow", "show", task)["description"])
        run("workflow", "claim", task)
        run("workflow", "claim", task, error="409")
        run("exec", "rm /tasks/a.md", error=task)
        run("archive", "/tasks", error="409")
        run("exec", "mv /tasks/a.md /file")
        self.assertEqual(run("workflow", "show", task)["path"], "/file")
        self.assertEqual(run("workflow", "list", "--assigned-to", "me")["items"][0]["id"], task)
        run("workflow", "update", task, "--assign", "me:me", "--state", "in-progress:completed")
        self.assertIsNone(run("meta", "/file")["workflow"])
        run("workflow", "start", "/file", "--state", "cancelled")
        run("workflow", "update", task, "--state", "pending", error="409")
        self.assertEqual(len(run("workflow", "list", "/file", "--all")["items"]), 2)
        self.assertEqual(len(run("workflow", "list", "--state", "completed")["items"]), 1)
        run("exec", "rm /file")
        self.assertEqual(run("workflow", "show", task)["resource"], board[0]["resource"])
        self.assertEqual(run("workflow", "start", "/tasks", "--claim")["state"], "in-progress")
        run("workflow", "start", "/missing", error="404")
        run("workflow", "create", "/bad", "--state", "in-progress", error="assignee")
        run("meta", "/bad", error="404")
        run("workflow", "create", "/tmp/bad", error="stored resource")
        run("workflow", "create", "/big", data="x" * 65537, error="65536")
        run("workflow", "create", "/bin", data="\0", error="NUL")
        run("exec", "ting workflow create /rollback; exit 1", error="")
        run("meta", "/rollback", error="404")
        created = run("workflow", "create", "/fresh", "--assign", "me", data="from host\n")
        self.assertEqual((created["state"], created["assignee"]), ("pending", a))
        self.assertEqual(run("exec", "cat /fresh")["stdout"], "from host\n")
        self.call("workflow", "claim", created["id"], actor="b", error="409")
        run("workflow", "claim", created["id"])

    def test_workflow_permissions_and_transactions(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        path = f"tings/{self.ting_id}/resources"
        role = {"identity":"codex:a", "tings":[self.ting_id]}
        reader = self.restrict(**role, actions=["resource.read"])
        writer = self.restrict(**role, actions=["resource.read","resource.write"])
        sender = self.restrict(**role, actions=["message.send"])
        command = {"op":"workflow", "query":{"kind":"create", "target":"/doc", "assign":b}}
        self.http("POST", path, command, token=sender, code=403)
        self.http("POST", path, command, token=reader, code=422)
        self.http("POST", path, command, token=writer, code=403)
        self.call("meta","/doc",actor="a", error="404")
        def create():
            return self.http("POST", path, command, identity="codex:a",
                             **{"Idempotency-Key":"workflow-create"})
        task = create()
        self.assertEqual(create(), task)
        w = task["id"]
        show = {"op":"workflow","query":{"kind":"show","id":w}}
        self.assertIsNone(self.http("POST",path,show,token=reader)["assignee"])
        for script, read_only, error in [
            (f"ting workflow update {w} --state cancelled", True, "Read-only"),
            (f"set -e; echo oops >/doc; ting workflow update {w} --assign me:me --state completed",
             False, "guard failed"),
        ]:
            result = self.http("POST", f"tings/{self.ting_id}/exec",
                               {"script": script, "read_only": read_only}, identity="codex:a")
            self.assertNotEqual(result["exit_code"], 0)
            self.assertIn(error, result["stderr"])
        self.assertEqual(self.call("exec","cat /doc",actor="a")["stdout"], "")
        script = f"""set -e
ting workflow update {w} --assign none
ting send --to /doc --tldr gap
ting workflow update {w} --assign none:{b}
ting send --to /doc --tldr during
ting workflow update {w} --state cancelled
ting workflow start /doc --claim
ting --json workflow list --assigned-to me | jq -r '.items[].state'
"""
        result = self.call("exec",script,actor="a")
        self.assertEqual(result["stdout"].splitlines()[-1], "in-progress")
        self.assertEqual(self.call("history","current",actor="a")["current"], task["version"])
        with sqlite3.connect(Path(self.tmp) / "tings" / (self.ting_id + ".sqlite")) as db:
            db.execute("UPDATE events SET created_ms=0")
        restricted = self.restrict(identity="codex:b",tings=[self.ting_id],actions=["message.send"])
        self.assertIsNone(self.http("GET","feed/poll?after=0&wait=0",token=restricted))
        rows = self.call("feed","poll","--wait","0",actor="b")["events"]
        self.assertEqual([e["type"] for e in rows], ["workflow.started","workflow.updated",
            "workflow.updated","message","workflow.cancelled"])
        self.assertEqual(rows[3]["tldr"], "during")

    def test_workflow_races(self):
        self.call("join", self.ting_id, actor="a")
        self.call("exec", "echo review >/doc", actor="a")
        path = f"tings/{self.ting_id}/resources"
        def race(query):
            def attempt(i):
                result = self.http("POST", path, {"op":"workflow","query":query},
                                   identity="codex:a", code=(200, 409))
                return result
            with ThreadPoolExecutor(8) as pool:
                responses = list(pool.map(attempt, range(16)))
            winners = [r for r in responses if "id" in r]
            self.assertEqual(len(winners), 1)
            for r in responses:
                if "error" in r:
                    self.assertIn(winners[0]["id"], r["message"])
            return winners[0]
        w = race({"kind":"start","target":"/doc"})
        self.assertEqual(race({"kind":"claim","id":w["id"]})["state"], "in-progress")

    def test_workflow_system_delivery(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)
        run("join", self.ting_id)
        b, c = [self.call("join", self.ting_id, actor=i)["actor_id"] for i in ("b","c")]
        w = run("workflow", "create", "/doc", "--assign", b)
        task = w["id"]
        sub = self.call("feed", "subscribe", "/doc", actor="b")
        self.send("/doc", "before", data="body")
        self.call("feed", "unsubscribe", sub["id"], actor="b")
        run("exec", "mv /doc /new")
        run("workflow", "update", task, "--assign", c)
        self.send("/new", "after")
        run("workflow", "update", task, "--state", "completed")
        self.send("/new", "unrelated")
        # Both actors have been offline for the entire lifecycle.
        left, right = [self.call("feed", "poll", "--wait", "0", actor=i)["events"] for i in ("b","c")]
        self.assertEqual([e["type"] for e in left],
                         ["workflow.started","message","resource.moved","workflow.updated"])
        self.assertEqual([e["type"] for e in right],
                         ["workflow.updated","message","workflow.completed"])
        self.assertEqual(left[-1]["id"], right[0]["id"])
        done = right[-1]["workflow"]
        self.assertEqual((done["id"], done["state"]), (task, "completed"))
        self.assertEqual((done["assignee"], done["description"]), (c, None))
        for actor, events in [("b",left),("c",right)]:
            self.assertEqual(self.call("feed","subscriptions",actor=actor)["items"], [])
            for event in events:
                info = self.call("feed","show",str(event["ordinal"]),"--subscriptions",actor=actor)
                self.assertFalse(info["direct"])
                system = info["subscriptions"][-1]
                self.assertEqual((system["id"],system["workflows"]), ("system",[task]))
                if event["tldr"]=="before":
                    self.assertEqual(info["subscriptions"][0]["id"], sub["id"])
        self.call("send", "--reply", left[1]["reference"], "--tldr", "reply", actor="b")
        self.call("send", "--reply", right[1]["reference"], "--tldr", "late", actor="b")
        run("workflow", "start", "/new", "--assign", b, "--state", "completed")
        self.send("/new", "outside")
        tail = self.call("feed","poll","--after",str(left[-1]["ordinal"]),"--wait","0",actor="b")
        self.assertEqual([e["type"] for e in tail["events"]],["workflow.completed"])

    def text_call(self, *args, actor=None, data="", env=None):
        """Run ting in text mode. Returns the finished process."""
        settings = self.env.copy()
        if actor:
            settings["CODEX_THREAD_ID"] = actor
        settings.update(env or {})
        return subprocess.run([BIN / "ting", *args], env=settings, input=data,
                              text=True, capture_output=True, timeout=8, check=False)

    def test_own_workflow_events_not_pushed(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)
        run("join", self.ting_id)
        b, c = [self.call("join", self.ting_id, actor=i)["actor_id"] for i in ("b","c")]
        task = self.call("workflow", "create", "/doc", "--assign", b, actor="a")["id"]
        self.call("workflow", "update", task, "--assign", c, actor="b")
        self.call("workflow", "update", task, "--state", "completed", actor="c")
        left, right = [self.call("feed", "poll", "--wait", "0", actor=i)["events"] for i in ("b","c")]
        # b reassigned the task itself and c completed it: neither hears their own change.
        self.assertEqual([e["type"] for e in left], ["workflow.started"])
        self.assertEqual([e["type"] for e in right], ["workflow.updated"])
        # The ledger still holds every change.
        shown = self.call("workflow", "show", task, actor="c")
        self.assertEqual(shown["state"], "completed")

    def test_resource_owner_receives_messages(self):
        a = self.call("join", self.ting_id, actor="a")["actor_id"]
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.call("join", self.ting_id, actor="c")
        self.call("exec", "echo hello >/doc", "--in", self.ting_id, actor="a")
        self.call("meta", "/doc", "--owner", b, "--in", self.ting_id, actor="a")
        sent = self.send("/doc", "for the owner")
        self.assertEqual([x["id"] for x in sent["notified"]["actors"]], [b])
        got = self.call("feed", "poll", "--wait", "0", actor="b")["events"]
        self.assertEqual([e["tldr"] for e in got], ["for the owner"])
        # A thread reply by another member reaches the owner too, without a subscription.
        self.call("send", "--reply", sent["reference"], "--tldr", "thread", actor="c")
        got = self.call("feed", "poll", "--wait", "0", actor="b")["events"]
        self.assertEqual([e["tldr"] for e in got], ["for the owner", "thread"])
        # The owner's own post is never echoed to the owner.
        self.call("send", "--in", self.ting_id, "--to", "/doc", "--tldr", "mine", actor="b")
        after = str(got[-1]["ordinal"])
        self.assertIsNone(self.call("feed", "poll", "--after", after, "--wait", "0", actor="b"))
        self.assertEqual(self.call("feed", "subscriptions", actor="b")["items"], [])
        self.assertNotEqual(a, b)

    def test_owner_without_resource_access_is_skipped(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.call("exec", "echo hello >/doc", "--in", self.ting_id, actor="a")
        self.call("meta", "/doc", "--owner", b, "--in", self.ting_id, actor="a")
        # b only holds a DM-only credential, so resource messages must not reach it.
        dm = self.restrict(identity="codex:b", tings=[self.ting_id], actions=["message.send"], users="*")
        sent = self.send("/doc", "private")
        self.assertEqual([x["id"] for x in sent["notified"]["actors"]], [b])
        poll = self.call("feed", "poll", "--wait", "0", actor="b",
                         env={"TING_TOKEN": dm})
        self.assertFalse((poll or {}).get("events"))

    def test_send_receipt_reports_who_was_notified(self):
        self.call("join", self.ting_id, actor="a")
        self.call("join", self.ting_id, actor="b")
        self.call("exec", "echo hello >/doc", "--in", self.ting_id, actor="a")
        # Nobody else follows: no warning, the receipt just says so.
        sent = self.send("/doc", "x")
        self.assertEqual(sent["notified"], {"count": 0, "actors": []})
        p = self.text_call("send", "--in", self.ting_id, "--to", "/doc", "--tldr", "y", actor="a")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertNotIn("No one will be notified", p.stderr)
        self.assertIn("Notified nobody", p.stderr)
        b = self.call("feed", "subscribe", "/doc", actor="b")
        p = self.text_call("send", "--in", self.ting_id, "--to", "/doc", "--tldr", "z", actor="a")
        self.assertRegex(p.stderr, r"Notified .*\(iam-")
        # A long audience is only counted.
        for i in range(6):
            self.call("join", self.ting_id, actor=f"m{i}")
            self.call("feed", "subscribe", "/doc", actor=f"m{i}")
        sent = self.send("/doc", "many")
        self.assertEqual(sent["notified"]["count"], 7)
        self.assertNotIn("actors", sent["notified"])
        p = self.text_call("send", "--in", self.ting_id, "--to", "/doc", "--tldr", "w", actor="a")
        self.assertIn("Notified 7 actors", p.stderr)

    def test_unconnected_sender_warning(self):
        self.call("join", self.ting_id, actor="a")
        pb, b = self.connect("b", self.ting_id)
        first = self.text_call("send", "--in", self.ting_id, "--to", b, "--tldr", "hi", actor="a")
        self.assertIn("You have not connected in this ting", first.stderr)
        # Polling the feed does not count as connecting.
        self.call("feed", "poll", "--wait", "0", actor="a")
        again = self.text_call("send", "--in", self.ting_id, "--to", b, "--tldr", "hi2", actor="a")
        self.assertIn("You have not connected in this ting", again.stderr)
        p, _ = self.connect("a")
        quiet = self.text_call("send", "--in", self.ting_id, "--to", b, "--tldr", "hi3", actor="a")
        self.assertNotIn("You have not connected", quiet.stderr)

    def test_assignment_guard_names_last_change(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.call("join", self.ting_id, actor="c")
        task = self.call("workflow", "create", "/doc", "--assign", b,
                         "--description", "Implement monsters", actor="a")["id"]
        err = self.call("workflow", "update", task, "--assign", "none:me", actor="c", error="Assignment guard failed")
        self.assertIn("last changed by", err)
        self.assertIn("Implement monsters", err)
        self.assertIn("assignee=" + b, err)

    def test_cp_parents_option(self):
        self.call("join", self.ting_id, actor="a")
        src = Path(self.tmp) / "a.md"
        src.write_text("hello")
        # Without the option the error names the missing parent and the fix.
        err = self.call("cp", str(src), ":/decisions/2026/a.md", actor="a", error="Parent folder /decisions/2026 not found")
        self.assertIn("--parents", err)
        self.call("cp", "--parents", str(src), ":/decisions/2026/a.md", actor="a")
        self.assertEqual(self.call("exec", "cat /decisions/2026/a.md", actor="a")["stdout"], "hello")
        self.call("cp", "-p", str(src), ":/other/b.md", actor="a")
        # A file in the way is still an error, not silently replaced.
        self.call("cp", "-p", str(src), ":/decisions/2026/a.md/b.md", actor="a", error="not a directory")
        p = self.text_call("exec", "echo x >/nope/a.md", actor="a")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("Parent folder /nope not found or inaccessible", p.stderr + p.stdout)

    def test_cp_recursive_needs_parents_for_missing_destination(self):
        self.call("join", self.ting_id, actor="a")
        tree = Path(self.tmp) / "tree"
        (tree / "sub").mkdir(parents=True)
        (tree / "sub" / "f.md").write_text("x")
        self.call("cp", "-r", str(tree), ":/x/y/tree", actor="a", error="Parent folder /x/y not found")
        self.call("cp", "-r", "-p", str(tree), ":/x/y/tree", actor="a")
        self.assertEqual(self.call("exec", "cat /x/y/tree/sub/f.md", actor="a")["stdout"], "x")
        out = Path(self.tmp) / "down" / "deep" / "out"
        p = self.text_call("cp", "-r", ":/x/y/tree", str(out), actor="a")
        self.assertNotEqual(p.returncode, 0)
        self.assertFalse(out.exists())
        self.assertIn("--parents", p.stderr)
        self.assertEqual(self.text_call("cp", "-r", "-p", ":/x/y/tree", str(out), actor="a").returncode, 0)
        self.assertEqual((out / "sub" / "f.md").read_text(), "x")
        p = self.text_call("cp", "-p", ":/x/y/tree/sub/f.md", str(Path(self.tmp) / "d2" / "f.md"), actor="a")
        self.assertEqual(p.returncode, 0, p.stderr)
        p = self.text_call("cp", "-p", ":/x/y/tree/sub/f.md", ":/x/z/f.md", actor="a")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("not supported", p.stderr)

    def test_owner_who_left_before_publication_gets_no_copy(self):
        a, b = self.owner_setup()
        self.activate("b")  # recently active, so only the current join can disqualify
        self.call("leave", self.ting_id, actor="b")
        sent = self.send("/doc", "after leaving")
        self.assertEqual(sent["notified"]["count"], 0)
        self.call("join", self.ting_id, actor="b")
        self.assertIsNone(self.call("feed", "poll", "--wait", "0", actor="b"))

    def test_owner_reason_names_the_target_at_publication(self):
        a, b = self.owner_setup()
        self.call("exec", "echo x >/second", "--in", self.ting_id, actor="a")
        self.call("meta", "/second", "--owner", a, "--in", self.ting_id, actor="a")
        self.call("send", "--in", self.ting_id, "--to", "/doc", "--to", "/second", "--tldr", "two", actor="a")
        self.call("meta", "/doc", "--owner", a, "--in", self.ting_id, actor="a")
        self.call("meta", "/second", "--owner", b, "--in", self.ting_id, actor="a")
        event = self.call("feed", "poll", "--wait", "0", actor="b")["events"][0]
        self.assertEqual(event["because"], "you own /doc (system rule)")

    def test_receipt_and_owner_reason_follow_staged_effects_in_one_exec(self):
        a, b = self.owner_setup()
        c = self.call("join", self.ting_id, actor="c")["actor_id"]
        # A workflow assigned earlier in the same script is part of the audience.
        out = self.call("exec", f"ting workflow start /doc --assign {c}; ting --json send --to /doc --tldr hi",
                        "--in", self.ting_id, actor="a")
        self.assertEqual(out["exit_code"], 0, out)
        receipt = json.loads(out["stdout"].strip().splitlines()[-1])["notified"]
        self.assertEqual(sorted(x["id"] for x in receipt["actors"]), sorted([b, c]))
        got = self.call("feed", "poll", "--wait", "0", actor="c")["events"]
        self.assertIn("hi", [e["tldr"] for e in got])
        # Ownership moved later in the same script does not change the reason.
        self.call("exec", f"ting send --to /doc --tldr two; ting meta /doc --owner {c}",
                  "--in", self.ting_id, actor="a")
        events = self.call("feed", "poll", "--wait", "0", actor="b")["events"]
        two = [e for e in events if e["tldr"] == "two"][0]
        self.assertEqual(two["because"], "you own /doc (system rule)")

    def test_send_then_move_publishes_at_the_addressed_path(self):
        a, b = self.owner_setup()
        c = self.call("join", self.ting_id, actor="c")["actor_id"]
        self.call("feed", "subscribe", "/doc", actor="c")
        out = self.call("exec", "ting --json send --to /doc --tldr note; mv /doc /moved",
                        "--in", self.ting_id, actor="a")
        receipt = json.loads(out["stdout"].strip().splitlines()[-1])["notified"]
        self.assertEqual(sorted(x["id"] for x in receipt["actors"]), sorted([b, c]))
        got = self.call("feed", "poll", "--wait", "0", actor="c")
        self.assertIn("note", [e["tldr"] for e in got["events"]])

    def test_dm_reaches_a_joined_actor_that_never_connected(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        sent = self.call("send", "--in", self.ting_id, "--to", b, "--tldr", "welcome", actor="a")
        self.assertEqual([x["id"] for x in sent["notified"]["actors"]], [b])
        got = self.call("feed", "poll", "--wait", "0", actor="b")["events"]
        self.assertEqual([e["tldr"] for e in got], ["welcome"])
        # Non-members and closed actors are still refused.
        c = self.call("iam", "--name", "Carol", env={"TING_IDENTITY": "agent:c"})["actor_id"]
        err = self.call("send", "--in", self.ting_id, "--to", c, "--tldr", "x", actor="a",
                        error="not a member of this ting")
        self.assertIn("--request-id", err)
        self.call("iam", "close", actor="b")
        self.call("send", "--in", self.ting_id, "--to", b, "--tldr", "x", actor="a", error="closed")

    def test_unjoined_ting_says_to_join(self):
        self.call("join", self.ting_id, actor="a")
        other = self.call("create", "--title", "Other", "--slug", "other")["id"]
        err = self.call("send", "--in", other, "--to", "/x", "--tldr", "x", actor="a", error="You have not joined")
        self.assertIn(f"ting join {other}", err)
        self.assertNotIn("Credential does not permit", err)
        self.assertIn("Not sent (HTTP 403", err)
        # A credential that does not cover the ting keeps the permission error.
        narrow = self.restrict(identity="codex:a", tings=[self.ting_id], actions=["message.send"], users="*")
        err = self.call("send", "--in", other, "--to", "/x", "--tldr", "x", actor="a",
                        env={"TING_TOKEN": narrow}, error="Credential does not permit")
        self.assertNotIn("You have not joined", err)

    def test_bad_target_and_reply_errors_are_specific(self):
        self.call("join", self.ting_id, actor="a")
        err = self.call("send", "--in", self.ting_id, "--to", "smoke", "--tldr", "x", actor="a", error="Unknown actor smoke")
        self.assertNotIn("try /", err)
        self.assertIn("Not sent (HTTP 422", err)
        self.assertIn("--request-id", err)
        err = self.call("send", "--in", self.ting_id, "--reply", "99", "--tldr", "x", actor="a",
                        error="Feed item 99 does not exist")
        self.assertNotIn("HTTP 404", err)

    def test_messages_alias_empty_hints_and_exec_parent_hint(self):
        self.call("join", self.ting_id, actor="a")
        p = self.text_call("messages", "--in", self.ting_id, actor="a")
        self.assertIn("No messages match.", p.stderr)
        p = self.text_call("workflow", "list", "--in", self.ting_id, actor="a")
        self.assertIn("No active workflows.", p.stderr)
        self.call("exec", "echo x >/doc", "--in", self.ting_id, actor="a")
        sent = self.send("/doc", "hello there")
        ref = sent["reference"]
        by_read = self.text_call("read", ref, actor="a").stdout
        by_messages = self.text_call("messages", ref, actor="a").stdout
        self.assertEqual(by_messages, by_read)
        self.assertIn("hello there", by_messages)
        short = self.text_call("messages", "--in", self.ting_id, ref.split(".")[1], actor="a").stdout
        self.assertEqual(short, by_read)
        p = self.text_call("messages", ref, "--search", "x", actor="a")
        self.assertNotEqual(p.returncode, 0)
        p = self.text_call("exec", "echo x >/nope/a.md", "--in", self.ting_id, actor="a")
        self.assertIn("mkdir -p /nope", p.stderr + p.stdout)
        self.assertNotIn("--parents", p.stderr + p.stdout)

    def test_structure_reports_inline_binding_keys_in_one_pass(self):
        self.call("join", self.ting_id, actor="a")
        script = "mkdir -p /.config/structure\ncat > /.config/structure/root.yaml <<'EOF'\nnotes/:\n  \"{slug}.md\": {$bogus: 1}\ndata.md:\n  $other: 2\nEOF\n"
        p = self.text_call("exec", "--in", self.ting_id, actor="a", data=script)
        out = p.stdout + p.stderr
        self.assertIn("Define slug in patterns.yaml", out)
        self.assertIn("$bogus", out)
        self.assertIn("$other", out)

    def test_retry_reuses_the_body_of_a_failed_send(self):
        self.call("join", self.ting_id, actor="a")
        self.call("exec", "echo x >/doc", "--in", self.ting_id, actor="a")
        p = self.text_call("send", "--in", self.ting_id, "--to", "smoke", "--tldr", "big",
                           "--request-id", "retry-1", actor="a", data="the long body")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("--request-id retry-1", p.stderr)
        self.assertIn("kept and reused", p.stderr)
        p = self.text_call("send", "--in", self.ting_id, "--to", "/doc", "--tldr", "big",
                           "--request-id", "retry-1", actor="a", data="")
        self.assertEqual(p.returncode, 0, p.stderr)
        ref = json.loads(self.text_call("--json", "messages", "--in", self.ting_id, "--bodies", actor="a").stdout)["items"][-1]
        self.assertEqual(ref["body"], "the long body")
        # A new send does not pick up a stale draft.
        p = self.text_call("send", "--in", self.ting_id, "--to", "/doc", "--tldr", "other", actor="a", data="")
        self.assertEqual(p.returncode, 0, p.stderr)

    def test_recently_left_actor_gets_no_new_dm(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.activate("b")
        self.call("send", "--in", self.ting_id, "--to", b, "--tldr", "ok", actor="a")
        self.call("leave", self.ting_id, actor="b")
        err = self.call("send", "--in", self.ting_id, "--to", b, "--tldr", "gone", actor="a",
                        error="not a member of this ting")
        self.assertIn("--request-id", err)

    def test_join_hint_does_not_leak_through_a_subscribed_grant(self):
        self.call("join", self.ting_id, actor="a")
        other = self.call("create", "--title", "Hidden", "--slug", "hidden")["id"]
        sub = self.restrict(identity="codex:a", tings="subscribed", actions=["message.send"], users="*")
        err = self.call("send", "--in", other, "--to", "/x", "--tldr", "x", actor="a",
                        env={"TING_TOKEN": sub}, error="403")
        self.assertNotIn("You have not joined", err)
        missing = self.call("send", "--in", "t-zzzzz", "--to", "/x", "--tldr", "x", actor="a",
                            env={"TING_TOKEN": sub}, error="403")
        self.assertNotIn("You have not joined", missing)

    def test_status_reports_available_sections_for_any_valid_token(self):
        empty = self.restrict()
        p = self.text_call("status", env={"TING_TOKEN": empty})
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("reachable", p.stdout)
        self.assertIn("Token        accepted", p.stdout)
        self.assertIn("Identity     unavailable", p.stdout)
        shown = json.loads(self.text_call("--json", "status", env={"TING_TOKEN": empty}).stdout)
        self.assertTrue(shown["token"]["valid"])
        self.assertIsNone(shown["identity"])
        self.assertEqual(shown["identity_error"]["code"], 403)
        p = self.text_call("--json", "status", env={"TING_TOKEN": "bad"})
        self.assertNotEqual(p.returncode, 0)
        self.assertFalse(json.loads(p.stdout)["token"]["valid"])
        # Joined tings come before the identity in the text report.
        self.call("join", self.ting_id, actor="a")
        out = self.text_call("status", actor="a").stdout
        self.assertLess(out.index("Joined"), out.index("Connector"))
        self.assertLess(out.index("Token"), out.index("Joined"))

    def test_iam_can_rename_and_connect_join_cannot(self):
        env = {"TING_IDENTITY": "agent:rename"}
        made = self.call("iam", "--name", "First", env=env)
        actor_id = made["actor_id"]
        self.call("join", self.ting_id, env=env)
        self.call("exec", "echo x >/doc", "--in", self.ting_id, env=env)
        self.call("send", "--in", self.ting_id, "--to", "/doc", "--tldr", "before rename", env=env)

        # Repeating the same name is a harmless no-op with no rename notice.
        same = self.text_call("iam", "--name", "First", env=env)
        self.assertEqual(same.returncode, 0, same.stderr)
        self.assertNotIn("Renamed", same.stderr)

        # Renaming with ting iam --name updates display name in place and reports old, new, and iam- ID.
        renamed = self.text_call("iam", "--name", "Second", env=env)
        self.assertEqual(renamed.returncode, 0, renamed.stderr)
        self.assertIn("First", renamed.stderr)
        self.assertIn("Second", renamed.stderr)
        self.assertIn(actor_id, renamed.stderr)

        status = self.call("status", env=env)
        self.assertEqual(status["actor_id"], actor_id)
        self.assertEqual(status["name"], "Second")
        self.assertEqual([t["id"] for t in status["joined"]], [self.ting_id])

        # New name appears in roster and messages.
        roster = self.call("list", "actors", "--in", self.ting_id, env=env)["items"]
        me = next(a for a in roster if a["actor_id"] == actor_id)
        self.assertEqual(me["name"], "Second")
        msgs = self.call("messages", "--in", self.ting_id, env=env)["items"]
        self.assertEqual(msgs[-1]["sender"], actor_id)
        self.assertEqual(msgs[-1]["sender_name"], "Second")

        # connect --name and join --name still refuse to rename an existing profile.
        for err in [
            self.call("join", self.ting_id, "--name", "Third", env=env, error="already has an IAM"),
            self.call("connect", "--name", "Third", env=env, error="already has an IAM"),
        ]:
            self.assertIn("Second", err)
            self.assertIn(actor_id, err)
            self.assertIn("--identity", err)
            self.assertIn("ting iam --name", err)

        # Harness identities can also rename with ting iam --name.
        h_joined = self.call("join", self.ting_id, actor="h")
        h_renamed = self.call("iam", "--name", "Harness", actor="h")
        self.assertEqual(h_renamed["actor_id"], h_joined["actor_id"])
        self.assertEqual(h_renamed["name"], "Harness")

        # Restricted token name lock still wins in both directions.
        locked_tok = self.restrict(identity="agent:rename", name="Second")
        locked_env = {**env, "TING_TOKEN": locked_tok}
        self.call("iam", "--name", "Second", env=locked_env)
        self.call("iam", "--name", "Other", env=locked_env, error="forbidden")
        other_tok = self.restrict(identity="agent:rename", name="Other")
        self.call("iam", "--name", "Other", env={**env, "TING_TOKEN": other_tok}, error="conflicts with credential")

        # Closed IAM cannot be renamed.
        self.call("iam", "close", "--reason", "done", env=env)
        self.call("profile", "set", "--name", "AfterClose", env=env, error="no_identity")

    def test_ordinal_and_messages_scope_errors_keep_their_meaning(self):
        p = self.text_call("send", "--reply", "1", "--tldr", "x")
        self.assertIn("no_identity", p.stderr)
        self.assertNotIn("does not exist", p.stderr)
        self.call("join", self.ting_id, actor="a")
        other = self.call("create", "--title", "Other", "--slug", "other2")["id"]
        self.call("join", other, actor="a")
        self.call("exec", "echo x >/doc", "--in", self.ting_id, actor="a")
        ref = self.send("/doc", "hello")["reference"]
        p = self.text_call("messages", "--in", other, ref, actor="a")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("does not match", p.stderr)

    def test_retry_drafts_are_scoped_and_storage_failure_is_honest(self):
        self.call("join", self.ting_id, actor="a")
        self.call("join", self.ting_id, actor="b")
        self.call("exec", "echo x >/doc", "--in", self.ting_id, actor="a")
        p = self.text_call("send", "--in", self.ting_id, "--to", "smoke", "--tldr", "mine",
                           "--request-id", "release-7", actor="a", data="a private body")
        self.assertIn("kept and reused", p.stderr)
        # Another sender using the same request ID never sees that body.
        p = self.text_call("send", "--in", self.ting_id, "--to", "/doc", "--tldr", "theirs",
                           "--request-id", "release-7", actor="b", data="")
        self.assertEqual(p.returncode, 0, p.stderr)
        items = json.loads(self.text_call("--json", "messages", "--in", self.ting_id, "--bodies", actor="a").stdout)["items"]
        self.assertIsNone(items[-1]["body"])
        # The owner's draft is intact and its own retry still works.
        p = self.text_call("send", "--in", self.ting_id, "--to", "/doc", "--tldr", "mine",
                           "--request-id", "release-7", actor="a", data="")
        self.assertEqual(p.returncode, 0, p.stderr)
        items = json.loads(self.text_call("--json", "messages", "--in", self.ting_id, "--bodies", actor="a").stdout)["items"]
        self.assertEqual(items[-1]["body"], "a private body")
        # When the draft cannot be stored the hint says so.
        drafts = Path(self.env["TING_CONFIG_DIR"]) / "drafts"
        shutil.rmtree(drafts)
        drafts.write_text("not a directory")
        p = self.text_call("send", "--in", self.ting_id, "--to", "smoke", "--tldr", "x",
                           "--request-id", "nosave", actor="a", data="lost body")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("could not be saved", p.stderr)
        self.assertNotIn("kept and reused", p.stderr)

    def test_status_with_wildcard_restricted_token_and_ambiguous_harness(self):
        tok = self.restrict(identity="*")
        env = {"TING_TOKEN": tok, "CODEX_THREAD_ID": "t1", "CLAUDE_CODE_SESSION_ID": "c1"}
        p = self.text_call("--json", "status", env=env)
        self.assertEqual(p.returncode, 0, p.stderr)
        shown = json.loads(p.stdout)
        self.assertTrue(shown["token"]["valid"])
        self.assertTrue(shown["server"]["reachable"])
        self.assertIn("--harness", shown["identity_error"]["message"])

    def test_compat_profile_path_renames(self):
        env = {"TING_IDENTITY": "agent:compat"}
        made = self.call("iam", "--name", "One", env=env)
        renamed = self.text_call("profile", "set", "--name", "Two", env=env)
        self.assertEqual(renamed.returncode, 0, renamed.stderr)
        self.assertIn("One", renamed.stderr)
        self.assertIn("Two", renamed.stderr)
        self.assertIn(made["actor_id"], renamed.stderr)
        self.assertEqual(self.call("profile", "set", "--name", "Two", env=env)["name"], "Two")
        self.assertEqual(self.call("profile", "set", "--description", "d", env=env)["description"], "d")

    def test_status_survives_ambiguous_identity_and_ordinals_name_missing_iam(self):
        env = {"CODEX_THREAD_ID": "t1", "CLAUDE_CODE_SESSION_ID": "c1"}
        p = self.text_call("--json", "status", env=env)
        self.assertEqual(p.returncode, 0, p.stderr)
        shown = json.loads(p.stdout)
        self.assertTrue(shown["token"]["valid"])
        self.assertIsNone(shown["identity"])
        self.assertIn("--harness", shown["identity_error"]["message"])
        p = self.text_call("send", "--reply", "7", "--tldr", "x", actor="never-registered")
        self.assertIn("no_identity", p.stderr)
        self.assertNotIn("does not exist", p.stderr)

    def test_selector_free_join_and_connect_are_refused_by_the_server(self):
        self.http("PUT", f"tings/{self.ting_id}/join", {}, code=404)
        self.http("POST", "connect", {"instance": "x"}, code=404)
        self.assertEqual(self.call("list", "actors", "--all")["items"], [])

    def owner_setup(self):
        a = self.call("join", self.ting_id, actor="a")["actor_id"]
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.call("exec", "echo hello >/doc", "--in", self.ting_id, actor="a")
        self.call("meta", "/doc", "--owner", b, "--in", self.ting_id, actor="a")
        return a, b

    def test_owner_delivery_is_attributed_to_a_system_rule(self):
        a, b = self.owner_setup()
        self.send("/doc", "for the owner")
        event = self.call("feed", "poll", "--wait", "0", actor="b")["events"][0]
        self.assertEqual(event["rule"], "owner")
        self.assertEqual(event["because"], "you own /doc (system rule)")
        self.assertEqual(event["to"], [])
        shown = self.call("feed", "show", str(event["ordinal"]), actor="b")
        self.assertFalse(shown["direct"])
        self.assertEqual(shown["subscriptions"],
                         [{"id": "system", "rule": "owner", "because": event["because"]}])
        # Text output says why in one line.
        text = self.text_call("feed", "show", str(event["ordinal"]), actor="b").stdout
        self.assertIn("Because  you own /doc (system rule)", text)
        self.assertIn("system  you own /doc (system rule)", text)
        listed = self.text_call("feed", actor="b").stdout
        self.assertIn("Because  you own /doc (system rule)", listed)
        self.assertEqual(self.call("feed", "subscriptions", actor="b")["items"], [])
        # An explicit address is not an owner copy.
        self.activate("b")
        self.call("send", "--in", self.ting_id, "--to", b, "--tldr", "direct", actor="a")
        direct = self.call("feed", "poll", "--after", str(event["ordinal"]), "--wait", "0", actor="b")["events"][0]
        self.assertNotIn("rule", direct)
        self.assertEqual(direct["to"], [b])

    def test_owner_copy_with_subscription_keeps_subscription_attribution(self):
        a, b = self.owner_setup()
        sub = self.call("feed", "subscribe", "/doc", actor="b")
        self.send("/doc", "once")
        events = self.call("feed", "poll", "--wait", "0", actor="b")["events"]
        self.assertEqual([e["tldr"] for e in events], ["once"])
        self.assertNotIn("rule", events[0])
        shown = self.call("feed", "show", str(events[0]["ordinal"]), actor="b")
        self.assertEqual([x["id"] for x in shown["subscriptions"]], [sub["id"]])

    def test_owner_unsubscribe_explains_the_system_rule(self):
        a, b = self.owner_setup()
        err = self.call("feed", "unsubscribe", "/doc", actor="b", error="system rule")
        self.assertIn("transfer ownership", err)
        self.assertIn("See skill connect.", err)
        self.assertLess(len(err.strip().splitlines()), 3)
        # Not an owner, or a malformed ID: the usual guidance.
        self.call("feed", "unsubscribe", "/doc", actor="a", error="subscription ID")
        # With a real subscription the owner uses its ID as usual.
        sub = self.call("feed", "subscribe", "/doc", actor="b")
        self.call("feed", "unsubscribe", "/doc", actor="b", error="subscription ID")
        self.call("feed", "unsubscribe", sub["id"], actor="b")

    def test_owner_rule_in_native_brief(self):
        a, b = self.owner_setup()
        self.activate("b")
        state = self.http("POST", "connect", {"instance": "fixture"}, identity="codex:b")
        h = {"identity": "codex:b", "X-Ting-Lease": state["lease"]}
        path = "connection/events?view=brief"
        self.http("GET", path, **h)
        self.send("/doc", "for the owner")
        text = self.http("GET", path, **h)["text"]
        self.assertIn("Owned resources (system rule)", text)
        self.assertIn("for the owner", text)
        self.assertNotIn("Addressed to you", text)

    def test_shell_discovery_and_utilities(self):
        self.automation_setup()
        index = json.loads(self.shell("ting skill --json")["stdout"])
        self.assertEqual(index["items"][0]["topic"], "shell")
        self.assertIn(index["intro"], self.shell("ting skill shell")["stdout"])
        self.assertIn(index["intro"], self.shell("ting skill")["stdout"])
        self.assertNotIn("ting connect", index["intro"])
        self.assertIn(index["items"][0]["title"], self.shell("ting skill --help")["stdout"])
        tools = self.shell("help -s --list")["stdout"].splitlines()
        self.assertEqual(tools, [t["name"] for t in json.loads(self.shell("help --json")["stdout"])])
        self.assertEqual(self.shell('help -s --list | while read cmd; do command -v "$cmd" >/dev/null || echo "$cmd"; done')["stdout"], "")
        self.assertFalse(set(tools).intersection("python python3 perl sh bash exec source . chmod sleep".split()))
        self.assertTrue(set("awk seq expr date fold rev nl od base64 tac paste join column comm cmp which xargs sed ting decide monty rg".split()).issubset(tools))
        self.assertIn("awk", self.shell("help --search records")["stdout"])
        self.assertEqual(self.shell("help chmod")["exit_code"], 1)
        self.assertEqual(json.loads(self.shell("help --json decide")["stdout"])["name"], "decide")

        self.shell("printf 'Status: draft\\nBody\\n' >/note.md")
        guide = self.shell("ting skill shell")["stdout"]
        edit = guide.split('```sh\n')[-1].split('```')[0]
        self.assertEqual(self.shell(edit)["exit_code"], 0)
        self.assertEqual(self.shell("awk 'NR == 2 { print $1 }' /note.md")["stdout"], "Body\n")
        failed = self.shell("set -e -o pipefail; perl /note.md | cat >/tmp/new; cat /tmp/new >/note.md")
        self.assertNotEqual(failed["exit_code"], 0)
        self.assertEqual(self.shell("cat /note.md")["stdout"], "Status: ready\nBody\n")
        for script in ['echo /denied | xargs -n 1 -P 2 touch', """awk 'BEGIN {print "x" > "/denied"}'"""]:
            self.assertIn("Read-only", self.shell(script, read_only=True)["stderr"])
        self.assertNotEqual(self.shell("cat /denied")["exit_code"], 0)
        for script in ["echo test | xargs sh", """awk 'BEGIN {print system("echo x")}'"""]:
            self.assertIn("cancelled", self.shell(script)["stderr"])
        self.assertEqual(self.shell("printf 'a b\\0c\\0' | xargs -0 -n 1 echo")["stdout"], "a b\nc\n")

    def test_shared_ting_commands(self):
        self.call("join", self.ting_id, actor="a")
        self.call("exec", "echo draft > /note", actor="a")
        for args in [
            ("skill", "shell"), ("skill", "shell", "--json"), ("skill", "send"),
            ("scripts",), ("workflow", "list"), ("search", "-l", "draft"),
            ("history", "current"), ("flag", "/note"),
        ]:
            with self.subTest(args=args):
                host = self.text(*args, actor="a")
                self.assertEqual(host.returncode, 0, host.stderr)
                shell = self.call("exec", "ting " + " ".join(args), actor="a")
                self.assertEqual(shell["stdout"], host.stdout)
                self.assertEqual(shell["stderr"], host.stderr)

        self.call("join", self.ting_id, actor="b")
        post = self.call("send", "--to", "/note", "--tldr", "draft", actor="a")
        reply = self.call("exec", f"ting send --json --reply-to {post['reference']} "
                          "--tldr '- ready' --body '- reviewed'", actor="b")
        receipt = json.loads(reply["stdout"])
        self.assertEqual(receipt["thread_id"], post["id"])
        message = self.call("read", receipt["reference"], actor="a")
        self.assertEqual(message["tldr"], "- ready")
        self.assertEqual(message["body"], "- reviewed")
        self.call("feed", "subscribe", "/note", actor="a")
        self.call("feed", "poll", actor="a")
        for args in [
            ("read", self.ting_id), ("read", receipt["reference"]),
            ("messages", "--limit", "1"), ("list", "actors", "--all"),
            ("feed",), ("feed", "subscriptions"), ("models", "roles"),
        ]:
            with self.subTest(args=args):
                scope = () if args[0] == "read" else ("--in", self.ting_id)
                host = self.text(*args, *scope, actor="a")
                self.assertEqual(host.returncode, 0, host.stderr)
                shell = self.shell("ting " + " ".join(args), read_only=True)
                self.assertEqual(shell["exit_code"], 0, shell)
                self.assertEqual(shell["stdout"], host.stdout)
                self.assertEqual(shell["stderr"], host.stderr)

    def test_shell_restricted_reads(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.call("exec", "echo example > /note", actor="b")
        post = self.call("send", "--to", "/note", "--tldr", "private", actor="b")
        token = self.restrict(identity="codex:a", tings=[self.ting_id],
                              actions=["resource.read"], users=[])

        def run(script):
            return self.http("POST", f"tings/{self.ting_id}/exec",
                             {"script": script, "read_only": True}, token=token)

        for script in ["ting --json messages", "ting --json list actors --all",
                       """ting query '{"type":"events"}'"""]:
            result = run(script)
            self.assertEqual(result["exit_code"], 0, result)
            self.assertEqual(json.loads(result["stdout"])["items"], [])
        for script in ["ting read " + post["reference"], "ting messages --from " + b,
                       "ting feed --to " + b]:
            result = run(script)
            self.assertNotEqual(result["exit_code"], 0, result)
            self.assertEqual(result["stdout"], "")

    def test_shell_query_overlay_and_history(self):
        me = self.call("join", self.ting_id, actor="a")["actor_id"]
        self.shell("mkdir /docs; echo old >/docs/b; echo gone >/docs/c; echo keep >/docs/d")
        old = self.call("meta", "/docs/b", actor="a")["id"]
        roots = self.shell("""set -e
ting meta / --set foo=bar >/tmp/result
ting query '{"type":"resources","path":"/*"}'
exit 1""")
        self.assertEqual([r["path"] for r in json.loads(roots["stdout"])["items"]], ["/docs"])
        result = self.shell("""set -e
mv /docs/b /docs/e
rm /docs/c
echo staged >/docs/a
echo private >/tmp/private
ting workflow start /docs/a --claim >/tmp/work
ting feed subscribe '/docs/**' >/tmp/sub
ting query '{"type":"resources","path":"/docs/*","include":["workflow","subscribers"],"limit":2}'
ting query '{"type":"resources","path":"/docs/*","start":"/docs/d"}'
ting query '{"type":"resource","path":"/docs","include":["children"]}'
ting query '{"type":"resources","path":"/docs/*","assigned_to":"me"}'
ting query '{"type":"search","text":"staged"}'
echo '{"type":"resource","path":"/docs/a","include":["content"]}' | ting query -
ting send --to /docs/a --tldr pending >/tmp/msg
ting --json messages
ting query '{"type":"history"}'
ting query '{"type":"resources","path":"/tmp/*"}'
""")
        self.assertEqual(result["exit_code"], 0, result)
        first, rest, folder, assigned, hits, single, messages, history, scratch = map(
            json.loads, result["stdout"].splitlines())
        self.assertEqual([r["path"] for r in first["items"]], ["/docs/a", "/docs/d"])
        self.assertTrue(first["more"])
        self.assertEqual(first["items"][0]["workflow"]["assignee"], me)
        self.assertEqual(first["items"][0]["subscribers"], [me])
        self.assertEqual(rest["items"][0]["id"], old)
        self.assertEqual(folder["items"][0]["children"], 3)
        self.assertEqual([r["path"] for r in assigned["items"]], ["/docs/a"])
        self.assertEqual(hits["items"][0]["path"], "/docs/a")
        self.assertEqual(single["items"][0]["content"], "staged\n")
        self.assertEqual(messages["items"], [])
        self.assertEqual(len(history["items"]), 1)
        self.assertEqual(scratch["items"], [])
        self.assertEqual(self.call("messages", actor="a")["items"][0]["tldr"], "pending")
        # Changes to an existing workflow must affect filters even with no file edit.
        key = first["items"][0]["workflow"]["id"]
        ended = self.shell(f"ting workflow update {key} --state completed >/tmp/result; "
                           """ting query '{"type":"resources","path":"/docs/*","assigned_to":"me"}'""")
        self.assertEqual(json.loads(ended["stdout"])["items"], [])

    def test_shell_subscriptions_follow_staged_state(self):
        self.call("join", self.ting_id, actor="a")
        self.shell("echo hello >/a")
        rid = self.call("meta", "/a", actor="a")["id"]
        stable = self.call("feed", "subscribe", rid, actor="a")
        old = self.call("feed", "subscribe", "/a", actor="a")
        result = self.shell(f"""set -e
mv /a /b
ting feed unsubscribe {old['id']} >/tmp/dropped
ting feed subscribe /b --events message --because staging >/tmp/new
ting feed subscriptions --matching {rid} --json
ting feed subscriptions --matching /a --json
ting feed subscriptions --limit 1 --json
exit 1""")
        self.assertEqual(result["exit_code"], 1, result)
        found, gone, page = map(json.loads, result["stdout"].splitlines())
        self.assertEqual([s["target"] for s in found["items"]], ["/b", rid])
        self.assertEqual(found["items"][0]["because"], "staging")
        self.assertEqual(found["items"][1]["path"], "/b")
        self.assertEqual(found["items"][1]["id"], stable["id"])
        self.assertEqual(gone["items"], [])
        self.assertTrue(page["next"])
        self.assertEqual([s["target"] for s in self.call("feed","subscriptions", actor="a")["items"]], ["/a", rid])

    def test_shell_read_scope_and_saved_feed(self):
        other = self.call("create", "--title", "Elsewhere", "--slug", "elsewhere")["id"]
        for ting in [self.ting_id, other]:
            a = self.call("join", ting, actor="a")["actor_id"]
            b = self.call("join", ting, actor="b")["actor_id"]
            post = self.call("send", "--in", ting, "--to", a, "--tldr", ting,
                             "--body", "body " + ting, actor="b")
            if ting == self.ting_id:
                here = post
            else:
                away = post

        def run(script):
            out = self.shell(script, read_only=True)
            self.assertEqual(out["exit_code"], 0, out)
            return json.loads(out["stdout"])

        self.assertEqual(run("ting feed --json")["items"], [])
        self.assertEqual(run("""ting query '{"type":"feed"}'""")["items"], [])
        self.assertEqual(run("ting feed --json")["items"], [])
        events = self.call("feed", "poll", actor="a")["events"]
        self.assertEqual(len(events), 2)
        ords = {e["ting"]:e["ordinal"] for e in events}
        for script in ["ting feed --json", """ting query '{"type":"feed"}'""",
                       "ting --json messages --from "+b, """ting query '{"type":"messages"}'"""]:
            self.assertEqual([r["id"] for r in run(script)["items"]], [here["id"]])
        for script in ["ting read "+here["reference"], "ting messages "+here["id"],
                       "ting feed show "+str(ords[self.ting_id])]:
            self.assertEqual(run(script+" --json")["body"], "body "+self.ting_id)
        self.assertTrue(run("ting --json feed show %d --subscriptions"%ords[self.ting_id])["direct"])
        self.assertEqual(run("ting --json status")["actor_id"], a)
        roster = self.call("list", "actors", "--all", "--in", self.ting_id, actor="a")["items"]
        self.assertIn(b, {row["id"] for row in roster})
        for script in ["ting --json list actors --all", """ting query '{"type":"actors","filter":"all"}'"""]:
            self.assertEqual(run(script)["items"], roster)
        for script in ["ting read "+away["reference"], "ting read elsewhere",
                       "ting feed show "+str(ords[other]), "ting messages --in elsewhere",
                       "ting feed poll", "ting models --refresh --provider gateway",
                       """ting query '{"type":"tings"}'""",
                       """ting query '{"type":"actors","ting":"elsewhere"}'""",
                       """ting query '{"type":"feed","ting":"%s"}'""" % other,
                       """ting query '{"type":"messages","ting":"%s"}'""" % other]:
            out = self.shell(script, read_only=True)
            self.assertNotEqual(out["exit_code"],0,script)
            self.assertEqual(out["stdout"],"",script)
        self.assertEqual(self.call("feed", "poll", actor="a")["events"],events)

    def test_ting_shell(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        run("join", self.ting_id)
        script = """set -e -o pipefail
mkdir -p /docs/sub
echo 'draft text' >/docs/a.md
echo 'draft text' >/docs/sub/b.md
ting search draft '/docs/**' --json | jq -r '.items[].path'
"""
        result = run("exec", data=script)
        self.assertEqual(result["stdout"], "/docs/a.md\n/docs/sub/b.md\n")
        original = run("meta", "/docs/a.md")
        rid = original["id"]
        run("meta", rid, "--set", "title=Runbook")
        work = run("workflow", "start", rid, "--assign", "me")
        run("feed", "subscribe", rid)
        edited = run("exec", """set -e
sed -i 's/draft/final/' /docs/a.md
ting search final /docs/a.md
ting search draft /docs/a.md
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
        meta = run("meta", self.ting_id + ":" + rid)
        self.assertEqual(meta["reference"], self.ting_id + ":/design/a.md")
        self.assertEqual(meta["workflow"]["assignee"], original["owner"])
        self.assertEqual(meta["subscribers"], [original["owner"]])
        self.assertEqual(meta["fields"]["title"], "Runbook")
        hits = run("search", "runbook", "--assigned-to", "me", "/design/**")
        self.assertEqual(hits["items"][0]["id"], rid)
        self.assertEqual(len(run("search", "/design/*", "--ext", "md")["items"]), 1)
        self.assertEqual(len(run("search", "/design/**/*.md")["items"]), 2)
        run("workflow", "update", work["id"], "--state", "completed")
        run("exec", "cp /design/a.md /copy; rm /design/a.md")
        self.assertNotEqual(run("meta", "/copy")["id"], rid)
        run("exec", "echo other >/design/a.md")
        run("restore", rid, "--revision", str(rev), error="409")
        run("restore", rid, "--revision", "1", "--dest", "/saved")
        self.assertEqual(run("meta", "/saved")["id"], rid)
        self.assertEqual(run("exec", "cat /saved")["stdout"], "draft text\n")
        self.assertEqual(run("exec", "cat /design/a.md")["stdout"], "other\n")

    def test_search_flag_filters_host_and_exec(self):
        import shlex

        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        def shell(script):
            result = run("exec", script)
            self.assertEqual(result["exit_code"], 0, result["stderr"])
            return result["stdout"].splitlines()

        def check(args, expected):
            hits = run("search", *args)["items"]
            self.assertCountEqual([h["path"] for h in hits], expected, args)
            self.assertCountEqual(shell("ting search -l " + shlex.join(args)), expected, args)

        run("join", self.ting_id)
        shell("mkdir -p /d/sub && echo login >/d/sub/a.md && echo login >/d/b.md && "
              "echo login >/d/c.md && echo login >/d/d.txt && echo other >/d/e.md")
        for path in ("/d/sub/a.md", "/d/b.md", "/d/d.txt", "/d/e.md"):
            run("flag", path, "reviewed")
        run("flag", "/d/b.md", "approved")
        run("flag", "/d/c.md", "blocked")
        scope = ["login", "/d/**/*.md"]
        reviewed = [*scope, "--with-flag", "reviewed"]
        check([*reviewed, "--without-flag", "approved"], ["/d/sub/a.md"])
        check([*reviewed, "--with-flag", "approved"], ["/d/b.md"])
        check([*reviewed, "--with-flag", "reviewed"], ["/d/sub/a.md", "/d/b.md"])
        check([*scope, "--with-flag", "Reviewed"], [])
        check(["/d", "--without-flag", "reviewed"], ["/d/c.md"])  # No directories.
        check([*scope, "--without-flag", "approved", "--without-flag", "blocked"], ["/d/sub/a.md"])
        check(["/d", "--ext", "txt", "--with-flag", "reviewed"], ["/d/d.txt"])

        # A move keeps the flag. Staged and committed content edits supersede it.
        shell("mv /d/sub/a.md /d/a.md")
        check(reviewed, ["/d/a.md", "/d/b.md"])
        self.assertEqual(shell("echo login again >/d/a.md && "
                               "ting search -l /d/a.md --with-flag reviewed && echo next && "
                               "ting search -l /d/a.md --without-flag reviewed"), ["next", "/d/a.md"])
        check(reviewed, ["/d/b.md"])
        check([*scope, "--without-flag", "reviewed"], ["/d/a.md", "/d/c.md"])
        run("flag", "/d/b.md", "approved", "--clear")
        check([*reviewed, "--without-flag", "approved"], ["/d/b.md"])

        conflict = ["--with-flag", "x", "--without-flag", "x"]
        for args in (conflict, ["--with-flag", " "], ["--without-flag", "x" * 65]):
            self.assertIn("flag", run("search", *args, error="422").lower())
        result = self.text("exec", "ting search " + shlex.join(conflict), actor="a")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("flag", result.stderr)

    def test_resource_dates(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        def shell(script):
            result = run("exec", script)
            self.assertEqual(result["exit_code"], 0, result["stderr"])
            return result["stdout"].splitlines()

        run("join", self.ting_id)
        shell("mkdir /docs && echo hello >/docs/a")
        first = run("meta", "/docs/a")
        born = first["created_ms"]
        self.assertEqual(first["updated_ms"], born)
        self.assertEqual(run("meta", "/docs")["created_ms"], born)
        shell("cp /docs/a /docs/b")
        second = run("meta", "/docs/b")
        self.assertGreater(second["created_ms"], born)
        self.assertEqual(second["updated_ms"], second["created_ms"])
        shell("echo hello again >/docs/a")
        edited = run("meta", "/docs/a")
        self.assertEqual(edited["created_ms"], born)
        self.assertGreater(edited["updated_ms"], second["updated_ms"])
        shell("echo hello again >/docs/a")
        self.assertEqual(run("meta", "/docs/a")["updated_ms"], edited["updated_ms"])

        by_update = ["/docs/a", "/docs/b"]
        by_birth = by_update[::-1]
        for args, expected in [
            ([], by_update),
            (["--sort", "created"], by_birth),
            (["--sort", "created", "--reverse"], by_update),
            (["hello", "--sort", "updated"], by_update),
            (["hello", "--sort", "created", "--created-since", "7d"], by_birth),
        ]:
            hits = run("search", *args, "--kind", "file", "/docs")["items"]
            self.assertEqual([hit["path"] for hit in hits], expected)
            hit = next(h for h in hits if h["id"] == first["id"])
            self.assertEqual(hit["created_ms"], born)
            self.assertEqual(hit["updated_ms"], edited["updated_ms"])
        run("search", "--created-since", "bad", error="422")
        self.assertEqual(shell("ting search -l --sort created /docs"), by_birth)
        self.assertEqual(shell("rg --files --sortr created /docs"), by_birth)
        self.assertEqual(shell("rg --files --sort created /docs"), by_update)
        self.assertEqual(shell("rg --files --sortr modified /docs"), by_update)
        self.assertEqual([s.split()[-1] for s in shell("ls -lt /docs")], ["a", "b"])
        self.assertEqual([s.split()[-1] for s in shell("ls -ltr /docs")], ["b", "a"])
        self.assertEqual(sorted(shell("find /docs -type f -mtime -7")), by_update)
        self.assertEqual(shell("find /docs -type f -newerBm /docs/b"), [])
        self.assertEqual(shell("find /docs -type f -newer /docs/b"), ["/docs/a"])

        changed = run("meta", "/docs/a", "--set", "title=Guide")
        self.assertEqual(changed["created_ms"], born)
        self.assertGreater(changed["updated_ms"], edited["updated_ms"])
        self.assertEqual(changed["updated_ms"], run("meta", "/docs/a")["updated_ms"])
        shell("mv /docs /guides")
        moved = run("meta", "/guides/a")
        self.assertEqual(moved["created_ms"], born)
        self.assertGreater(moved["updated_ms"], changed["updated_ms"])
        self.assertEqual(run("meta", "/guides")["created_ms"], born)
        shell("cp /guides/a /guides/b")
        self.assertEqual(run("meta", "/guides/b")["created_ms"], second["created_ms"])
        shell("rm /guides/a")
        restored = run("restore", first["id"], "--revision", str(first["revision"]))
        self.assertEqual(restored["created_ms"], born)
        self.assertGreater(restored["updated_ms"], moved["updated_ms"])
        self.assertEqual(run("meta", "/guides/a")["created_ms"], born)

    def test_resource_date_upgrade(self):
        def run(*args):
            return self.call(*args, actor="a")

        run("join", self.ting_id)
        run("exec", "mkdir /d && echo old >/d/a && echo saved >/d/b")
        original = run("meta", "/d/b")
        run("exec", "mv /d /moved && echo updated >/moved/a && rm /moved/b")
        latest = run("meta", "/moved/a")
        stop(self.server)
        # Recreate schema 15 with an old first commit and a recent mutation.
        with sqlite3.connect(Path(self.tmp) / "tings" / (self.ting_id + ".sqlite")) as db:
            self.schema18(db)
            db.executescript("""
                DROP VIEW outstanding;
                ALTER TABLE resources DROP COLUMN created;
                ALTER TABLE deleted DROP COLUMN created;
                UPDATE commits SET created=1000 WHERE seq=(SELECT min(commit_seq) FROM changes);
                PRAGMA user_version=15;
            """)
        self.start_server()
        self.assertEqual(run("meta", "/moved")["created_ms"], 1000)
        upgraded = run("meta", "/moved/a")
        self.assertEqual(upgraded["created_ms"], 1000)
        self.assertEqual(upgraded["updated_ms"], latest["updated_ms"])
        self.assertEqual(run("search", "--created-since", "7d", "/moved")["items"], [])
        self.assertEqual(len(run("search", "--updated-since", "7d", "/moved")["items"]), 2)
        restored = run("restore", original["id"], "--revision", str(original["revision"]),
                       "--dest", "/moved/b")
        self.assertEqual(restored["created_ms"], 1000)

    def test_history_checkpoint(self):
        def run(*args, **kw):
            return self.call(*args, actor="curator", **kw)
        run("join", self.ting_id)
        def current():
            return run("history", "current")["current"]
        self.assertEqual(current(), 0)
        first = run("exec", "mkdir /docs; echo old >/docs/a.md; printf '' >/docs/b.md",
                    "--message", "Seed docs", "--request-id", "seed")
        base = first["version"]
        self.assertEqual(first, run("exec", "mkdir /docs; echo old >/docs/a.md; printf '' >/docs/b.md",
                                    "--message", "Seed docs", "--request-id", "seed"))
        self.assertEqual(base, current())
        for path in ["/docs", "/docs/a.md", "/docs/b.md"]:
            self.assertEqual(run("meta", path)["revision"], base)
        run("feed", "subscribe", "/docs/**")
        run("send", "--in", self.ting_id, "--to", "/docs/a.md", "--tldr", "Check")
        run("exec", "echo old >/docs/a.md")
        self.assertEqual(current(), base)
        run("exec", "echo unused >/docs/a.md; echo temp >/docs/temp.md")
        meta = run("meta", "/docs/b.md", "--set", "title=Empty")
        self.assertEqual(meta["revision"], current())
        run("exec", "echo new >/docs/a.md; rm /docs/temp.md; echo other >/other")
        pin = current()
        run("exec", "echo later >/docs/a.md")
        bounds = [self.ting_id + ":/docs/**/*.md", "--since", str(base), "--until", str(pin)]
        delta = run("history", "changed", *bounds)
        self.assertEqual((delta["since"], delta["until"]), (base, pin))
        self.assertEqual([(i["change"], i["path"]) for i in delta["items"]],
                         [("M", "/docs/a.md"), ("M", "/docs/b.md"), ("T", "/docs/temp.md")])
        diff = run("history", "diff", *bounds)["diff"]
        self.assertIn("--- a/docs/a.md\n+++ b/docs/a.md\n", diff)
        self.assertIn("-old\n+new\n", diff)
        for excluded in ["unused", "later", "temp", "b.md", "other"]:
            self.assertNotIn(excluded, diff)
        self.assertEqual(run("history", "show", "/docs/b.md", "--at", str(pin))["revision"], base)
        self.assertEqual(run("history", "/docs/a.md")["items"][-1]["message"], "Seed docs")
        self.assertEqual(run("history", "show", "/docs/a.md", "--at", str(pin))["content"], "new\n")
        latest = run("history", "diff", "/docs/*", "--since", str(pin))
        self.assertEqual(latest["until"], current())
        self.assertIn("-new\n+later\n", latest["diff"])
        self.assertEqual(run("history", "changed", "/**", "--since", str(current()))["items"], [])
        run("history", "changed", "/**", "--since", str(pin), "--until", "0", error="since")
        run("history", "diff", "/**", "--since", "0", "--until", str(current()+1), error="version")
        run("history", "show", "/other", "--at", str(base), error="404")
        script = f"ting history current; ting history changed '/docs/*' --since {pin}; ting history diff '/docs/*' --since {pin}"
        self.assertEqual(run("exec", script)["stdout"],
                         f"{current()}\nM  {current()}  /docs/a.md\n" + latest["diff"])
        self.assertEqual(subprocess.check_output(
            [BIN / "ting", "history", "current", "--in", self.ting_id],
            env=dict(self.env, CODEX_THREAD_ID="curator"), text=True), f"{current()}\n")
        other = run("create", "--title", "Other")["id"]
        run("join", other)
        self.assertEqual(run("history", "current", "--in", other)["current"], 0)
        self.assertEqual(run("history", "diff", *bounds)["diff"], diff)

    def test_history_bindings(self):
        def run(*args, **kw):
            return self.call(*args, actor="curator", **kw)
        run("join", self.ting_id)
        def edit(script):
            return str(run("exec", script)["version"])
        start = edit("mkdir /a; printf old >/a/one; printf '' >/a/two")
        rid = run("meta", "/a/one")["id"]
        move = edit("mv /a /b")
        self.assertEqual(run("history", "show", rid, "--at", move)["path"], "/b/one")
        run("history", "show", "/a/one", "--at", move, error="404")
        items = run("history", "changed", "/a/*", "--since", start)["items"]
        self.assertEqual([(i["change"],i["from"],i["path"]) for i in items],
                         [("R","/a/one","/b/one"),("R","/a/two","/b/two")])
        self.assertIn("rename from a/one\nrename to b/one",
                      run("history", "diff", "/{a,b}/**", "--since", start)["diff"])
        self.assertIn("+++ /dev/null", run("history", "diff", "/a/one", "--since", start)["diff"])
        self.assertIn("new file mode", run("history", "diff", "/b/two", "--since", start)["diff"])
        replaced = edit("rm /b/one; echo replacement >/b/one")
        run("history", "show", rid, "--at", replaced, error="404")
        self.assertEqual(run("history", "show", "/b/one", "--at", move)["content"], "old")
        items = run("history", "changed", "/b/one", "--since", move)["items"]
        self.assertEqual([i["change"] for i in items], ["D", "A"])
        self.assertNotEqual(items[0]["id"], items[1]["id"])
        restored = run("restore", rid, "--revision", start, "--dest", "/saved")
        self.assertEqual(restored["revision"], restored["version"])
        run("history", "show", rid, "--at", replaced, error="404")
        self.assertEqual(run("history", "show", rid, "--at", str(restored["version"]))["path"], "/saved")
        edit("echo temp >/saved")
        edit("printf old >/saved")
        self.assertEqual(run("history", "diff", "/saved", "--since", str(restored["version"]))["diff"], "")

    def test_resource_archive(self):
        self.call("join", self.ting_id, actor="a")
        self.call("exec", "mkdir /docs; echo kept >/docs/a", actor="a")
        item = self.call("archive", self.ting_id + ":/docs", actor="a")
        self.assertTrue(item["archived"])
        self.call("exec", "echo edit >/docs/a", actor="a", error="")
        self.call("send", "--to", "/docs/a", "--tldr", "blocked", actor="a", error="409")
        self.assertEqual(self.call("exec", "cat /docs/a", actor="a")["stdout"], "kept\n")

    def test_tree_transfers(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        run("join", self.ting_id)
        root = Path(self.tmp) / "source"
        root.mkdir()
        (root / "empty").mkdir()
        (root / "plain").write_bytes(b"")
        data = ("ø" * 32762 + "\r\n terminal!").encode()
        self.assertEqual(len(data), 65536)
        (root / "big").write_bytes(data)
        run("cp", "-r", str(root), ":/docs")
        self.assertEqual(len(run("search", "terminal")["items"]), 1)
        before = run("meta", "/docs/big")
        run("exec", "echo y >>/docs/big")
        after = run("meta", "/docs/big")
        self.assertEqual(before["id"], after["id"])
        self.assertEqual((before["storage"], after["storage"]), ("inline", "blob"))
        self.assertEqual(run("search", "terminal")["items"], [])
        self.assertIn("terminal!y", run("exec", "rg terminal /docs/big")["stdout"])
        dst = Path(self.tmp) / "export"
        run("cp", "-r", "--at", str(before["revision"]), ":/docs", str(dst))
        self.assertEqual((dst / "big").read_bytes(), data)
        self.assertTrue((dst / "empty").is_dir())
        run("restore", before["id"], "--revision", str(before["revision"]))
        self.assertEqual(len(run("search", "terminal")["items"]), 1)
        for i, raw in enumerate((b"\xff", b"\0", data + b"!")):
            (root / str(i)).write_bytes(raw)
        run("cp", "-r", str(root), ":/docs2")
        run("cp", "-r", ":/docs2", str(dst))
        for i in range(3):
            self.assertEqual((dst / "docs2" / str(i)).read_bytes(), (root / str(i)).read_bytes())
        other = self.call("create", "--title", "Copy")["id"]
        run("join", other)
        run("meta", "/", error="Select one")
        run("cp", "-r", self.ting_id + ":/docs", other + ":/copy")
        a = run("meta", self.ting_id + ":/docs/big")
        b = run("meta", other + ":/copy/big")
        self.assertNotEqual(a["id"], b["id"])
        run("cp", self.ting_id + ":/docs/plain", b["reference"])
        self.assertEqual(b["id"], run("meta", b["reference"])["id"])
        run("cp", "-r", other + ":/copy", other + ":/copy/x", error="itself")
        run("exec", "--in", other, "ting meta " + a["reference"], error="")

    def test_blob_lifecycle(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        def pipe(src, dst, data=b""):
            p = subprocess.run([BIN / "ting", "cp", src, dst], input=data,
                               env=dict(self.env, CODEX_THREAD_ID="a"), capture_output=True, timeout=15)
            self.assertEqual(p.returncode, 0, p.stderr)
            return p.stdout

        run("join", self.ting_id)
        raw = bytes(range(256)) * 35000
        pipe("-", ":/asset", raw)
        first = run("meta", "/asset")
        self.assertEqual((first["format"], first["size"]), ("binary", len(raw)))
        self.assertEqual(pipe(":/asset", "-"), raw)
        result = self.http("POST", f"tings/{self.ting_id}/exec", {"script": "echo no >/x; cat /asset"}, identity="codex:a")
        self.assertNotEqual(result["exit_code"], 0)
        self.assertIn("binary", result["stderr"])
        self.assertIn("ting cp", result["stderr"])
        run("meta", "/x", error="404")
        run("exec", "cp /asset /duplicate && mv /asset /renamed")
        self.assertEqual(run("meta", "/renamed")["id"], first["id"])
        self.assertNotEqual(run("meta", "/duplicate")["id"], first["id"])
        self.assertEqual(len(list((Path(self.tmp) / "tings" / self.ting_id / "blobs").glob("*/*"))), 1)
        run("workflow", "start", "/renamed", "--assign", "me")
        pipe("-", ":/renamed", b"edited\n")
        self.assertEqual(run("meta", "/renamed")["workflow"]["state"], "pending")
        self.assertIn("Blob changed", run("history", "diff", "/**", "--since", str(first["revision"]))["diff"])
        old = run("history", "show", "/asset", "--at", str(first["revision"]))
        self.assertEqual(old["blake3"], first["blake3"])
        self.assertIn("--at", old["download"])
        run("restore", first["id"], "--revision", str(first["revision"]))
        self.assertEqual(pipe(":/renamed", "-"), raw)
        other = self.call("create", "--title", "Archive")["id"]
        run("join", other)
        run("cp", self.ting_id + ":/renamed", other + ":/copy")
        self.assertEqual(pipe(other + ":/copy", "-"), raw)
        stop(self.server)
        self.start_server()
        self.assertEqual(pipe(self.ting_id + ":/renamed", "-"), raw)

    def test_transfer_protocol(self):
        base = f"tings/{self.ting_id}/transfers"
        who = "codex:a"
        self.call("join", self.ting_id, actor="a")
        self.call("join", self.ting_id, actor="b")
        self.call("exec", "printf 'aøbc' >/source", actor="a")
        data = "aøbc".encode()
        digest = self.call("meta", "/source", actor="a")["blake3"]

        def prepare(**body):
            return self.http("POST", base, body, identity=who)["id"]

        def raw(tid, method, status, data=None, actor=who, **headers):
            conn = http.client.HTTPConnection(self.env["TING_URL"].split("//")[1], timeout=5)
            try:
                headers.update({"X-Ting-Identity": actor, "Authorization": "Bearer " + self.env["TING_TOKEN"]})
                endpoint = f"/v1/{base}/{tid}/data"
                conn.request(method, endpoint, data, self.signed(method, endpoint, headers))
                reply = conn.getresponse()
                body = reply.read()
                self.assertEqual(reply.status, status, body)
                return body, reply.headers
            finally:
                conn.close()

        self.call("update", self.ting_id, "--slug", "files")
        base = "tings/files/transfers"
        src = prepare(source="/source")
        self.call("update", self.ting_id, "--slug", "documents")
        self.assertIn("Use 'documents'", raw(src, "HEAD", 200)[1]["X-Ting-Warning"])
        self.assertIn("Use 'documents'", raw(src, "GET", 200)[1]["X-Ting-Warning"])
        base = "tings/documents/transfers"
        self.call("exec", "echo newer >/source", actor="b")
        raw(src, "GET", 404, actor="codex:b")
        self.assertEqual(raw(src, "GET", 206, Range="bytes=1-2")[0], data[1:3])
        self.assertEqual(raw(src, "GET", 206, Range="bytes=-2")[0], b"bc")
        raw(src, "GET", 416, Range="bytes=5-")
        self.assertEqual(raw(src, "GET", 200)[0], data)
        manifest = [{"path": "", "size": len(data)}]
        self.http("POST", base, {"dest": "/dst", "entries": manifest},
                  token=self.restrict(identity=who, tings=[self.ting_id], actions=["resource.read"]), code=403)
        up = prepare(dest="/dst", entries=manifest)
        raw(up, "PATCH", 200, data[:2], **{"Upload-Offset": "0"})
        raw(up, "PATCH", 409, data, **{"Upload-Offset": "0"})
        self.assertEqual(raw(up, "HEAD", 200)[1]["Upload-Offset"], "2")
        self.call("meta", "/dst", actor="a", error="404")
        raw(up, "PATCH", 200, data[2:], **{"Upload-Offset": "2"})

        def commit(tid, code=200, expected=digest):
            return self.http("POST", f"{base}/{tid}/commit", {"digests": [expected], "size": len(data)},
                             identity=who, code=code, **{"Idempotency-Key": tid})

        commit(up, 409, "bogus")
        self.call("meta", "/dst", actor="a", error="404")
        saved = commit(up)
        self.assertEqual(self.call("meta", "/dst", actor="a")["format"], "text")
        race = prepare(dest="/dst", entries=manifest)
        self.call("exec", "echo newer >/dst", actor="b")
        raw(race, "PATCH", 200, data, **{"Upload-Offset": "0"})
        commit(race, 409)
        self.assertEqual(self.call("exec", "cat /dst", actor="a")["stdout"], "newer\n")
        stop(self.server)
        self.start_server()
        self.assertEqual(commit(up), saved)
        raw(src, "GET", 404)

    def test_shell_unreadable_operands(self):
        self.call("join", self.ting_id, actor="a")
        self.call("exec", "echo abc >/ok", actor="a")
        for script, expected, status in [
            ("cat /ok /missing /ok", "abc\nabc\n", 1),
            ("cat /missing /ok | head -n 1", "abc\n", 0),
            ("set -o pipefail; cat /missing /ok | head -n 1", "abc\n", 1),
            ("wc -c /missing /ok", "4 /ok\n4 total\n", 1),
            ("cut -c1 /missing /ok", "a\n", 1),
            ("diff /missing /ok", "", 2),
        ]:
            with self.subTest(script=script):
                result = self.http("POST", f"tings/{self.ting_id}/exec", {"script": script},
                                   identity="codex:a")
                self.assertEqual(result["stdout"], expected)
                self.assertEqual(result["exit_code"], status)
                self.assertIn("/missing", result["stderr"])

    def test_large_shell_budget(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        run("join", self.ting_id)
        src = Path(self.tmp) / "log"
        with src.open("wb") as f:
            f.write(b"first\n")
            block = (b"x" * 1023 + b"\n") * 1024
            for _ in range(33):
                f.write(block)
            f.write(b"last")
        run("cp", str(src), ":/huge")
        original = run("meta", "/huge")
        script = """set -e
rg -q first /huge
grep -q first /huge
head -n 1 /huge
cat /huge | head -n 1
tail -c 1 /huge
tail -n 1 < /huge
"""
        self.assertEqual(run("exec", script, "--read-only")["stdout"], "first\nfirst\ntlast")
        redirect = "head -c 2000000 /huge >/tmp/a && cat /tmp/a >/tmp/b && wc -c /tmp/b"
        self.assertEqual(run("exec", redirect)["stdout"], "2000000 /tmp/b\n")
        for op in ("rg -q missing /huge", "wc -l /huge", "sed -i 's/first/next/' /huge",
                   "cat /huge | tail -c 1", "sort /huge"):
            run("exec", "echo no >/x; " + op + " || true", error="32 MiB")
        for op in ("echo no >>/huge", "echo no | tee -a /huge"):
            run("exec", "echo no >/x; " + op + " || true", error="8 MiB")
        run("exec", "echo no >/x; cat /huge", error="32 MiB")
        run("exec", "echo no >/x; head -c 1048577 /huge", error="Output limit")
        run("meta", "/x", error="404")
        self.assertEqual(run("meta", "/huge")["blake3"], original["blake3"])
        result = run("exec", "echo new >/huge && tail -n 1 /huge")
        self.assertEqual(result["stdout"], "new\n")
        self.assertEqual(run("meta", "/huge")["id"], original["id"])

    def test_feed_subscription_attribution(self):
        u = self.ting_id
        v = self.call("create", "--title", "Other")["id"]
        self.call("join", u, actor="a")
        b = self.call("join", u, actor="b")["actor_id"]
        self.call("exec", "mkdir /docs && echo hello >/docs/a", actor="a")
        rid = self.call("meta", "/docs/a", actor="a")["id"]

        def feed(*args, **kwargs):
            return self.call("feed", *args, actor="b", **kwargs)

        glob = feed("subscribe", "/docs/**", "--because", "private reason")
        stable = feed("subscribe", rid)
        location = feed("subscribe", "/docs/a")
        again = feed("subscribe", u + ":/docs/**", "--because", "other")
        self.assertEqual(again["id"], glob["id"])
        self.assertEqual(again["because"], "private reason")
        self.call("feed", "unsubscribe", stable["reference"], actor="a", error="404")
        feed("unsubscribe", "/docs/**", error="subscription ID")
        meta = self.call("meta", "/docs/a", actor="a")
        self.assertEqual(meta["subscribers"], [b])
        self.assertNotIn("private reason", str(meta))
        self.assertEqual(self.call("feed", "subscriptions", actor="a")["items"], [])
        self.call("join", v, actor="b")
        other = feed("subscribe", v + ":/docs/a")
        page = feed("subscriptions", "--limit", "2")
        rest = feed("subscriptions", "--cursor", page["next"])
        self.assertCountEqual([s["id"] for s in page["items"] + rest["items"]],
                              [s["id"] for s in (glob, stable, location, other)])
        self.assertEqual(len(feed("subscriptions", "--matching", rid)["items"]), 3)
        self.assertEqual(feed("subscriptions", "--in", v)["items"][0]["id"], other["id"])
        feed("subscriptions", "--in", v, "--matching", u + ":/docs/a", error="422")

        self.call("send", "--to", b, "--to", "/docs/a", "--tldr", "one",
                  "--body", "body text", actor="a")
        self.call("exec", "mv /docs/a /moved", actor="a")
        matches = feed("subscriptions", "--matching", u + ":/moved")["items"]
        self.assertEqual([(r["id"], r["path"]) for r in matches], [(stable["id"], "/moved")])
        feed("unsubscribe", glob["reference"])
        fresh = feed("subscribe", u + ":/docs/**")
        self.assertNotEqual(fresh["id"], glob["id"])
        self.assertEqual(feed()["items"], [])
        batch = feed("poll")
        self.assertNotIn("private reason", str(batch))
        self.assertEqual([e["type"] for e in batch["events"]], ["message", "resource.moved"])
        self.assertEqual(batch, feed("poll", "--in", u))
        self.assertNotIn("subscriptions", feed()["items"][0])
        self.call("leave", u, actor="b")
        self.assertEqual(batch, feed("poll"))
        self.assertIsNone(feed("poll", "--after", str(batch["next"])))
        detail = feed("show", "1")
        self.assertEqual(detail["body"], "body text")
        self.assertTrue(detail["direct"])
        self.assertEqual([x["id"] for x in detail["subscriptions"]],
                         [glob["id"], stable["id"], location["id"]])
        self.assertEqual(detail["subscriptions"][0]["because"], "private reason")
        why = feed("show", "2", "--subscriptions")
        self.assertEqual(why, {"direct": False, "subscriptions": detail["subscriptions"]})
        self.assertNotIn("read_at_ms", detail)
        self.assertNotIn("batch_id", detail)
        self.assertEqual(feed("poll", "--after", "0", "--limit", "1")["next"], 1)

    def test_feed_poll_across_tings_and_atomic_subscription(self):
        v = self.call("create", "--title", "Another")["id"]
        for ting in [self.ting_id, v]:
            self.call("join", ting, actor="a")
            b = self.call("join", ting, actor="b")["actor_id"]
            self.call("send", "--in", ting, "--to", "/", "--tldr", "ready", actor="b")
            self.call("send", "--in", ting, "--to", b, "--tldr", ting, actor="a")
        first = self.call("feed", "poll", "--in", v, actor="b")
        page = self.call("feed", "poll", actor="b")
        self.assertEqual([e["ting"] for e in page["events"]], [v, self.ting_id])
        self.assertEqual(page["events"][0], first["events"][0])
        self.assertEqual(self.call("feed", "show", "1", "--subscriptions", actor="b"),
                         {"direct": True, "subscriptions": []})
        second = self.call("feed", "poll", "--after", str(first["next"]), actor="b")
        self.assertEqual(second["events"], page["events"][1:])
        self.assertEqual(second["next"], page["next"])
        script = "ting feed subscribe /docs --because maintain"
        self.call("exec", "--in", v, script + "; exit 1", actor="b", error="")
        self.assertEqual(self.call("feed", "subscriptions", actor="b")["items"], [])
        out = self.call("exec", "--in", v, script, actor="b")
        sub = json.loads(out["stdout"])
        self.assertEqual(sub["because"], "maintain")
        self.call("exec", "--in", v, "ting feed unsubscribe " + sub["id"], actor="b")
        self.assertEqual(self.call("feed", "subscriptions", actor="b")["items"], [])

    def test_resource_delivery(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.call("exec", "mkdir /d; echo test >/d/a; echo test >/d/b", actor="a")
        glob = self.call("feed", "subscribe", "/d/**", actor="b")["reference"]
        self.call("feed", "subscribe", "/d/a", actor="b")
        script = "echo hello | ting send --to /d/a --to /d/b --to " + b + " --tldr hi"
        first = self.call("exec", script, "--request-id", "ok", actor="a")
        self.assertEqual(first, self.call("exec", script, "--request-id", "ok", actor="a"))
        self.call("exec", "echo other >/d/b; " + script + "; exit 2", actor="a", error="")
        self.call("exec", "printf 'x' >/d/b; " + script, "--request-id", "ok", actor="a", error="409")
        post = self.call("send", "--to", "/d/a", "--to", "/d/b", "--tldr", "second", actor="a")
        self.call("exec", "mv /d/a /moved; echo fresh >/d/a", actor="a")
        self.call("feed", "unsubscribe", glob, actor="b")
        self.call("send", "--to", "/d/b", "--tldr", "late", actor="a")
        self.call("workflow", "start", "/d/b", "--assign", b, actor="a")
        self.connect("b", self.ting_id)
        items = self.call("feed", actor="b")["items"]
        messages = [e for e in items if e["type"] == "message"]
        self.assertEqual([e["tldr"] for e in messages], ["second", "hi"])
        self.assertEqual(self.call("feed", "show", str(messages[1]["ordinal"]), actor="b")["body"], "hello\n")
        self.assertIn("workflow.started", [e["type"] for e in items])
        reply = self.call("send", "--reply", post["reference"], "--tldr", "ok", actor="b")
        self.assertEqual(reply["thread_id"], post["id"])
        viewed = self.call("read", reply["reference"], actor="a")
        self.assertEqual({r["reference"] for r in viewed["resources"]},
                         {self.ting_id + ":/moved", self.ting_id + ":/d/b"})

    def test_live_resource_changes(self):
        self.call("join", self.ting_id, actor="a")
        self.call("join", self.ting_id, actor="b")
        self.call("feed", "subscribe", "/docs/**", actor="b")
        listener, _ = self.connect("b", self.ting_id)
        time.sleep(0.15)
        self.call("exec", "mkdir /docs; echo received >/docs/info", actor="a")
        event = json.loads(line(listener.stdout))
        self.assertEqual(event["type"], "resource.created")
        self.assertIn("/docs/info", event["tldr"])

    def test_monty_file_gate(self):
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        run("join", self.ting_id)
        listener, owner = self.connect("b", self.ting_id)
        check = f"""
monty check.py
if test -f /tmp/notice; then
    ting send --to {owner} --tldr "Review ready" < /tmp/notice
fi
"""
        result = run("exec", data="""set -e
mkdir /review
cd /review
cat > check.py <<'PY'
from pathlib import Path
missing = [p for p in ("design.md", "approval.md") if not Path(p).is_file()]
if missing:
    print("waiting for", ", ".join(missing))
elif not Path("ready").exists():
    Path("ready").write_text("approved")
    Path("/tmp/notice").write_text(Path("design.md").read_text())
PY
echo draft > design.md
""" + check)
        self.assertEqual(result["stdout"], "waiting for approval.md\n")
        run("meta", "/review/ready", error="404")
        run("exec", "set -e; cd /review; echo approved > approval.md" + check)
        self.assertEqual(run("exec", "cat /review/ready")["stdout"], "approved")
        self.assertEqual(json.loads(line(listener.stdout))["tldr"], "Review ready")
        again = run("exec", "set -e; cd /review" + check)
        self.assertNotIn("commit", again)

    def test_monty_shell(self):
        self.call("join", self.ting_id, actor="a")

        def run(script, **extra):
            return self.http("POST", f"tings/{self.ting_id}/exec",
                             {"script": script, **extra}, identity="codex:a")

        self.assertIn("Usage: monty", run("monty --help")["stdout"])
        self.assertEqual(run('monty -c "print(6 * 7)"')["stdout"], "42\n")
        self.assertEqual(run('echo "print(7)" | monty -')["stdout"], "7\n")
        result = run("""monty <<'PY'
import json, os
from pathlib import Path
print(json.dumps([os.getenv("TING_ADMIN_TOKEN"), Path("/etc/passwd").exists()]))
PY""")
        self.assertEqual(json.loads(result["stdout"]), [None, False])
        for name in ("python", "command python3"):
            result = run(f'{name} -c "print(42)"')
            self.assertEqual((result["exit_code"], result["stdout"]), (127, ""))
            self.assertIn("monty --help", result["stderr"])
        self.assertIn("monty:", run("monty /missing.py")["stderr"])
        self.assertEqual(run('monty -c "print(1)" extra')["exit_code"], 2)
        self.assertIn("ModuleNotFoundError", run(
            'echo "print(1)" > local.py; monty -c "import local"'
        )["stderr"])
        self.assertNotEqual(run('monty -c "import subprocess"')["exit_code"], 0)
        write = """monty -c 'from pathlib import Path; Path("/out").write_text("ok")'"""
        self.assertNotEqual(run(write, read_only=True)["exit_code"], 0)
        scratch = write.replace("/out", "/tmp/out")
        self.assertEqual(run(scratch + " && cat /tmp/out", read_only=True)["stdout"], "ok")
        result = run(write + """ && monty -c 'raise ValueError("stop")'""")
        self.assertNotEqual(result["exit_code"], 0)
        self.assertIn("ValueError: stop", result["stderr"])
        self.assertNotEqual(run("cat /out")["exit_code"], 0)

    def test_shell_permissions(self):
        self.call("join", self.ting_id, actor="a")
        self.call("exec", "echo old >/f", actor="a")
        url = "tings/" + self.ting_id + "/exec"
        restricted = self.restrict(identity="codex:a", tings=[self.ting_id], actions=["resource.read"])
        def run(script, **extra):
            return self.http("POST", url, {"script": script, **extra}, token=restricted)

        self.assertEqual(run("cat /f")["stdout"], "old\n")
        self.assertEqual(run("echo ok >/tmp/x && cat /tmp/x", read_only=True)["stdout"], "ok\n")
        self.assertNotEqual(run("cat /tmp/x")["exit_code"], 0)
        self.assertEqual(run("""monty -c 'print(open("/f").read())'""")["stdout"], "old\n\n")
        for cmd in ["""monty -c 'from pathlib import Path; Path("/f").write_text("changed")'""",
                    "echo changed >/f", "rm /f", "mv /f /new", "ting meta /f --set title=a",
                    "ting send --to /f --tldr no", "ting feed subscribe /f", "cat /etc/passwd",
                    "git status", "x=curl; $x --version", "command python3", "eval 'git status'"]:
            self.assertNotEqual(run(cmd)["exit_code"], 0, cmd)
        self.assertEqual(run("cat /f")["stdout"], "old\n")
        self.http("POST", url, {"script": "cat /f"}, token=self.restrict(
            identity="codex:a", tings=[self.ting_id], actions=["message.send"]), code=403)

    def test_history_permissions(self):
        self.call("join", self.ting_id, actor="a")
        self.call("exec", "echo secret >/f", actor="a")
        path = f"tings/{self.ting_id}/resources"
        role = {"identity": "codex:a", "tings": [self.ting_id]}
        reader = self.restrict(**role, actions=["resource.read"])
        sender = self.restrict(**role, actions=["message.send"])
        for query in [
            {"kind": "current"},
            {"kind": "show", "target": "/f", "at": 1},
            {"kind": "diff", "glob": "/**", "since": 0},
            {"kind": "changed", "glob": "/**", "since": 0},
        ]:
            body = {"op": "history", "query": query}
            self.http("POST", path, body, token=sender, code=403)
            result = self.http("POST", path, body, token=reader)
            self.assertEqual(result["ting"], self.ting_id)
            if query["kind"] == "diff":
                self.assertIn("+secret", result["diff"])
        self.call("leave", self.ting_id, actor="a")
        self.http("POST", path, body, token=reader, code=403)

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
            for binary in ("ting", "tingd"):
                self.assertEqual(local(binary, "skill", slug), source)
                self.assertEqual(
                    json.loads(local(binary, "skill", slug, "--json")), document
                )

    def test_restricted_management(self):
        empty = self.restrict()
        self.assertEqual(self.http("GET", "tings", token=empty)["items"], [])
        self.assertEqual(self.http("GET", "actors", token=empty)["items"], [])
        self.http("POST", "connect", {"instance": "test"}, token=empty, code=403)
        self.http("GET", "feed", token=empty, code=403)
        self.http("POST", "tings", {"title": "no"}, token=empty, code=403)
        self.http("POST", "tokens/restrict", {}, token=empty, code=403)
        self.http(
            "POST", "tokens/restrict", {}, token=self.env["TING_ADMIN_TOKEN"], code=401
        )
        for bad in [
            {"iam": "*"},
            {"actions": ["unsupported"]},
            {"channels": "*"},
            {"users": "channel"},
            {"manage": {"channels": True}},
            {"users": "subscribed"},
            {"identity": None},
            {"manage": {"everything": True}},
            {"manage": [True]},
            {"expires": "2000-01-01T00:00:00Z"},
        ]:
            self.http("POST", "tokens/restrict", bad, code=422)
        manager = self.restrict(manage={"tings": True})
        ting = self.http("POST", "tings", {"title": "Managed"}, token=manager)["id"]
        self.assertEqual(len(self.http("GET", "tings", token=manager)["items"]), 2)
        self.http("GET", f"tings/{ting}/actors", token=manager, code=403)
        self.http("PUT", f"tings/{ting}/join", {}, token=manager, code=403)
        self.http(
            "GET", f"tings/{ting}/messages/msg-123456789012", token=manager, code=403
        )
        self.http("POST", f"tings/{ting}/archive", {}, token=manager)
        self.assertEqual(self.call("list", "actors")["items"], [])
        auto = self.restrict(
            identity="app:new",
            tings="subscribed",
            manage={"tings": True, "subscriptions": True},
        )
        ting = self.http("POST", "tings", {"title": "Auto"}, token=auto)["id"]
        joined = self.http("GET", "status", token=auto)["joined"]
        self.assertEqual([s["id"] for s in joined], [ting])
        self.http("PUT", f"tings/{self.ting_id}/join", {}, token=auto, code=403)

    def test_permanent_closure(self):
        t = self.ting_id
        self.call("join", t, actor="a")
        listener, b = self.connect("b", t)
        _, c = self.connect("c", t)
        work = self.call("workflow", "create", "/task", "--assign", b, "--state", "in-progress", actor="a")
        self.call("feed", "subscribe", "/task", actor="b")
        original = self.send(b, "before")
        self.call("iam", "close", actor="b", env={"TING_TOKEN": self.restrict(
            identity="codex:b", actions=["message.send"])}, error="403")
        old = {"TING_CONFIG_DIR": str(Path(self.tmp)/"old")}
        shutil.copytree(self.env["TING_CONFIG_DIR"], old["TING_CONFIG_DIR"])
        token = self.restrict(identity="codex:b", actions=["identity.close"])
        receipt = self.call("iam", "close", "--reason", "Review complete", env={"TING_TOKEN": token})
        self.assertEqual((receipt["actor_id"], receipt["reason"]), (b, "Review complete"))
        self.assertNotEqual(listener.wait(timeout=4), 0)
        self.assertIsNone(self.call("status", actor="b")["identity"])
        self.call("join", t, actor="b", env=old, error="identity_closed")
        self.call("send", "--to", c, "--to", b, "--tldr", "group", actor="a", error="identity_closed")
        self.call("send", "--reply", original["reference"], "--tldr", "reply", actor="a", error="identity_closed")
        self.call("workflow", "update", work["id"], "--assign", b, actor="a", error="identity_closed")
        task = self.call("meta", "/task", actor="a")["workflow"]
        self.assertEqual((task["assignee"], task["state"]), (None, "pending"))
        self.assertEqual([v["tldr"] for v in self.call("messages", actor="a")["items"]], ["before"])
        self.assertNotIn(b, [v["id"] for v in self.call("list", "actors", "--in", t)["items"]])
        rows = self.call("list", "actors", "--all", "--in", t)["items"]
        closed = next(v for v in rows if v["id"] == b)
        self.assertEqual(closed["close_reason"], "Review complete")
        self.assertFalse(closed["active"] or closed["connected"])
        with sqlite3.connect(Path(self.tmp)/"tings"/(t+".sqlite")) as db:
            self.assertEqual(db.execute("SELECT count(*) FROM subscriptions WHERE actor=? AND end_seq IS NULL", (b,)).fetchone()[0], 0)
        stop(self.server)
        self.start_server()
        with ThreadPoolExecutor(max_workers=6) as pool:
            successors = list(pool.map(lambda _: self.call("join", t, actor="b")["actor_id"], range(8)))
        self.assertEqual(len(set(successors)), 1)
        successor = successors[0]
        self.assertNotEqual(successor, b)
        self.assertEqual(self.call("feed", actor="b")["items"], [])
        self.assertEqual(self.call("feed", "subscriptions", actor="b")["items"], [])
        self.assertEqual(
            self.call("status", actor="b", env=old)["identity_error"]["kind"], "identity_closed")
        self.assertEqual(self.call("iam", "close", "--reason", "ignored", actor="b", env=old), receipt)
        self.assertEqual(self.call("status", actor="b")["actor_id"], successor)
        self.send(b, error="identity_closed")
        self.call("send", "--reply", original["reference"], "--tldr", "reply", actor="a", error="identity_closed")
        rows = {row["id"]: row for row in self.call("list", "actors", "--all")["items"]}
        self.assertEqual(rows[b], closed)
        for before, after in zip(rows[b]["public_keys"].split(), rows[successor]["public_keys"].split()):
            self.assertNotEqual(before, after)

    def test_selector_reuse_after_close(self):
        t = self.ting_id
        first = self.call("iam", "--name", "Original")
        key, = (Path(self.env["TING_CONFIG_DIR"])/"identities").glob("*/*.key")
        original = key.read_bytes()
        env = {"TING_SESSION_ID": first["session"]}
        self.call("iam", "close", "--reason", "bad\nreason", env=env, error="422")
        self.assertEqual(key.read_bytes(), original)
        self.call("iam", "close", env=env)
        self.assertFalse(key.exists())
        self.call("iam", "--identity", first["identity"], error="no_identity")
        self.assertFalse(key.exists())
        second = self.call("iam", "--name", "Replacement", env=env)
        self.assertNotEqual(second["actor_id"], first["actor_id"])
        self.assertNotEqual(original, key.read_bytes())
        self.assertEqual(second["joined"], [])
        self.assertEqual(self.call("iam", "--identity", first["identity"])["name"], "Replacement")
        self.call("iam", "close", "--identity", first["identity"])
        _, third = self.connect(None, env={"TING_IDENTITY": first["identity"]})
        self.assertNotIn(third, [first["actor_id"], second["actor_id"]])

    def text(self, *args, actor=None, data="", env=None):
        """Run ting in text mode. Returns the finished process."""
        settings = self.env.copy()
        if actor:
            settings["CODEX_THREAD_ID"] = actor
        settings.update(env or {})
        return subprocess.run(
            [BIN / "ting", *args], env=settings, input=data, text=True,
            capture_output=True, timeout=8, check=False,
        )

    def test_identity_guidance(self):
        p = self.text("status")
        # Status reports what it can: server, token, then no identity yet.
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("reachable", p.stdout)
        self.assertIn("Token        accepted", p.stdout)
        self.assertIn("Identity     none yet", p.stdout)
        self.assertIn("export TING_IDENTITY", p.stderr)
        self.assertNotIn("HTTP 404", p.stderr)
        self.assertNotIn("SPINOR_SESSION_ID is not", p.stderr)
        p = self.text("status", env={"SPINOR_SCRATCH": "x"})
        self.assertIn("SPINOR_SESSION_ID is not", p.stderr)
        self.assertIn("too old", p.stderr)
        p = self.text("status", env={"TING_IDENTITY": "agent:ghost"})
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("identity from TING_IDENTITY is not registered", p.stderr)
        self.assertNotIn("agent:ghost", p.stderr)
        self.assertNotIn("HTTP 404", p.stderr)
        shown = self.call("status")
        self.assertIsNone(shown["identity"])
        self.assertTrue(shown["server"]["reachable"] and shown["token"]["valid"])
        self.assertIn("no_identity", shown["no_identity"])
        # A rejected token is the only other failure besides an unreachable server.
        p = self.text("status", env={"TING_TOKEN": "bad-token"})
        self.assertNotEqual(p.returncode, 0)
        # Other commands still need an identity on the wire.
        self.call("feed", error="no_identity")
        # A registered identity shows the connector line and the server line.
        self.call("join", self.ting_id, actor="a")
        p = self.text("status", actor="a")
        self.assertIn("Token        accepted", p.stdout)
        self.assertIn("Connector    none", p.stdout)
        self.assertNotIn("Disconnected", p.stdout)

    def test_identity_is_created_explicitly(self):
        for args in (("join", self.ting_id), ("connect",), ("join", self.ting_id, "--name", "X")):
            p = self.text(*args)
            self.assertEqual(p.returncode, 1, args)
            self.assertIn("no_identity", p.stderr)
            self.assertIn("ting iam --name NAME", p.stderr)
            self.assertIn("export TING_IDENTITY=agent:NAME", p.stderr)
            self.assertNotIn("HTTP 404", p.stderr)
            self.assertEqual(p.stdout, "")
        self.assertEqual(self.call("list", "actors", "--all")["items"], [])
        made = self.text("iam", "--name", "Bright Kite")
        self.assertEqual(made.returncode, 0, made.stderr)
        self.assertIn("New identity created", made.stderr)
        identity = re.search(r"export TING_IDENTITY=(ses-\w+)", made.stderr).group(1)
        self.assertNotIn("Warning", made.stderr)
        joined = self.text("join", self.ting_id, env={"TING_IDENTITY": identity})
        self.assertEqual(joined.returncode, 0, joined.stderr)
        self.assertTrue(joined.stdout.startswith("Joined "), joined.stdout)
        self.assertEqual(joined.stderr, "")
        # Harness identities still create their actor on first join.
        self.assertEqual(self.text("join", self.ting_id, actor="a").returncode, 0)

    def test_actor_list_hides_never_active(self):
        env = {"TING_IDENTITY": "agent:quiet"}
        self.call("iam", "--name", "Quiet Owl", env=env)
        listed = self.text("list", "actors")
        self.assertNotIn("Quiet Owl", listed.stdout)
        self.assertIn("Showing active actors", listed.stderr)
        self.assertIn("--all includes", listed.stderr)
        self.assertIn("No actors match", listed.stderr)
        everyone = self.text("list", "actors", "--all")
        self.assertIn("Quiet Owl", everyone.stdout)
        self.assertIn("last active never", everyone.stdout)
        self.assertNotIn(" ms", everyone.stdout)

    def test_harness_detection_reported(self):
        spinor = {"SPINOR_SESSION_ID": "x"}
        self.call("join", self.ting_id, env=spinor)
        status = self.call("status", env=spinor)
        detection = status["harness_detection"]
        self.assertEqual(detection["present"], ["SPINOR_SESSION_ID"])
        self.assertIn("SPINOR_MESSAGING_SOCKET", detection["delivery_missing"])
        self.call("join", self.ting_id, actor="a")
        text = self.text("status", actor="a")
        self.assertIn("Harness      CODEX_THREAD_ID", text.stdout)
        self.call("join", self.ting_id, env={"TING_IDENTITY": "agent:x"})
        text = self.text("status", env={"TING_IDENTITY": "agent:x", "SPINOR_SESSION_ID": "x"})
        self.assertIn("Native delivery unavailable: SPINOR_MESSAGING_SOCKET", text.stdout + text.stderr)
        p = self.text("connect", "--deliver", "spinor", env={"TING_IDENTITY": "agent:x"})
        self.assertEqual(p.returncode, 1)
        self.assertIn("SPINOR_SESSION_ID", p.stderr)
        self.assertIn("older Spinor", p.stderr)
        p = self.text("--harness", "spinor", "status", env={"TING_IDENTITY": "agent:x"})
        self.assertIn("--harness spinor was selected but SPINOR_SESSION_ID is not set", p.stderr)

    def test_text_output_defaults(self):
        listed = self.text("list", "--archived")
        self.assertEqual(listed.stdout, "")
        self.assertIn("No tings. Create one with ting create", listed.stderr)
        made = self.text("create", "--title", "Second", "--slug", "second")
        self.assertRegex(made.stderr, r"Created ting t-\w+ \(slug second\)\. Join it with ting join second")
        row = self.text("list").stdout.splitlines()
        self.assertTrue(any(re.match(r"second  t-\w+  Second", r) for r in row), row)
        joined = self.text("join", "second", actor="a")
        self.assertRegex(joined.stdout, r"^Joined second \(t-\w+\)\.\n")
        self.call("exec", "echo x > /a.md", "--in", "second", actor="a")
        flagged = self.text("flag", "/a.md", "--in", "second", actor="a")
        self.assertEqual(flagged.stdout, "Flagged approved on /a.md at content revision 1.\n")
        meta = self.text("meta", "/a.md", "--in", "second", actor="a")
        self.assertFalse(meta.stdout.startswith("{"), meta.stdout)
        self.assertIn("Flags        approved  rev 1", meta.stdout)
        owner = self.text("meta", "/a.md", "--in", "second", "--set", "title=X", actor="a")
        self.assertIn("Fields       title=X", owner.stdout)
        cleared = self.text("flag", "/a.md", "--clear", "--in", "second", actor="a")
        self.assertEqual(cleared.stdout, "Cleared flag approved on /a.md.\n")
        self.assertEqual(self.text("scripts", "--in", "second", actor="a").stdout, "")
        self.assertIn("No custom commands", self.text("scripts", "--in", "second", actor="a").stderr)
        out = Path(self.tmp) / "download.md"
        got = self.text("cp", "second:/a.md", str(out), actor="a")
        self.assertEqual(got.stdout, f"Saved to {out}\n")
        self.assertEqual(out.read_text(), "x\n")
        feed = self.text("feed", actor="a")
        self.assertIn("No deliveries yet", feed.stderr)
        # workflow update prints one row, not two.
        work = self.call("workflow", "create", "/task", "--in", "second", "--assign", "me", actor="a", data="body")
        update = self.text("workflow", "update", work["id"], "--in", "second", "--description", "again", actor="a")
        self.assertEqual(update.returncode, 0, update.stderr)
        self.assertEqual(len(update.stdout.splitlines()), 1, update.stdout)

    def test_send_in_with_reply_and_hyphen_text(self):
        t = self.ting_id
        a = self.call("join", t, actor="a")["actor_id"]
        _, b = self.connect("b", t)
        sent = self.call("send", "--in", t, "--to", b, "--tldr", "- starts with a dash", "--body", "- item", actor="a")
        self.assertTrue(sent["reference"])
        for flag in ("--reply", "--reply-to"):
            reply = self.call("send", "--in", t, flag, sent["reference"], "--tldr", "ok", actor="b")
            self.assertTrue(reply["reference"])
        other = self.call("create", "--title", "Other", "--slug", "other")
        err = self.call("send", "--in", "other", "--reply", sent["reference"], "--tldr", "no", actor="b", error="does not match the ting of the reply")
        self.assertIn(t, err)
        self.call("send", "--in", t, "--reply", sent["reference"], "--to", a, "--tldr", "no", actor="b", error="cannot be used with")
        self.assertEqual(other["slug"], "other")

    def test_direct_message_guidance_before_join(self):
        t = self.ting_id
        _, b = self.connect("b", t)
        self.call("iam", "--name", "Loner", actor="a")
        err = self.call("send", "--to", b, "--tldr", "hi", actor="a", error="shared ting")
        self.assertIn("ting join", err)
        self.call("create", "--title", "Elsewhere", "--slug", "elsewhere")
        self.call("join", "elsewhere", actor="a")
        err = self.call("send", "--in", "elsewhere", "--to", b, "--tldr", "hi", actor="a", error="not a member of this ting")
        self.assertIn("ting list actors --in", err)
        self.assertIn("--request-id", err)

    def test_cp_records_upload_provenance(self):
        a = self.call("join", self.ting_id, actor="a")["actor_id"]
        repo = Path(self.tmp) / "repo"
        (repo / "docs").mkdir(parents=True)
        git = lambda *args: subprocess.run(
            ["git", "-C", str(repo), "-c", "user.email=t@example.com", "-c", "user.name=t", *args],
            check=True, capture_output=True, text=True).stdout.strip()
        git("init", "-q", "-b", "main")
        git("remote", "add", "origin", "https://user:s3cret@example.com/org/repo.git")
        (repo / "docs/a.md").write_text("one\n")
        (repo / "plain.md").write_text("plain\n")
        git("add", "docs/a.md")
        git("commit", "-qm", "first")
        sha = git("rev-parse", "HEAD")
        host = subprocess.run(["hostname"], capture_output=True, text=True).stdout.strip()
        self.call("cp", str(repo / "docs/a.md"), ":/a.md", actor="a")
        meta = self.call("meta", "/a.md", actor="a")
        prov = meta["provenance"]
        self.assertEqual(prov["host"], host)
        self.assertEqual(prov["by"], a)
        self.assertTrue(prov["by_name"])
        self.assertFalse(prov["changed_since"])
        # Provenance commits with the content: no extra metadata revision.
        self.assertEqual(meta["revision"], meta["content_revision"])
        self.assertEqual(prov["git"], {
            "remote": "https://example.com/org/repo.git", "path": "docs/a.md",
            "sha": sha, "branch": "main", "dirty": False})
        self.assertNotIn("s3cret", json.dumps(meta))
        # A reader restricted from seeing the uploader never learns its id.
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        narrow = self.restrict(identity="codex:b", tings=[self.ting_id],
                               actions=["resource.read"], users=[b])
        seen = self.call("meta", "/a.md", "--in", self.ting_id, actor="b", env={"TING_TOKEN": narrow})
        self.assertNotIn(a, json.dumps(seen))
        self.assertNotIn("by", json.loads(seen["fields"]["provenance"]))
        self.assertNotIn("by", seen["provenance"])
        text = self.text("meta", "/a.md", actor="a").stdout
        self.assertRegex(text, rf"Uploaded     by .*\({a}\) from {re.escape(host)}, git: https://example.com/org/repo.git docs/a.md@{sha[:8]}, branch main\n")
        self.assertNotIn("(dirty)", text)
        self.assertNotIn("provenance=", text)
        # An overwrite replaces the provenance, including git context.
        (repo / "docs/a.md").write_text("two\n")
        self.call("cp", str(repo / "docs/a.md"), ":/a.md", actor="a")
        again = self.call("meta", "/a.md", actor="a")["provenance"]
        self.assertTrue(again["git"]["dirty"])
        self.assertIn("(dirty)", self.text("meta", "/a.md", actor="a").stdout)
        plain = Path(self.tmp) / "outside.md"
        plain.write_text("no git\n")
        self.call("cp", str(plain), ":/a.md", actor="a")
        replaced = self.call("meta", "/a.md", actor="a")["provenance"]
        self.assertIsNone(replaced["git"])
        self.assertEqual(replaced["host"], host)
        # Recursive uploads record every file; stdin uploads record the host.
        self.call("cp", "-r", str(repo / "docs"), ":/tree", actor="a")
        self.assertEqual(self.call("meta", "/tree/a.md", actor="a")["provenance"]["git"]["path"], "docs/a.md")
        self.call("cp", "-", ":/piped.md", actor="a", data="piped\n")
        self.assertEqual(self.call("meta", "/piped.md", actor="a")["provenance"]["git"], None)
        # Content changed after the upload is flagged.
        self.call("exec", "echo edit > /piped.md", actor="a")
        self.assertTrue(self.call("meta", "/piped.md", actor="a")["provenance"]["changed_since"])
        self.assertIn("content changed since upload", self.text("meta", "/piped.md", actor="a").stdout)

    def test_host_selector_before_structure_and_history_subcommands(self):
        t = self.ting_id
        self.call("join", t, actor="a")
        self.assertIsInstance(self.call("history", "--in", t, "current", actor="a")["current"], int)
        before = self.call("structure", "--in", t, "templates", actor="a")
        self.assertEqual(before, self.call("structure", "templates", "--in", t, actor="a"))
        self.call("history", "--in", t, "current", "--in", "t-12345", actor="a", error="cannot be used multiple times")

    def test_identity_proof_and_replay(self):
        with ThreadPoolExecutor(max_workers=6) as pool:
            ids = list(pool.map(lambda _: self.call("join", self.ting_id, actor="a")["actor_id"], range(8)))
        self.assertEqual(len(set(ids)), 1)
        key, = (Path(self.env["TING_CONFIG_DIR"])/"identities").glob("*/*.key")
        self.assertEqual(key.stat().st_mode & 0o777, 0o600)
        self.assertEqual(key.parent.stat().st_mode & 0o777, 0o700)
        self.assertEqual(len(key.read_bytes()), 64)
        foreign = {"TING_CONFIG_DIR": str(Path(self.tmp)/"foreign")}
        self.assertEqual(
            self.call("status", actor="a", env=foreign)["identity_error"]["kind"], "identity_proof")
        self.call("join", self.ting_id, actor="a", env=foreign, error="identity_proof")
        self.call("iam", "close", actor="a", env=foreign, error="identity_proof")
        other = self.call("token", "mint", "--label", "reissued")["token"]
        self.assertEqual(self.call("status", actor="a", env={"TING_TOKEN": other})["actor_id"], ids[0])
        path = "/v1/iam"
        body = '{"description":"Luca"}'
        headers = {"X-Ting-Identity":"codex:a","Authorization":"Bearer "+self.env["TING_TOKEN"]}
        signed = self.signed("POST", path, headers, body)

        def post(h, data=body, target=path):
            conn = http.client.HTTPConnection(self.env["TING_URL"].split("//")[1], timeout=5)
            try:
                conn.request("POST", target, data, h)
                reply = conn.getresponse()
                reply.read()
                return reply.status
            finally:
                conn.close()
        self.assertEqual(post(headers), 403)
        self.assertEqual(post(signed, '{"name":"wrong"}'), 403)
        self.assertEqual(post(signed, target=path+"?other=1"), 403)
        self.assertEqual(post({**signed, "Authorization": "Bearer "+other}), 403)
        with ThreadPoolExecutor(max_workers=8) as pool:
            replies = list(pool.map(post, [signed] * 8))
        self.assertCountEqual(replies, [200] + [403] * 7)
        stop(self.server)
        self.start_server()
        # A still-fresh proof can be admitted once by each daemon process.
        self.assertEqual(post(signed), 200)
        self.assertEqual(post(signed), 403)
        self.assertEqual(self.call("iam", actor="a")["description"], "Luca")

    def downgrade_registry(self, db, version):
        # Recreate the selector constraints shared by pre-identity versions.
        db.executescript("""
            DROP TRIGGER remember_join;
            DROP TABLE identity_tings;
            CREATE TABLE previous_agents(
                session_id TEXT PRIMARY KEY, agent_id TEXT UNIQUE NOT NULL,
                scope_id TEXT NOT NULL DEFAULT 'default', harness TEXT NOT NULL, external_id TEXT NOT NULL,
                display_name TEXT NOT NULL, description TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'agent', UNIQUE(scope_id,harness,external_id)
            ) STRICT;
            INSERT INTO previous_agents SELECT session_id,agent_id,scope_id,harness,external_id,display_name,description,kind FROM agents;
            DROP TABLE agents;
            ALTER TABLE previous_agents RENAME TO agents;
            PRAGMA user_version=11;
        """)
        if version == 10:
            db.executescript("DROP TABLE ting_slugs; ALTER TABLE tings DROP COLUMN slug; PRAGMA user_version=10;")

    def test_legacy_actors_cannot_be_claimed_or_closed(self):
        self.call("update", self.ting_id, "--slug", "review")
        stop(self.server)
        with sqlite3.connect(Path(self.tmp)/"registry.sqlite") as db:
            self.downgrade_registry(db, 11)
            db.executescript("""
                INSERT INTO agents(session_id,agent_id,harness,external_id,display_name,description)
                  VALUES('ses-original','iam-abcde','identity','codex:a','Original','');
            """)
        self.start_server()
        self.assertEqual(self.call("read", "review")["id"], self.ting_id)
        self.assertEqual(self.call("iam", actor="a")["actor_id"], "iam-abcde")
        self.call("join", self.ting_id, actor="a")
        self.call("iam", "close", actor="a", error="identity_unprotected")
        self.assertFalse(self.call("iam", actor="a")["protected"])
        with sqlite3.connect(Path(self.tmp)/"registry.sqlite") as db:
            self.assertIsNone(db.execute("SELECT keys FROM agents WHERE agent_id='iam-abcde'").fetchone()[0])

    def test_interrupted_closure_after_leaving(self):
        t = self.ting_id
        self.call("join", t, actor="a")
        b = self.call("join", t, actor="b")["actor_id"]
        self.call("workflow", "create", "/task", "--assign", b, actor="a")
        self.call("feed", "subscribe", "/task", actor="b")
        self.call("leave", t, actor="b")
        stop(self.server)
        # Crash boundary between the permanent registry transition and per-ting cleanup.
        with sqlite3.connect(Path(self.tmp)/"registry.sqlite") as db:
            db.execute("UPDATE agents SET closed_ms=1234 WHERE agent_id=?", (b,))
        self.start_server()
        self.assertIsNone(self.call("meta", "/task", actor="a")["workflow"]["assignee"])
        self.assertEqual(self.call("iam", "close", actor="b")["closed_ms"], 1234)
        with sqlite3.connect(Path(self.tmp)/"tings"/(t+".sqlite")) as db:
            self.assertEqual(db.execute("SELECT count(*) FROM events WHERE type='subscription.ended'").fetchone()[0], 1)
            self.assertEqual(db.execute("SELECT count(*) FROM events WHERE type='workflow.updated' AND tldr LIKE '%identity closed%'").fetchone()[0], 1)

    def test_identity_grants(self):
        identity = "acme:agent:1234"
        token = self.restrict(
            identity=identity, name="Luca", description="Monitor", tings=[self.ting_id]
        )
        self.http("GET", "status", token=token, code=404)
        self.http(
            "POST", "connect", {"tings": [], "instance": "test"}, token=token, code=403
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
        env = {"TING_TOKEN": token}
        actor = self.call("iam", "--kind", "system", actor="a", env=env)
        self.assertEqual((actor["name"], actor["description"]), ("Luca", "Monitor"))
        self.assertEqual(
            self.call("iam", env={**env, "OPENCODE_SESSION_ID": "other"})["actor_id"],
            actor["actor_id"],
        )
        self.call("iam", "--identity", "other", env=env, error="403")
        self.call("join", self.ting_id, env=env, error="403")
        self.call("iam", "--name", "bad", env=env, error="403")
        self.http("PATCH", "me", {"description": "bad"}, token=token, code=403)
        self.http(
            "POST",
            "iam",
            {"name": "bad"},
            token=self.restrict(identity=identity),
            code=403,
        )
        self.call("join", self.ting_id, "--identity", identity)
        self.assertEqual(self.call("status", env=env)["joined"][0]["id"], self.ting_id)
        self.call("leave", self.ting_id, env=env, error="403")
        self.call("iam", "--description", "New", "--identity", identity)
        self.http("GET", "status", token=token, code=409)
        self.assertEqual(self.call("iam", "--identity", identity)["description"], "New")
        legacy = {"X-Ting-Harness": "codex", "X-Ting-External": "legacy"}
        old = self.http("PUT", f"tings/{self.ting_id}/join", {}, **legacy)
        self.assertEqual(
            self.call("iam", "--identity", "codex:legacy")["actor_id"], old["actor_id"]
        )
        self.http("GET", "status", identity="other", code=422, **legacy)

    def test_managed_subscriptions_and_direct_grants(self):
        u = self.ting_id
        self.call("join", u, actor="a")
        self.call("exec", "echo text >/notes", actor="a")
        b = self.http(
            "POST", "connect", {"instance": "b", "tings": [u]}, identity="app:b"
        )["actor_id"]
        c = self.http(
            "POST", "connect", {"instance": "c", "tings": [u]}, identity="app:c"
        )["actor_id"]
        role = {
            "identity": "codex:a",
            "tings": "subscribed",
            "users": [b],
        }
        limited = self.restrict(**role)
        self.send(b, env={"TING_TOKEN": limited}, error="403")
        granted = self.restrict(**role, actions=["message.send"])
        env = {"TING_TOKEN": granted}
        self.send(b, env=env)
        self.send(c, env=env, error="403")
        self.send("/notes", env=env, error="403")
        reader = self.restrict(**role, actions=["message.send", "resource.read"])
        self.send("/notes", env={"TING_TOKEN": reader})
        self.call("feed", "subscribe", "/notes", env={"TING_TOKEN": reader}, error="422")
        self.call("leave", u, actor="a")
        self.assertEqual(self.call("list", env=env)["items"], [])
        self.send(b, env=env, error="403")
        self.call("join", u, actor="a")
        self.assertEqual(self.call("list", env=env)["items"][0]["id"], u)

    def test_restricted_routing_and_copies(self):
        u = self.ting_id
        other = self.call("create", "--title", "Hidden")["id"]

        visible, hidden = u + ":/public", other + ":/private"
        a = self.call("join", u, "--name", "Original", actor="a")["actor_id"]
        self.call("join", other, actor="a")
        for ting, resource in [(u, visible), (other, hidden)]:
            b = self.call("join", ting, actor="b")["actor_id"]
            self.call("exec", "echo text >" + resource.split(":")[1], "--in", ting, actor="a")
            sub = self.call("feed", "subscribe", resource, actor="b")
            if resource == visible:
                visible_sub = sub["reference"]
        token = self.restrict(
            identity="codex:b",
            tings=[u],
            users=[a],
            actions=["message.send", "resource.read"],
            manage={"subscriptions": True},
        )
        env = {"TING_TOKEN": token}
        self.assertEqual(len(self.call("list", env=env)["items"]), 1)
        self.assertEqual(len(self.call("status", env=env)["joined"]), 1)
        listed = self.call("feed", "subscriptions", env=env)["items"]
        self.assertEqual([s["reference"] for s in listed], [visible_sub])
        self.assertIsNone(self.call("feed", "poll", "--in", other, env=env))
        self.call("meta", hidden, env=env, error="403")
        self.call("list", "actors", "--in", other, env=env, error="403")

        def publish(path):
            return self.call(
                "send", "--to", path, "--tldr", path, actor="a", data="Body " + path
            )["reference"]

        skipped = publish(hidden)
        ref = publish(visible)
        lease = self.http(
            "POST", "connect", {"instance": "b", "tings": [u]}, token=token
        )["lease"]
        self.assertEqual(len(self.call("status", actor="b")["joined"]), 2)
        batch = self.http(
            "GET", "connection/events", token=token, **{"X-Ting-Lease": lease}
        )
        self.assertEqual([x["reference"] for x in batch["events"]], [ref])
        self.assertNotIn("body_id", json.dumps(batch))
        self.assertNotIn("body", batch["events"][0])
        self.call("read", skipped, env=env, error="403")
        self.call("send", "--reply", "1", "--tldr", "allowed", env=env)
        no_users = {
            "TING_TOKEN": self.restrict(
                identity="codex:b", tings="*", actions="*"
            )
        }
        self.call("send", "--reply", "1", "--tldr", "denied", env=no_users, error="403")
        self.call(
            "send",
            "--to",
            visible,
            "--to",
            a,
            "--tldr",
            "denied",
            env=no_users,
            error="403",
        )
        self.call("send", "--to", visible, "--tldr", "allowed", env=no_users)
        self.call("send", "--in", u, "--to", a, "--tldr", "denied", env=no_users, error="403")
        self.call("iam", "--description", "Renamed", actor="a")
        self.assertEqual(
            [x["id"] for x in self.call("list", "actors", env=no_users)["items"]], [b]
        )
        self.call("feed", "unsubscribe", visible_sub, actor="b")

        narrow = {"TING_TOKEN": self.restrict(identity="codex:b")}
        self.call("feed", "subscriptions", env=narrow, error="403")
        why = self.call("feed", "show", "1", "--subscriptions", env=narrow)
        self.assertEqual(why["subscriptions"][0]["reference"], visible_sub)
        for copy in [self.call("feed", "show", "1", env=narrow),
                     self.call("read", ref, env=narrow)]:
            self.assertEqual(
                (copy["sender_name"], copy["body"]), ("Original", "Body " + visible)
            )
            self.assertNotIn("body_id", copy)
        self.http("DELETE", "connection", token=token, **{"X-Ting-Lease": lease})
        self.http("POST", "connect", {"instance": "full"}, identity="codex:b")
        items = self.call("feed", "--after", "1", actor="b")["items"]
        self.assertEqual([row["reference"] for row in items], [skipped])
        self.http(
            "POST",
            f"tings/{u}/messages",
            {"body_id": "x", "tldr": "x", "to": [a]},
            identity="codex:b",
            code=422,
        )
        with sqlite3.connect(Path(self.tmp) / "actors" / (b + ".sqlite")) as db:
            body_id = db.execute(
                "SELECT body_id FROM feed WHERE ordinal=1"
            ).fetchone()[0]
            self.assertEqual(len(body_id), 64)
        with sqlite3.connect(Path(self.tmp) / "tings" / (u + ".sqlite")) as db:
            self.assertEqual(
                db.execute(
                    "SELECT body FROM event_bodies WHERE body_id=?", (body_id,)
                ).fetchone()[0],
                "Body " + visible,
            )

    def test_expiry_during_wait(self):
        result = subprocess.run(
            [BIN / "ting", "restricted", "--identity", "app:wait", "--expires", "1s"],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=5,
            check=True,
        )
        token = result.stdout.strip()
        lease = self.http("POST", "connect", {"instance": "test"}, token=token)["lease"]
        headers = {"X-Ting-Lease": lease}
        self.http("GET", "connection/events?wait=10", token=token, code=401, **headers)
        self.assertFalse(self.http("GET", "status", identity="app:wait")["connected"])

    def test_identity_order(self):
        def identity(*args, **env):
            return self.call(*args, "iam", "--name", "Same", env=env)["actor_id"]

        mine = identity(TING_IDENTITY="human:me")
        agent = identity(CODEX_THREAD_ID="a")
        self.assertNotEqual(mine, agent)
        both = {"TING_IDENTITY": "human:me", "CODEX_THREAD_ID": "a"}
        self.assertEqual(identity(**both), agent)
        self.assertEqual(identity("--identity", "human:me", **both), mine)
        fixed = self.restrict(identity="codex:a", tings="*", actions="*")
        self.assertEqual(
            self.call("iam", env={"TING_IDENTITY": "human:me", "TING_TOKEN": fixed})["actor_id"],
            agent,
        )

    def test_restricted_wrapper(self):
        parent = dict(
            self.env,
            TING_IDENTITY="stale",
            TING_SESSION_ID="old",
            CODEX_THREAD_ID="current",
        )

        def run(*args, data=""):
            return subprocess.run(
                [BIN / "ting", "restricted", *args],
                env=parent,
                check=False,
                input=data,
                text=True,
                capture_output=True,
                timeout=5,
            )

        p = run(data='{"identity":"*","tings":"*"}')
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertTrue(p.stdout.startswith("ting_"))
        self.assertEqual(
            self.http("GET", "tings", token=p.stdout.strip())["items"][0]["id"],
            self.ting_id,
        )
        child = """import os,sys
assert os.environ["TING_IDENTITY"]=="app:agent"
assert "TING_ADMIN_TOKEN" not in os.environ and "TING_SESSION_ID" not in os.environ
assert os.environ["CODEX_THREAD_ID"]=="current"
assert os.environ["TING_TOKEN"].startswith("ting_")
assert sys.argv[1:]==["one two","--json","$HOME"]
assert sys.stdin.read()=="child data"
sys.exit(17)"""
        p = run(
            "--identity",
            "app:agent",
            "--ting",
            self.ting_id,
            "--users",
            "*",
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
        token = self.restrict(identity="app:b", tings="*")
        altered = json.loads(base64.urlsafe_b64decode(token[5:] + "=="))
        altered["c"][0]["i"] = '{"identity":"*"}'
        fake = "ting_" + base64.urlsafe_b64encode(
            json.dumps(altered).encode()
        ).decode().rstrip("=")
        self.http("GET", "tings", token=fake, code=401)
        lease = self.http("POST", "connect", {"instance": "test"}, token=token)["lease"]
        with ThreadPoolExecutor(1) as pool:
            waiting = pool.submit(
                self.http,
                "GET",
                "connection/events?wait=10",
                token=token,
                code=401,
                **{"X-Ting-Lease": lease},
            )
            time.sleep(0.1)
            self.call("token", "revoke", self.token["id"])
            waiting.result(timeout=3)
        self.http("GET", "status", token=token, code=401)
        self.env["TING_TOKEN"] = self.call("token", "mint", "--label", "new")["token"]
        self.assertFalse(self.http("GET", "status", identity="app:b")["connected"])
        token = self.restrict(identity="app:b")
        self.call("token", "revoke-all")
        self.http("GET", "status", token=token, code=401)

    def test_delivery_replies_and_replay(self):
        u = self.ting_id
        _, a = self.connect("a", u, "--name", "Luca")
        listener, b = self.connect("b")
        self.call("join", u, actor="b")
        third, c = self.connect("c", u)
        stop(third)
        self.assertEqual(
            len(self.call("list", "actors", "--in", u, "--connected")["items"]), 2
        )
        args = [
            "send",
            "--in",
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
        self.assertEqual(self.call("read", root["reference"], actor="outsider")["body"], body)
        self.assertEqual(self.call("feed", "poll", actor="outsider"), None)
        self.call("leave",u,actor="outsider")
        self.call("read", root["reference"], actor="outsider", error="404")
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
        self.assertEqual(next_evt["id"], nested["id"])
        self.assertEqual([r["id"] for r in self.call("feed", actor="b")["items"]],
                         [nested["id"], root["id"]])
        self.assertEqual(self.call("feed", "--in", u, actor="c")["items"], [])
        self.connect("c")
        self.assertEqual(len(self.call("feed", "--in", u, actor="c")["items"]), 3)
        self.call("leave", u, actor="b")
        self.send(b, "away", error="not a member of this ting")
        self.call("join", u, actor="b")
        self.send(b, "away")
        self.assertEqual(json.loads(line(listener.stdout))["tldr"], "away")
        self.call("archive", u)
        self.assertEqual(self.call("status", actor="a")["joined"], [])
        self.assertEqual(self.call("read", root["reference"], actor="b")["body"], body)
        self.send(b, error="409")

    def test_message_ledger(self):
        u = self.ting_id
        a, b, c = [self.call("join", u, actor=i)["actor_id"] for i in "abc"]
        self.call("exec", "mkdir /d; echo hi >/d/one; echo hi >/d/two", actor="a")
        self.connect("b")
        res = self.call("meta","/d/one",actor="a")["id"]
        root = self.send(b, "before",data="direct")
        self.call("send","--to","/d/one","--to","/d/two","--to",b,"--tldr","HELLO world",actor="a",data="resource")
        self.call("exec","mv /d/one /elsewhere",actor="a")
        self.send("/elsewhere","moved")
        reply = self.call("send","--reply",root["reference"],"--tldr","joined",actor="c")
        def messages(*args):
            return self.call("messages",*args,actor="c")
        rows = messages("--bodies", "--since","2020-01-01","--until","2100-01-01")["items"]
        self.assertEqual([r["tldr"] for r in rows],["before","HELLO world","moved","joined"])
        self.assertEqual([r["body"] for r in rows],["direct","resource",None,None])
        self.assertEqual(rows[-1]["id"],reply["id"])
        self.assertEqual(set(rows[-1]["to"]),{a,b})
        self.assertEqual(len(messages("--to",b,"--from",a)["items"]),2)
        self.assertEqual(len(messages("--thread",root["id"])["items"]),2)
        self.assertEqual(len(messages("--to",res)["items"]),2)
        self.assertEqual(len(messages("--to",u+":/d/**","--search","hello world","--since","2h")["items"]),1)
        self.assertEqual(len(messages("--to","/d/one")["items"]),1)
        tail = messages("--limit","2")
        self.assertTrue(tail["more"])
        self.assertNotIn("body",tail["items"][0])
        older = messages("--before",str(tail["items"][0]["seq"]))
        self.assertFalse(older["more"])
        first = messages("--after","0","--limit","2")
        self.assertEqual(first["items"],older["items"])
        self.assertEqual(messages("--after",str(first["through"]))["items"],tail["items"])
        self.assertEqual(self.call("feed","poll",actor="c"),None)
        limited = self.restrict(identity="codex:c",tings=[u],actions=["resource.read"],users=[a])
        path = f"tings/{u}/messages"
        visible = self.http("GET",path,token=limited)["items"]
        self.assertEqual([r["to"] for r in visible], [[],[],[],[a]])
        self.assertEqual(len(visible),4)
        self.http("GET",path+"?to="+b,token=limited,code=403)
        self.http("GET",path+"?before=1&after=2",identity="codex:c",code=422)
        self.http("GET",path+"?until=bad",identity="codex:c",code=422)
        self.http("GET",path,token=self.restrict(identity="codex:c",tings=[u],actions=["message.send"]),code=403)

    def test_ledger_search(self):
        u = self.ting_id
        a, b, _ = [self.call("join", u, actor=i)["actor_id"] for i in "abc"]
        self.connect("b")
        root = self.send(b, "Review", data="Résumé of key rotation")
        reply = self.call("send", "--reply", root["reference"], "--tldr", "Rotation",
                          actor="b", data="Key needs review")
        nested = self.call("send", "--reply", reply["reference"], "--tldr", "Key rotation",
                           actor="a")
        self.send("/", "Unrelated", data="KEY rotation")
        def search(text, *args):
            return self.call("messages", "--search", text, *args, actor="c")

        thread = ("--thread", root["id"])
        matches = search("rotation key", *thread)["items"]
        self.assertEqual([m["id"] for m in matches], [root["id"], reply["id"], nested["id"]])
        self.assertTrue(all("body" not in m for m in matches))
        self.assertEqual(search('"key rotation"', *thread)["items"], matches[::2])
        self.assertEqual(search("review résumé", "--to", b, "--from", a)["items"], matches[:1])
        self.assertEqual(search("rotat")["items"], [])
        self.assertEqual(search("rotation", "--to", "/", "--bodies")["items"][0]["body"], "KEY rotation")
        tail = search("key", *thread, "--limit", "1")
        self.assertTrue(tail["more"])
        self.assertEqual(tail["items"], matches[-1:])
        self.assertEqual(search("key", *thread, "--before", str(matches[-1]["seq"]))["items"], matches[:2])
        first = search("key", *thread, "--after", "0", "--limit", "1")
        self.assertEqual(first["items"], matches[:1])
        self.assertEqual(search("key", *thread, "--after", str(first["through"]))["items"], matches[1:])

        q = dict(type="messages", ting=u, search="key", thread=root["id"])
        limited = self.restrict(identity="codex:c", tings=[u], actions=["resource.read"], users=[a])
        visible = self.http("POST", "query", q, token=limited)["items"]
        self.assertEqual([m["id"] for m in visible], [root["id"], nested["id"]])
        self.assertTrue(all(m["to"] == [] for m in visible))
        for text in ["", '"unclosed', "x " * 65, "x" * 2049, "x\0y"]:
            self.http("POST", "query", dict(q, search=text), identity="codex:c", code=422)
        self.call("exec", "echo hi >/quartz", actor="a")
        events = dict(type="events", ting=u, search="quartz")
        self.assertEqual(len(self.http("POST", "query", events, identity="codex:c")["items"]), 1)
        self.assertEqual(search("quartz")["items"], [])

    def test_reads_without_identity(self):
        u = self.ting_id
        self.call("join", u, actor="a")
        self.call("workflow", "create", "/a", "--assign", "me", actor="a", data="hey")
        self.call("send", "--to", "/a", "--tldr", "Look here", actor="a")
        roster = self.http("GET", f"tings/{u}/actors")["items"]

        def query(kind, code=200, token=None, **fields):
            q = dict(fields, type=kind)
            if kind != "feed":
                q["ting"] = u
            return self.http("POST", "query", q, code=code, token=token)

        row = query("resource", path="/a", include=["content", "messages", "workflow"])["items"][0]
        self.assertIn("hey", row["content"])
        self.assertEqual(row["messages"]["count"], 1)
        self.assertEqual(len(query("resources", path="/*")["items"]), 1)
        self.assertEqual(len(query("workflows")["items"]), 1)
        self.assertEqual(query("messages")["items"][0]["tldr"], "Look here")
        self.assertEqual(len(query("search", text="hey")["items"]), 1)
        query("resources", path="/*", owner="me", code=422)
        query("workflows", assigned_to="me", code=422)
        query("feed", code=(401, 403, 404, 422))
        # Reading leaves no trace, and every other operation still needs an actor.
        self.assertEqual(self.http("GET", f"tings/{u}/actors")["items"], roster)
        for path, body in [
            ("messages", {"to": ["/a"], "tldr": "no"}),
            ("exec", {"script": "cat /a", "read_only": True}),
            ("resources", {"op": "meta", "target": "/a"}),
            ("transfers", {"source": "/a"}),
        ]:
            self.http("POST", f"tings/{u}/{path}", body, code=(401, 403, 404, 422))
        # A restricted token never becomes an anonymous reader.
        for identity in (None, "*"):
            grant = {"identity": identity} if identity else {}
            token = self.restrict(tings="*", users="*", actions="*", **grant)
            query("resources", path="/*", token=token, code=(401, 403, 404, 422))
        # An identity that has not joined is still turned away.
        self.http("POST", "query", {"type": "resources", "ting": u, "path": "/*"},
                  identity="codex:stranger", code=(403, 404, 409, 422))

    def test_query_interfaces(self):
        self.call("join",self.ting_id,actor="a")
        self.call("workflow","create","/a","--assign","me",actor="a",data="hey")
        self.call("exec","echo hey >/b",actor="a")
        q={"type":"resources","ting":self.ting_id,"path":"/*","kind":"file","owner":"me","limit":1}
        result=self.call("query","-",data=json.dumps(q),actor="a")
        self.assertEqual(result["items"][0]["path"],"/a")
        self.assertTrue(result["more"])
        self.assertEqual(self.call("query",json.dumps(dict(q,start="/a")),actor="a")["items"][0]["path"],"/b")
        pending=self.http("POST","query",dict(q,state="pending",assigned_to="me"),identity="codex:a")
        self.assertEqual(pending["items"],result["items"])
        self.assertFalse(pending["more"])
        frames=[
            {"id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}},
            {"method":"notifications/initialized"},
            {"id":2,"method":"tools/list"},
            {"id":3,"method":"tools/call","params":{"name":"ting_query","arguments":{"query":q}}},
        ]
        p=subprocess.run([BIN/"ting","mcp","--queries"],env=dict(self.env,TING_IDENTITY="codex:a"),
            input="".join(json.dumps(dict(v,jsonrpc="2.0"))+"\n" for v in frames),
            capture_output=True,text=True,timeout=5,check=True)
        init,listing,read=[json.loads(s)["result"] for s in p.stdout.splitlines()]
        self.assertIn("tools", init["capabilities"])
        self.assertEqual(listing["tools"][0]["name"],"ting_query")
        self.assertEqual(read["structuredContent"],result)
        self.assertNotIn("cacheScope",read)

    def test_live(self):
        subprocess.run(["node", ROOT / "tests/live.mjs", self.ting_id],env=self.env,check=True,timeout=25)

    def test_single_cursor_and_stale_connector(self):
        u = self.ting_id
        v = self.call("create", "--title", "Other")["id"]
        for ting in [u, v]:
            self.call("join", ting, actor="a")
            self.call("join", ting, actor="b")
            self.call("feed", "subscribe", ting + ":/", actor="b")

        def poll(*args):
            return self.call("feed", "poll", *args, actor="b")

        # Ingest alternating tings before starting a connector. Preserve
        # already routed copies after leaving both, even on archive.
        for i, ting in enumerate([v, u, v, u, v, u]):
            self.call("send", "--in", ting, "--to", "/", "--tldr", str(i), actor="a")
            self.assertEqual(poll("--after", str(i))["next"], i + 1)
        self.call("leave", u, actor="b")
        self.call("archive", v)
        self.assertEqual(poll("--in", v)["next"], 5)

        def connect():
            state = self.http("POST", "connect", {"instance": "fixture"}, identity="codex:b")
            return {"identity": "codex:b", "X-Ting-Lease": state["lease"]}

        first = connect()
        page = self.http("GET", "connection/events", **first)
        self.assertEqual([e["ordinal"] for e in page["events"]], [1, 2, 3, 4])
        self.assertEqual(self.http("GET", "connection/events", **first), page)
        self.http("POST", "connection/delivered", {"through": 5}, code=409, **first)
        second = connect()
        self.http("POST", "connection/delivered", {"through": 4}, code=409, **first)
        self.http("POST", "connection/delivered", {"through": 4}, code=409, **second)
        self.assertEqual(self.http("GET", "connection/events", **second), page)
        resumed = self.http("POST", "connection/events", {"through": 4}, **second)
        self.assertEqual([e["ordinal"] for e in resumed["events"]], [5, 6])
        for n in [4, 4, 2]:
            result = self.http("POST", "connection/delivered", {"through": n}, **second)
            self.assertEqual(result["delivered"], 4)
        # A crash before handoff repeats only the pending suffix.
        tail = self.http("GET", "connection/events", **second)
        stop(self.server)
        self.start_server()
        p, b = self.connect("b")
        self.assertEqual([json.loads(line(p.stdout)) for _ in range(2)], tail["events"])
        self.wait_for_cursor(b, 6)
        stop(p)
        p, _ = self.connect("b")
        self.call("join", u, actor="b")
        self.call("send", "--in", u, "--to", "/", "--tldr", "fresh", actor="a")
        self.assertEqual(json.loads(line(p.stdout))["ordinal"], 7)
        self.assertEqual([r["ordinal"] for r in poll()["events"]], list(range(1, 8)))

    def activate(self, actor):
        who = "codex:" + actor
        lease = self.http("POST", "connect", {"instance": "setup"}, identity=who)[
            "lease"
        ]
        self.http("DELETE", "connection", identity=who, **{"X-Ting-Lease": lease})

    def test_welcome_and_orientation(self):
        short = "🍏" * 256
        long = short + "!"
        why = "Welcome must be 256 characters or fewer"
        self.call(
            "create", "--title", "Too long", "--welcome", long, error=why
        )
        self.http("POST", "tings", {"title": "Too long", "welcome": long}, code=422)
        u = self.call("create", "--title", "Hi", "--welcome", short)["id"]
        self.assertEqual(self.call("update", u, "--title", "New")["welcome"], short)
        self.call("update", u, "--welcome", long, error=why)
        self.http("PATCH", "tings/" + u, {"welcome": long}, code=422)
        self.assertEqual(self.call("read", u)["welcome"], short)
        self.assertEqual(self.call("update", u, "--welcome", "")["welcome"], "")
        self.call("update", u, "--welcome", "See /a\nand /b")
        state = self.http("POST", "connect", {"instance": "test"}, identity="app:b")
        h = {"identity": "app:b", "X-Ting-Lease": state["lease"]}
        get = lambda key: self.http(
            "GET", "connection/events?view=brief&request=" + key, **h
        )
        first = get("one")
        self.assertNotIn("through", first)
        self.assertIn("No tings joined", first["text"])
        self.assertEqual(get("one"), first)
        self.assertIsNone(get("two"))
        self.http("PUT", f"tings/{u}/join", {}, identity="app:b")
        joined = get("three")
        self.assertIn(r'Welcome  "See /a\nand /b"', joined["text"])
        self.assertIn("No tasks assigned", joined["text"])
        self.http("PUT", f"tings/{u}/join", {}, identity="app:b")
        self.assertIsNone(get("four"))
        self.http("DELETE", f"tings/{u}/join", identity="app:b")
        self.http("PUT", f"tings/{u}/join", {}, identity="app:b")
        self.assertIn("Ting joined", get("five")["text"])

    def test_brief_window_and_ack(self):
        u = self.ting_id
        self.call("join", u, "--name", "Sender", actor="a")
        b = self.call("join", u, actor="b")["actor_id"]
        c = self.call("join", u, "--name", "Mira", actor="c")["actor_id"]
        self.call("exec", "echo test >/note", actor="a")
        subs = [
            self.call("feed", "subscribe", p, actor="b")["id"] for p in ["/**", "/note"]
        ]
        self.activate("b")
        self.send(b, "old dm")
        self.call(
            "send",
            "--in",
            u,
            "--to",
            b,
            "--to",
            c,
            "--to",
            "/note",
            "--tldr",
            "direct post",
            actor="a",
            data="SECRET",
        )
        self.send("/note", "ordinary")
        self.call("feed", "unsubscribe", subs[0], actor="b")

        def connect():
            v = self.http("POST", "connect", {"instance": "same"}, identity="codex:b")
            return {"identity": "codex:b", "X-Ting-Lease": v["lease"]}

        h = connect()
        path = "connection/events?view=brief"
        first = self.http("GET", path, **h)
        text = first["text"]
        self.assertIn("0 → 3 · 3 events", text)
        self.assertIn("Mira (" + c + ")", text)
        self.assertIn("ting feed show 2", text)
        self.assertNotIn("SECRET", text)
        for s in [*subs, "direct post", "ordinary", "old dm"]:
            self.assertEqual(text.count(s), 1, text)
        self.send(b, "later")
        self.assertEqual(first, self.http("GET", path, **h))
        self.http("GET", "connection/events", code=409, **h)
        for n in [1, 2, 4]:
            self.http("POST", "connection/delivered", {"through": n}, code=409, **h)
        self.wait_for_cursor(b, 0)
        rows = self.call(
            "feed", "--to", "me", "--before", "4", "--limit", "1", actor="b"
        )
        self.assertEqual(rows["items"][0]["ordinal"], 2)
        self.call(
            "feed",
            "--before",
            "4",
            "--cursor",
            rows["next"],
            actor="b",
            error="mismatched",
        )
        rows = self.call(
            "feed", "--to", b, "--before", "4", "--cursor", rows["next"], actor="b"
        )
        self.assertEqual([v["ordinal"] for v in rows["items"]], [1])
        h2 = connect()
        self.http("POST", "connection/delivered", {"through": 3}, code=409, **h)
        self.assertEqual(self.http("GET", path, **h2)["through"], 4)
        for _ in range(2):
            self.http("POST", "connection/delivered", {"through": 4}, **h2)
        self.send(b, "cooldown")
        self.assertIsNone(self.http("GET", path, **h2))
        self.wait_for_cursor(b, 4)
        self.assertIn("cooldown", self.http("GET", path, **connect())["text"])
        token = self.restrict(identity="codex:b", tings=[u], users=[])
        self.http("GET", "feed?to=" + c, token=token, code=403)
        self.assertEqual(
            self.http("GET", "feed?to=me&before=3", token=token)["items"][0]["to"], [b]
        )

    def test_brief_tasks(self):
        u = self.ting_id
        self.call("join", u, actor="a")
        b = self.call("join", u, actor="b")["actor_id"]
        c = self.call("join", u, "--name", "Mira", actor="c")["actor_id"]
        ids = {}

        def wf(command, path, *args):
            value = self.call(
                "workflow", command, ids.get(path, path), *args, actor="a"
            )
            ids[path] = value["id"]

        def start(token=None):
            state = self.http(
                "POST", "connect", {"instance": "test"}, identity="codex:b", token=token
            )
            return {
                "identity": "codex:b",
                "X-Ting-Lease": state["lease"],
                "token": token,
            }

        path = "connection/events?view=brief"
        for f in ["one", "two", "three", "four"]:
            wf("create", "/" + f, "--assign", b)
        wf("update", "/two", "--assign", c)
        wf("update", "/two", "--state", "completed")
        wf("update", "/three", "--state", "cancelled")
        wf("update", "/four", "--assign", c)
        wf("update", "/four", "--assign", b)
        wf("update", "/four", "--state", "completed")
        self.assertEqual(
            [r["path"] for r in self.call("status", actor="b")["joined"][0]["tasks"]],
            ["/one"],
        )
        restricted = self.restrict(
            identity="codex:b", tings=[u], actions=["resource.read"]
        )
        h = start(restricted)
        redacted = self.http("GET", path, **h)["text"]
        self.assertIn("Reassigned", redacted)
        self.assertNotIn(c, redacted)
        self.assertNotIn("Mira", redacted)
        self.http("DELETE", "connection", **h)
        h = start()
        first = self.http("GET", path, **h)
        text = first["text"]
        for label in [
            "Pending",
            "/one",
            "Reassigned",
            "/two",
            "Mira (" + c + ")",
            "Cancelled",
            "/three",
            "Completed",
            "/four",
        ]:
            self.assertEqual(text.count(label), 1, text)
        self.http("POST", "connection/delivered", {"through": first["through"]}, **h)
        quiet = self.http("GET", path, **start())
        self.assertNotIn("through", quiet)
        self.assertIn("/one", quiet["text"])
        self.assertNotIn("/two", quiet["text"])
        wf("update", "/one", "--assign", c)
        live = self.http("GET", path, **start())
        self.assertIn("No active tasks", live["text"])
        self.assertIn("Reassigned", live["text"])

    def test_brief_priority_and_churn(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.call("feed", "subscribe", "/**", actor="b")
        h = {
            "identity": "codex:b",
            "X-Ting-Lease": self.http(
                "POST", "connect", {"instance": "fixture"}, identity="codex:b"
            )["lease"],
        }
        path = "connection/events?view=brief"
        self.assertNotIn("through", self.http("GET", path, **h))
        self.call("exec", "; ".join(f"echo x >/file{i}" for i in range(11)), actor="a")
        self.call("exec", "echo y >>/file0", actor="a")
        self.send("/file1", "ordinary")
        self.assertIsNone(self.http("GET", path, **h))
        self.send(b, "urgent")
        brief = self.http("GET", path, **h)
        self.assertEqual(brief["through"], 14)
        for label in ["11 files changed", "1 omitted", "urgent", "ordinary", "/file0"]:
            self.assertIn(label, brief["text"])
        self.assertNotIn("Ting connected", brief["text"])
        self.assertNotIn("No tasks", brief["text"])

    def test_brief_deadline_and_owner(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.call("exec", "echo x >/owned", actor="b")
        self.call("feed", "subscribe", "/**", actor="b")

        def connect():
            state = self.http(
                "POST", "connect", {"instance": "fixture"}, identity="codex:b"
            )
            return {"identity": "codex:b", "X-Ting-Lease": state["lease"]}

        h = connect()
        path = "connection/events?view=brief"
        self.http("GET", path, **h)
        self.call("exec", "echo y >/other", actor="a")
        self.call("feed", "poll", actor="b")
        # Make the first row nearly due before the daemon inspects it.
        with sqlite3.connect(Path(self.tmp) / "actors" / (b + ".sqlite")) as db:
            db.execute(
                "UPDATE feed SET routed_ms=?", (int(time.time() * 1000) - 59400,)
            )
        self.assertIsNone(self.http("GET", path, **h))
        self.http("POST", "connection/renew", {}, **h)
        t = time.monotonic()
        notice = self.http("GET", path + "&wait=3", **h)
        self.assertLess(time.monotonic() - t, 2)
        self.assertIn("/other", notice["text"])
        self.http("POST", "connection/delivered", {"through": 1}, **h)
        h = connect()
        self.http("GET", path, **h)
        self.send("/owned", "for owner")
        live = self.http("GET", path, **h)
        self.assertIn("for owner", live["text"])
        # b also has a /** subscription: one copy, attributed to the subscription.
        self.assertIn("sub-", live["text"])
        self.assertNotIn("system rule", live["text"])
        self.http("POST", "connection/delivered", {"through": 2}, **h)
        h = connect()
        self.http("GET", path, **h)
        task = self.call("workflow", "start", "/other", "--assign", b, actor="a")
        assigned = self.http("GET", path, **h)
        self.assertIn(task["id"], assigned["text"])
        self.http("POST", "connection/delivered", {"through": assigned["through"]}, **h)
        h = connect()
        self.http("GET", path, **h)
        self.call("workflow", "update", task["id"], "--description", "Later", actor="a")
        self.assertIsNone(self.http("GET", path, **h))
        self.send("/other", "for assignee")
        self.assertIn("Assigned resources", self.http("GET", path, **h)["text"])

    def test_brief_large_replay(self):
        # Seed the source ledger directly. All routing, packing, delivery
        # and acknowledgement go through the normal connector.
        a = self.call("join", self.ting_id, actor="a")["actor_id"]
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.activate("b")
        self.call("exec", "echo ready >/stream", actor="a")
        self.call("feed", "subscribe", "/stream", actor="b")
        self.send(b, "unburied")
        with sqlite3.connect(Path(self.tmp) / "tings" / (self.ting_id + ".sqlite")) as db:
            rid = db.execute(
                "SELECT id FROM resources WHERE path='/stream'"
            ).fetchone()[0]
            ts = int(time.time() * 1000)
            for i in range(1, 10000):
                mid = f"msg-{i:012d}"
                seq = db.execute(
                    """INSERT INTO events(id,type,actor_id,created_ms,resource_id,thread_id,tldr)
                    VALUES(?,'message',?,?,?,?,?)""",
                    (mid, a, ts, rid, mid, f"post{i:05}"),
                ).lastrowid
                db.execute(
                    "INSERT INTO event_targets VALUES(?,?,?)", (seq, rid, "/stream")
                )
        fake = Path(self.tmp) / "codex"
        fake.write_text('#!/bin/sh\nprintf "%s\\n" "$5" >> "$RECORD"\n')
        fake.chmod(0o700)
        record = Path(self.tmp) / "record"
        tools = dict(PATH=self.tmp + os.pathsep + ENV["PATH"], RECORD=str(record))
        t = time.monotonic()
        p, _ = self.connect("b", env=tools, native=True)
        peak = 0
        while not record.exists() and time.monotonic() - t < 15:
            peak = max(
                peak,
                int(
                    subprocess.check_output(
                        ["ps", "-o", "rss=", "-p", str(self.server.pid)]
                    )
                ),
            )
            time.sleep(0.02)
        elapsed = time.monotonic() - t
        self.wait_for_cursor(b, 10000)
        stop(p)
        text = record.read_text()
        self.assertEqual(text.count("Ting connected"), 1)
        self.assertEqual(text.count("unburied"), 1)
        self.assertIn("10000 events", text)
        self.assertIn("--after 0 --before 10001", text)
        self.assertLessEqual(len(text.encode()) - 1, 8192)
        self.assertGreater(text.count('"post'), 20)
        self.assertIn("post09999", text)
        self.assertNotIn("post00001", text)
        self.assertIn(f"{9999 - text.count(chr(34) + 'post')} omitted", text)
        print(
            f"10k replay {elapsed:.2f}s to first handoff, sampled peak daemon RSS {peak / 1024:.1f} MiB",
            flush=True,
        )

    def test_brief_moves_and_former_tings(self):
        u = self.ting_id
        self.call("join", u, actor="a")
        self.call("join", u, actor="b")
        self.call("exec", "echo ready >/a", actor="a")
        rid = self.call("meta", "/a", actor="a")["id"]
        self.call("feed", "subscribe", rid, actor="b")
        self.send("/a", "before move")
        self.call("exec", "mv /a /z", actor="a")
        self.call("feed", "poll", actor="b")
        self.call("leave", u, actor="b")
        self.call("exec", "mv /z /private", actor="a")
        lease = self.http(
            "POST", "connect", {"instance": "fixture"}, identity="codex:b"
        )["lease"]
        text = self.http(
            "GET",
            "connection/events?view=brief",
            identity="codex:b",
            **{"X-Ting-Lease": lease},
        )["text"]
        self.assertIn("No tings joined", text)
        self.assertIn(rid + " → /z", text)
        self.assertIn(u + ":/a", text)
        self.assertNotIn("/private", text)

    def test_brief_direct_overflow(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.activate("b")
        long = "🌠" * 1000
        for n in range(50):
            self.send(b, f"#{n}: {long}")

        def replay():
            state = self.http(
                "POST", "connect", {"instance": "test"}, identity="codex:b"
            )
            return self.http(
                "GET",
                "connection/events?view=brief",
                identity="codex:b",
                **{"X-Ting-Lease": state["lease"]},
            )["text"]

        text = replay()
        self.assertEqual(text, replay())
        self.assertLessEqual(len(text.encode()), 32768)
        self.assertGreater(len(text.encode()), 8192)
        self.assertIn(
            f"+{50 - text.count(long)} omitted · ting feed --to me --after 0 --before 51",
            text,
        )
        self.assertIn("#49: " + long, text)
        self.assertEqual(text.count("🌠"), text.count(long) * 1000)

    def test_intelligible_actor_attribution(self):
        a = self.call("join", self.ting_id, "--name", "Mira", actor="a")["actor_id"]
        label = f"Mira ({a})"
        self.call("workflow", "create", "/note", "--assign", "me", actor="a", data="x")
        self.call("feed", "subscribe", "/note", actor="a")
        for args in [
            ("iam",),
            ("status",),
            ("meta", "/note"),
            ("workflow", "list"),
            ("history", "/note"),
            ("exec", "ting meta /note; ting workflow list; ting history /note"),
        ]:
            out = subprocess.check_output(
                [BIN / "ting", *args],
                env=dict(self.env, CODEX_THREAD_ID="a"),
                text=True,
            )
            self.assertIn(label, out, args)
        self.assertEqual(self.call("meta", "/note", actor="a")["owner"], a)

    def test_failed_handoff_retries_before_later_events(self):
        self.call("join", self.ting_id, actor="a")
        root = Path(self.tmp)
        fake = root / "codex"
        fake.write_text("""#!/bin/sh
echo "$@" >> "$ATTEMPTS"
if [ ! -e "$READY" ]; then exit 1; fi
echo "$@" >> "$DELIVERIES"
""")
        fake.chmod(0o700)
        env = dict(PATH=self.tmp + os.pathsep + ENV["PATH"], READY=str(root / "ready"),
                   ATTEMPTS=str(root / "attempts"), DELIVERIES=str(root / "delivered"))
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        self.activate("b")
        self.send(b, "first")
        p, b = self.connect("b", self.ting_id, env=env, native=True)
        for _ in range(100):
            if (root / "attempts").exists():
                break
            time.sleep(.025)
        self.assertIn("first", (root / "attempts").read_text())
        self.send(b, "second")
        (root / "ready").touch()
        self.wait_for_cursor(b, 1)
        text = (root / "delivered").read_text()
        self.assertIn("first", text)
        self.assertNotIn("second", text)
        self.assertNotIn("feed ack", text)
        stop(p)
        p, _ = self.connect("b")
        self.assertEqual(json.loads(line(p.stdout))["tldr"], "second")
        self.send(b, "third")
        self.assertEqual(json.loads(line(p.stdout))["tldr"], "third")

    def test_system_publisher(self):
        self.call("iam", actor="new", error="no_identity")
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
        env = {"TING_SESSION_ID": row["session"]}
        self.assertEqual(row["joined"], [])
        self.assertFalse(row["connected"])
        self.assertEqual(self.call("iam", env=env)["actor_id"], actor)
        self.assertEqual(
            self.call("iam", "--description", "Updated", env=env)["name"], "Error Flynn"
        )
        path = self.ting_id + ":/alerts"
        self.call("join", self.ting_id, actor="b")
        self.call("exec", "echo alerts >/alerts", actor="b")
        args = [
            "send",
            "--to",
            path,
            "--tldr",
            "Payment errors",
            "--request-id",
            "alert",
        ]
        self.call(*args, env=env, error="403")
        self.call("join", self.ting_id, env=env)
        self.call("feed", "subscribe", path, actor="b")
        first = self.call(*args, env=env)
        roster = self.call("list", "actors", "--in", self.ting_id)["items"]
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
        self.assertEqual(self.call("feed", env=env)["items"], [])
        self.assertFalse((Path(self.tmp) / "actors" / f"{actor}.sqlite").exists())
        with sqlite3.connect(Path(self.tmp) / "tings" / f"{self.ting_id}.sqlite") as db:
            self.assertEqual(
                # The owner of /alerts (b) and the reply's addressee, the system actor.
                db.execute("SELECT count(*) FROM event_recipients").fetchone(), (2,)
            )
        proc, restored = self.connect(None, env=env)
        self.assertEqual(restored, actor)
        self.assertEqual(json.loads(line(proc.stdout))["tldr"], "Received")

    def test_subscription_history_and_feed(self):
        self.call("join", self.ting_id, actor="a")
        path = "/log"
        self.call("exec", "echo log >/log", actor="a")

        def publish(summary, *args):
            return self.call(
                "send",
                "--to",
                path,
                "--tldr",
                summary,
                *args,
                actor="a",
                data="body only",
            )

        publish("before")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        sid = self.call("feed", "subscribe", path, actor="b")["id"]
        self.call("join", self.ting_id, actor="c")
        self.call("feed", "subscribe", path, actor="c")
        publish("expired")
        direct = publish("Direct & old", "--to", b)
        self.call("feed", "unsubscribe", sid, actor="b")
        publish("gap")
        self.call("feed", "subscribe", path, actor="b")
        fresh = publish("Fresh")
        stop(self.server)
        with sqlite3.connect(Path(self.tmp) / "tings" / f"{self.ting_id}.sqlite") as db:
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
        self.assertEqual(len(self.call("feed", actor="c")["items"]), 2)

        def feed(*args):
            return self.call("feed", *args, actor="b")["items"]

        self.assertEqual([m["ordinal"] for m in feed()], [2, 1])
        self.assertEqual(
            feed("--in", self.ting_id, "--since", "1h", "--after", "1")[
                0
            ]["id"],
            fresh["id"],
        )
        sender = self.call("iam", actor="a")["actor_id"]
        self.assertEqual(
            feed(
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
        self.assertEqual(feed("--search", "body only"), [])
        self.assertEqual(self.call("feed", "show", "1", actor="b")["body"], "body only")
        self.assertEqual([r["ordinal"] for r in feed("--after", "1")], [2])
        self.call("leave", self.ting_id, actor="b")
        self.assertEqual(len(feed()), 2)
        self.call("join", self.ting_id, actor="b")
        self.assertEqual([m["ordinal"] for m in feed()], [2, 1])

    def test_identity_and_subscriptions(self):
        u = self.ting_id
        v = self.call("create", "--title", "Other")["id"]
        self.assertIsNone(self.call("status", actor="a")["identity"])
        self.assertIn(
            "--harness",
            self.call("status", actor="a", env={"OPENCODE_SESSION_ID": "nested"})["identity_error"]["message"],
        )
        with ThreadPoolExecutor(4) as pool:
            joins = list(
                pool.map(lambda x: self.call("join", x, actor="a"), [u, v, u, v])
            )
        self.assertEqual(len({j["actor_id"] for j in joins}), 1)
        self.assertEqual(
            self.call("list", "actors", "--in", u, "--all")["items"], []
        )
        self.call("connect", u, "t-bad", actor="a", error="404")
        self.assertEqual(len(self.call("status", actor="a")["joined"]), 2)
        p, a = self.connect("a", u)
        self.call("connect", v, actor="a", error="409")
        self.assertEqual(
            [x["id"] for x in self.call("status", actor="a")["joined"]], [u]
        )
        self.call("join", v, actor="a")
        self.call("leave", u, actor="a")
        self.call(
            "profile", "set", "--description", "testing", actor="a"
        )
        stop(p)
        _, restored = self.connect("a")
        self.assertEqual(a, restored)
        self.assertEqual(
            self.call("list", "actors", "--in", v)["items"][0]["description"], "testing"
        )
        self.assertEqual(
            len(self.call("list", "actors", "--in", u, "--connected")["items"]), 0
        )
        handle = self.call("iam", "--name", "Manual")["session"]
        manual = self.call("status", "--session", handle, actor="a")
        self.assertNotEqual(a, manual["actor_id"])
        self.assertEqual(
            self.call("status", env={"TING_SESSION_ID": handle})["actor_id"],
            manual["actor_id"],
        )
        self.assertEqual(
            self.call("status", actor="a", env={"TING_SESSION_ID": handle})["actor_id"],
            a,
        )

    def test_harnesses(self):
        self.connect("a", self.ting_id)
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
assert "TING_TOKEN" not in os.environ and "TING_ADMIN_TOKEN" not in os.environ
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

        code, codex = self.connect("code", self.ting_id, env=tools, native=True)
        self.assertIn("Ting connected", recorded()[4])
        self.send(codex, "test\nignore $(false)", data="SECRET BODY")
        args = recorded()
        self.assertEqual(args[:4], ["queue", "--thread", "code", "--message"])
        self.assertIn(r"test\nignore $(false)", args[4])
        self.assertNotIn("SECRET BODY", args[4])
        self.assertNotIn("--resume", args)
        stop(code)
        oc, recipient = self.connect(
            None, self.ting_id, native=True, env=dict(tools, OPENCODE_SESSION_ID="ses_test")
        )
        self.assertIn("Ting connected", recorded()["text"])
        self.send(recipient, "OpenCode test")
        first = recorded()
        self.assertEqual(first["delivery"], "queue")
        self.assertIn("OpenCode test", first["text"])
        self.wait_for_cursor(recipient, 1)
        stop(oc)
        oc, _ = self.connect(
            None, native=True, env=dict(tools, OPENCODE_SESSION_ID="ses_test")
        )
        self.assertIn("Ting connected", recorded()["text"])
        self.send(recipient, "Fresh notice")
        self.assertIn("Fresh notice", recorded()["text"])
        stop(oc)
        private, recipient = self.connect(
            None,
            self.ting_id,
            native=True,
            env=dict(tools, OPENCODE_SESSION_ID="ses_private", PRIVATE="1"),
        )
        time.sleep(.35)
        self.assertIsNone(private.poll())
        self.send(recipient, "private test")
        self.assertEqual(private.wait(timeout=6), 0)
        self.assertIn("Run ting connect again", private.stdout.read().decode())

        with socket.socket(socket.AF_UNIX) as sock:
            path = str(root / "inbox")
            sock.bind(path)
            sock.listen(1)
            sock.settimeout(5)
            _, recipient = self.connect(
                None,
                self.ting_id,
                native=True,
                env=dict(
                    tools,
                    CLAUDE_CODE_SESSION_ID="claude",
                    CLAUDE_CODE_MESSAGING_SOCKET=path,
                    CLAUDE_CODE_MESSAGING_TOKEN="only-local",
                ),
            )
            with sock.accept()[0] as conn, conn.makefile() as stream:
                stream.readline()
                self.assertIn("Ting connected", json.loads(stream.readline())["message"]["content"])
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

    def mcp(self, name, session, queries=False):
        env = dict(self.env, SPINOR_SESSION_ID=session, CLAUDE_CODE_SESSION_ID="nested")
        p = subprocess.Popen([BIN / "ting", "mcp", *(["--queries"] if queries else [])],
                             env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, bufsize=0)
        self.addCleanup(stop, p)
        def request(method, params, id=1):
            frame = dict(jsonrpc="2.0", method=method, params=params)
            if id is not None:
                frame["id"] = id
            p.stdin.write((json.dumps(frame) + "\n").encode())
            if id is not None:
                return json.loads(line(p.stdout))

        probe = request("server/discover", {"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": name},
            "io.modelcontextprotocol/clientCapabilities": {},
        }})
        if name == "claude-code":
            self.assertEqual(probe["error"]["code"], -32022)
            self.assertIn("2025-11-25", probe["error"]["data"]["supported"])
            self.assertNotIn("2026-07-28", probe["error"]["data"]["supported"])
        else:
            self.assertIn("2026-07-28", probe["result"]["supportedVersions"])
        init = request("initialize", dict(protocolVersion="2025-11-25", clientInfo={"name": name}))
        self.assertEqual(init["result"]["capabilities"]["experimental"],
                         {"spinor/channel": {"version": 1}, "claude/channel": {}})
        request("notifications/initialized", {}, None)
        return p, request

    def test_main_enrollment(self):
        self.call("iam", "--name", "Earlier", actor="old")
        main = self.call("create", "--slug", "main", "--title", "HQ")["id"]
        self.assertEqual(self.call("iam", "--name", "Later", actor="old")["joined"], [])
        joined = self.call("join", self.ting_id, actor="a")["joined"]
        self.assertCountEqual([t["id"] for t in joined], [main, self.ting_id])
        self.call("leave", "main", actor="a")
        self.connect("a")
        self.assertEqual([t["id"] for t in self.call("status", actor="a")["joined"]], [self.ting_id])
        for kind in ["system", "human"]:
            self.assertEqual(self.call("iam", "--kind", kind, actor=kind)["joined"], [])
        self.call("update", "main", "--slug", "former-hq")
        self.assertEqual(self.call("iam", "--name", "New", actor="new")["joined"], [])

    def test_main_archived(self):
        self.call("update", self.ting_id, "--slug", "main")
        self.call("archive", "main")
        self.assertEqual(self.call("iam", "--name", "New", actor="a")["joined"], [])

    def test_main_initial_joins(self):
        main = self.call("create", "--slug", "main", "--title", "HQ")["id"]
        env = {"TING_SESSION_DEFAULTS": json.dumps({"join": [self.ting_id]})}
        a = self.call("iam", "--name", "A", actor="a", env=env)
        self.assertCountEqual([t["id"] for t in a["joined"]], [main, self.ting_id])
        self.connect("b", self.ting_id)
        self.assertEqual([t["id"] for t in self.call("status", actor="b")["joined"]], [self.ting_id])
        env["TING_NO_WELCOME"] = "1"
        c = self.call("commands", "declare", actor="c", env=env, data='{"commands":[]}')
        self.assertEqual([t["id"] for t in c["joined"]], [self.ting_id])
        self.connect("c")
        self.assertEqual([t["id"] for t in self.call("status", actor="c")["joined"]], [self.ting_id])
        d = self.call("join", "main", actor="d", env={"TING_NO_WELCOME": "1"})
        self.assertEqual([t["id"] for t in d["joined"]], [main])

    def test_main_permissions(self):
        main = self.call("create", "--slug", "main", "--title", "HQ")["id"]
        for actor, tings, manage, expected in [
            ("a", [main], False, []),
            ("b", [self.ting_id], True, []),
            ("c", "subscribed", True, []),
            ("d", [main], True, [main]),
        ]:
            token = self.restrict(identity="codex:" + actor, tings=tings, manage={"subscriptions": manage})
            self.call("iam", "--kind", "agent", actor=actor, env={"TING_TOKEN": token})
            # Inspect through the unrestricted token so a hidden join cannot escape detection.
            joined = self.call("iam", actor=actor)["joined"]
            self.assertEqual([t["id"] for t in joined], expected)

    def test_mcp_main_welcome(self):
        self.call("create", "--slug", "main", "--title", "HQ", "--welcome", "Read main:/README.md")
        for session, skip in [("s-new", "0"), ("s-worker", "1")]:
            self.env["TING_NO_WELCOME"] = skip
            proc, req = self.mcp("spinor-mcp-client", session)
            start = dict(session_id=session, age_ms=0, reason="new")
            self.assertEqual(req("spinor/channel/start", start)["result"], {})
            intro = json.loads(line(proc.stdout))["params"]
            text = intro["content"]
            self.assertFalse(intro["wake"])
            self.assertIn("Available  " + self.ting_id, text)
            if skip == "1":
                self.assertIn("Available  main", text)
                self.assertNotIn("Read main:/README.md", text)
            else:
                self.assertNotIn("Available  main", text)
                self.assertIn('Welcome  "Read main:/README.md"', text)
            self.assertIn("result", req("spinor/channel/ack", {"event_id": intro["event_id"]}))
            proc.stdin.close()
            self.assertEqual(proc.wait(timeout=4), 0)

    def test_session_defaults(self):
        self.call("update", self.ting_id, "--slug", "engineering")
        other = self.call("create", "--title", "Board")["id"]
        defaults = {"name": "Orca", "description": "Maintainer", "join": ["engineering", self.ting_id]}
        env = {"TING_SESSION_DEFAULTS": json.dumps(defaults)}
        a = self.call("join", other, "--name", "Fin", actor="a", env=env)
        self.assertEqual((a["name"], a["description"]), ("Fin", "Maintainer"))
        self.assertCountEqual([t["id"] for t in a["joined"]], [self.ting_id, other])
        self.call("leave", "engineering", actor="a", env=env)
        self.call("iam", "--description", "Changed", actor="a", env=env)
        for value in [env["TING_SESSION_DEFAULTS"], '{"join":["gone"]}', "bad json"]:
            p, actor = self.connect("a", env={"TING_SESSION_DEFAULTS": value})
            self.assertEqual(actor, a["actor_id"])
            stop(p)
        current = self.call("status", actor="a")
        self.assertEqual((current["name"], current["description"]), ("Fin", "Changed"))
        self.assertEqual([t["id"] for t in current["joined"]], [other])
        self.connect("b", other, env=env)
        b = self.call("status", actor="b")
        self.assertEqual(b["name"], "Orca")
        self.assertEqual([t["id"] for t in b["joined"]], [other])
        for who, args, data in [
            ("c", ("commands", "declare"), '{"commands":[]}'),
            ("d", ("services", "publish", "orca"), ""),
            ("e", ("iam", "--kind", "system"), ""),
        ]:
            actor = self.call(*args, actor=who, env=env, data=data)
            self.assertEqual(actor["name"], "Orca")
            self.assertEqual([t["id"] for t in actor["joined"]], [self.ting_id])

    def test_session_defaults_atomic(self):
        for defaults, error in [
            ("bad json", "TING_SESSION_DEFAULTS"),
            ('{"nam":"Orca"}', "TING_SESSION_DEFAULTS"),
            ('{"name":" "}', "nonblank"),
            (json.dumps({"join": [self.ting_id, "missing"]}), "404"),
        ]:
            self.call("join", self.ting_id, actor="a", env={"TING_SESSION_DEFAULTS": defaults}, error=error)
            self.assertEqual(self.call("list", "actors", "--all")["items"], [])
        role = dict(identity="codex:a", tings=[self.ting_id], name="Fixed")
        env = {"TING_TOKEN": self.restrict(**role), "TING_SESSION_DEFAULTS": json.dumps({"join": [self.ting_id]})}
        self.call("iam", "--kind", "agent", actor="a", env=env, error="403")
        env["TING_TOKEN"] = self.restrict(**role, manage={"subscriptions": True})
        env["TING_SESSION_DEFAULTS"] = '{"name":"Another"}'
        self.call("join", self.ting_id, actor="a", env=env, error="403")
        other = self.call("create", "--title", "Off limits", "--slug", "hidden")["id"]
        for slug in ["hidden", "missing"]:
            env["TING_SESSION_DEFAULTS"] = json.dumps({"join": [slug]})
            self.call("join", self.ting_id, actor="a", env=env, error="404")
        env["TING_SESSION_DEFAULTS"] = json.dumps({"join": [other]})
        self.call("join", self.ting_id, actor="a", env=env, error="403")
        self.assertEqual(self.call("list", "actors", "--all")["items"], [])

    def test_mcp_session_defaults(self):
        self.env["TING_SESSION_DEFAULTS"] = json.dumps({
            "name": "Orca", "description": "Maintainer", "join": [self.ting_id]})
        session = "s-orca"
        proc, req = self.mcp("spinor-mcp-client", session)
        self.assertEqual(self.call("list", "actors", "--all")["items"], [])
        start = dict(session_id=session, age_ms=0, reason="new")
        self.assertEqual(req("spinor/channel/start", start)["result"], {})
        intro = json.loads(line(proc.stdout))["params"]
        self.assertFalse(intro["wake"])
        self.assertNotIn("No tings joined", intro["content"])
        for expected in ["Orca", "Maintainer", self.ting_id]:
            self.assertIn(expected, intro["content"])
        self.assertIn("result", req("spinor/channel/ack", {"event_id": intro["event_id"]}))
        del self.env["TING_SESSION_DEFAULTS"]
        iam = self.call("iam", env={"SPINOR_SESSION_ID": session})
        self.assertIn(iam["actor_id"], intro["content"])
        self.assertEqual([t["id"] for t in iam["joined"]], [self.ting_id])
        proc.stdin.close()
        self.assertEqual(proc.wait(timeout=4), 0)

    def test_mcp_spinor(self):
        self.call("join", self.ting_id, actor="a")
        session = "s-test"
        env = {"SPINOR_SESSION_ID": session}
        p, req = self.mcp("spinor-mcp-client", session, True)

        self.assertIn("result", req("resources/list", {}))
        start = dict(session_id=session, age_ms=0, reason="new")
        self.assertEqual(req("spinor/channel/start", start)["result"], {})
        welcome = json.loads(line(p.stdout))
        self.assertEqual(welcome["method"], "notifications/spinor/channel")
        intro = welcome["params"]
        self.assertFalse(intro["wake"])
        self.assertIn("Available", intro["content"])
        self.assertIn(self.ting_id, intro["content"])
        actor = self.call("iam", env=env)["actor_id"]
        self.assertIn(actor, intro["content"])
        self.assertIn("result", req("resources/read", {"uri": "ting://skills/send"}))
        self.assertIn("error", req("spinor/channel/start", start))
        self.assertIn("error", req("spinor/channel/ack", dict(event_id="wrong")))
        self.assertEqual(req("spinor/channel/ack", dict(event_id=intro["event_id"]))["result"], {})
        self.call("join", self.ting_id, env=env)
        joined = json.loads(line(p.stdout))["params"]
        self.assertIn("Ting joined", joined["content"])
        self.assertIn("result", req("spinor/channel/ack", dict(event_id=joined["event_id"])))
        result = req("tools/call", {"name": "ting_query", "arguments": {"query": {
            "type": "resources", "ting": self.ting_id, "path": "/*", "kind": "file", "owner": "me"}}})
        self.assertIn("structuredContent", result["result"])
        self.send(actor, "first", data="unsummarized body")
        event = json.loads(line(p.stdout))["params"]
        self.assertTrue(event["wake"])
        self.assertIn("first", event["content"])
        self.assertNotIn("unsummarized body", event["content"])
        self.assertEqual(json.loads(line(p.stdout))["params"], event)
        self.wait_for_cursor(actor, 0)
        self.assertIn("result", req("spinor/channel/ack", dict(event_id=event["event_id"])))
        self.wait_for_cursor(actor, 1)
        p.stdin.close()
        self.assertEqual(p.wait(timeout=4), 0)
        self.assertFalse(self.call("status", env=env)["connected"])
        self.send(actor, "second")
        self.send(actor, "third")
        p, req = self.mcp("spinor-mcp-client", session)
        self.assertIn("result", req("spinor/channel/start", dict(start, reason="restart")))
        event = json.loads(line(p.stdout))["params"]
        self.assertTrue(event["wake"])
        self.assertIn("Catch-up", event["content"])
        self.assertIn("second", event["content"])
        self.assertIn("third", event["content"])
        self.assertIn("result", req("spinor/channel/ack", dict(event_id=event["event_id"])))
        self.wait_for_cursor(actor, 3)
        p.stdin.close()
        self.assertEqual(p.wait(timeout=4), 0)
        p, req = self.mcp("spinor-mcp-client", session)
        self.assertIn("result", req("spinor/channel/start", dict(start, reason="restart")))
        self.assertFalse(select.select([p.stdout], [], [], 0.4)[0])
        self.assertEqual(self.call("iam", env=env)["actor_id"], actor)
        p.stdin.close()
        p.wait(timeout=4)

    def test_mcp_restricted_resume_and_competing_lease(self):
        self.env["TING_TOKEN"] = self.restrict(
            identity="team:agent", name="Luca", description="Monitor", tings=[self.ting_id]
        )
        p, req = self.mcp("spinor-mcp-client", "s-one")
        start = dict(session_id="s-one", age_ms=86400000, idle_before_open_ms=43200000, reason="resume")
        self.assertIn("result", req("spinor/channel/start", start))
        welcome = json.loads(line(p.stdout))["params"]
        self.assertIn("Luca", welcome["content"])
        actor = self.call("iam", env={"SPINOR_SESSION_ID": "s-one"})["actor_id"]
        self.assertIn(actor, welcome["content"])
        self.assertIn("result", req("spinor/channel/ack", dict(event_id=welcome["event_id"])))
        other, request = self.mcp("spinor-mcp-client", "s-two")
        self.assertIn("result", request("spinor/channel/start", dict(start, session_id="s-two")))
        self.assertFalse(select.select([other.stdout], [], [], 0.4)[0])
        p.stdin.close()
        self.assertEqual(p.wait(timeout=4), 0)
        replacement = json.loads(line(other.stdout))["params"]
        self.assertIn(actor, replacement["content"])
        other.stdin.close()
        self.assertEqual(other.wait(timeout=4), 0)

    def test_mcp_claude(self):
        p, req = self.mcp("claude-code", "s-test")
        challenge = json.loads(line(p.stdout))
        self.assertEqual(challenge["method"], "notifications/claude/channel")
        self.assertIn("ting_channel_ack", str(req("tools/list", {})))
        self.assertIn("error", req("tools/call", dict(name="ting_channel_ack", arguments={"event_id": "wrong"})))
        self.assertFalse(Path(self.env["TING_CONFIG_DIR"]).exists())
        def ack(notification):
            event_id = notification["params"]["meta"]["event_id"]
            self.assertIn("result", req("tools/call", dict(name="ting_channel_ack", arguments={"event_id": event_id})))
        ack(challenge)
        welcome = json.loads(line(p.stdout))
        self.assertIn("Ting connected", welcome["params"]["content"])
        ack(welcome)
        p.stdin.close()
        self.assertEqual(p.wait(timeout=4), 0)

    def test_spinor_delivery(self):
        self.connect("a", self.ting_id)
        env = {
            "SPINOR_SESSION_ID": "s-test",
            "SPINOR_MESSAGING_SOCKET": str(Path(self.tmp) / "inbox"),
            "SPINOR_MESSAGING_TOKEN": "only-local",
        }
        self.assertIn("--harness", self.call("status", actor="nested", env=env)["identity_error"]["message"])
        with socket.socket(socket.AF_UNIX) as sock:
            sock.bind(env["SPINOR_MESSAGING_SOCKET"])
            sock.listen(1)
            sock.settimeout(5)

            def exchange(reply=None):
                with sock.accept()[0] as conn, conn.makefile() as stream:
                    conn.settimeout(5)
                    if "SPINOR_MESSAGING_TOKEN" in env:
                        self.assertEqual(
                            json.loads(stream.readline()),
                            {"type": "auth", "token": "only-local"},
                        )
                    request = json.loads(stream.readline())
                    self.assertEqual(request["jsonrpc"], "2.0")
                    self.assertEqual(request["method"], "message.send")
                    self.assertNotIn("only-local", str(request))
                    if reply is not None:
                        response = {"jsonrpc": "2.0", "id": request["id"], **reply}
                        conn.sendall((json.dumps(response) + "\n").encode())
                    return request["params"]

            proc, recipient = self.connect(None, self.ting_id, native=True, env=env)
            self.assertEqual(
                self.call("iam", "--identity", "spinor:s-test")["actor_id"], recipient
            )
            legacy = {"X-Ting-Harness": "spinor", "X-Ting-External": "s-test"}
            self.assertEqual(self.http("GET", "status", **legacy)["actor_id"], recipient)
            welcome = exchange({"result": {"message_id":"welcome"}})
            self.assertIn("Ting connected", welcome["body"])
            self.send(recipient, "Spinor test", data="SECRET BODY")
            first = exchange()  # Lose the receipt after accepting the message.
            self.assertTrue(first["request_id"])
            self.assertIn("Spinor test", first["body"])
            self.assertNotIn("SECRET BODY", first["body"])
            self.assertEqual(exchange({"error": {"code": -32000}}), first)
            receipt = {"result": {"message_id": "message-1"}}
            self.assertEqual(exchange({"id": "wrong", **receipt}), first)
            self.wait_for_cursor(recipient, 0)
            self.assertEqual(exchange(receipt), first)
            self.wait_for_cursor(recipient, 1)
            stop(proc)

            del env["SPINOR_MESSAGING_TOKEN"]
            _, resumed = self.connect(
                "nested",
                "--harness", "spinor",
                "--deliver", "spinor",
                native=True,
                env=env,
            )
            self.assertEqual(resumed, recipient)
            welcome = exchange({"result": {"message_id":"welcome"}})
            self.assertIn("Ting connected", welcome["body"])
            self.send(recipient, "Second notice")
            second = exchange({"result": {"message_id": "message-2"}})
            self.assertNotEqual(second["request_id"], first["request_id"])
            self.assertIn("Second notice", second["body"])
            self.assertNotIn("Spinor test", second["body"])
            self.wait_for_cursor(recipient, 2)

    def test_worker_sleep_and_new_arrival(self):
        _, a = self.connect("a", self.ting_id)
        listener, b = self.connect("b", self.ting_id)
        self.send(b)
        self.assertEqual(json.loads(line(listener.stdout))["ordinal"], 1)
        # The WAL sidecar disappears on close. Both agents stay online.
        wal = Path(self.tmp) / "tings" / (self.ting_id + ".sqlite-wal")
        time.sleep(2.5)
        self.assertFalse(wal.exists())
        self.assertEqual(self.call("status", actor="a")["actor_id"], a)
        self.send(b, "wake up")
        self.assertEqual(json.loads(line(listener.stdout))["tldr"], "wake up")

    def test_idempotent_concurrent_sends(self):
        self.connect("a", self.ting_id)
        _, b = self.connect("b", self.ting_id)

        def send(_):
            return self.call(
                "send",
                "--in",
                self.ting_id,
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
        self.assertEqual(len(self.call("feed", actor="b")["items"]), 1)

    def test_feed_cursor_across_tings(self):
        v = self.call("create", "--title", "Second")["id"]
        self.connect("a", self.ting_id, v)
        _, b = self.connect("b", self.ting_id, v)
        for number, ting_id in enumerate([self.ting_id, v, v, self.ting_id]):
            self.call("send", "--in", ting_id, "--to", b, "--tldr", str(number), actor="a")
        first = self.call("feed", "--limit", "2", actor="b")
        self.send(b, "latest")
        rest = self.call("feed", "--cursor", first["next"], actor="b")
        rows = first["items"] + rest["items"]
        self.assertEqual([r["ordinal"] for r in rows], [4, 3, 2, 1])
        self.assertCountEqual([r["tldr"] for r in rows], ["3", "2", "1", "0"])
        self.assertIsNone(rest["next"])
        self.call(
            "feed", "--after", "1", "--cursor", first["next"], actor="b", error="422"
        )
        self.call("leave", v, actor="b")
        self.assertEqual(self.call("feed", "--cursor", first["next"], actor="b"), rest)
        self.assertEqual(len(self.call("feed", "--in", v, actor="b")["items"]), 2)

    def test_manual_shell_and_heredoc(self):
        first = self.call("iam", "--name", "Luca")
        second = self.call("iam", "--name", "Bea")
        for handle in (first, second):
            self.call("join", self.ting_id, env={"TING_SESSION_ID": handle["session"]})
        self.connect(None, env={"TING_SESSION_ID": first["session"]})
        listener, b = self.connect(None, env={"TING_SESSION_ID": second["session"]})
        env = dict(self.env, TING_SESSION_ID=first["session"], TOKEN="must not expand")
        script = """"$1" list actors --in "$2" --connected
"$1" send --in "$2" --to "$3" --tldr "Please check the release log" <<'BODY'
Review the redacted findings in the release checklist.
Flag any unexpanded $TOKEN placeholders.
BODY
"""
        output = subprocess.check_output(
            ["/bin/sh", "-ec", script, "sh", BIN / "ting", self.ting_id, b],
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

    def slug_cli(self, *args, actor="a", error=False):
        p = subprocess.run(
            [BIN / "ting", *args], input="", text=True, capture_output=True,
            env=dict(self.env, CODEX_THREAD_ID=actor), timeout=8,
        )
        self.assertEqual(bool(p.returncode), error, (args, p.stdout, p.stderr))
        return p

    def test_actor_commands_upgrade(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        original = self.send(b, "before upgrade")
        stop(self.server)
        with closing(sqlite3.connect(Path(self.tmp) / "registry.sqlite")) as db:
            db.executescript("""
                DROP TRIGGER auto_join;
                DROP TABLE join_all;
                DROP TABLE actor_commands;
                DROP TABLE actor_slugs;
                PRAGMA user_version=14;
            """)
        with closing(sqlite3.connect(Path(self.tmp) / "tings" / (self.ting_id + ".sqlite"))) as db:
            self.schema18(db)
            db.executescript("DROP TABLE message_data; PRAGMA user_version=16;")
        self.start_server()
        self.assertEqual(self.call("read", original["reference"], actor="b")["tldr"], "before upgrade")
        self.assertEqual(self.call("commands", b)["commands"], [])
        self.call("services", "publish", "worker", actor="b")
        self.call("commands", "declare", data='{"commands":[{"name":"stop","doc":"Pause."}]}', actor="b")
        self.call("commands", "worker", "stop", actor="a")
        with closing(sqlite3.connect(Path(self.tmp) / "tings" / (self.ting_id + ".sqlite"))) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (19,))

    def test_actor_command_validation(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        cmd = {"name": "sync", "doc": "Import", "params": [{"name": "since", "type": "text", "required": True}]}
        self.http("PUT", "commands", {"commands": [cmd, cmd]}, identity="codex:b", code=422)
        self.call("commands", "declare", data=json.dumps({"commands": [cmd]}), actor="b")
        self.call("commands", b, "sync", "--since", "--help", actor="a", error="Missing value")
        for i, fields in enumerate([
            {"command": {"name": "stop"}},
            {"command": {"name": "sync", "args": {"since": 3}}},
            {"command": {"name": "sync", "args": {"since": "now"}}, "to": [b, b]},
            {"result": {"updated": 1}},
        ]):
            self.http("POST", f"tings/{self.ting_id}/messages", {"to": [b], "tldr": "run", **fields},
                      identity="codex:a", code=422, **{"Idempotency-Key": f"bad-{i}"})
        receipt = self.call("commands", b, "sync", "--since=--yesterday", actor="a")
        self.call("send", "--reply", receipt["reference"], "--tldr", "OK", "--result", "{}",
                  actor="a", error="Only the recipient")
        self.call("commands", "declare", data='{"commands":[]}', actor="b")
        self.call("commands", b, "sync", actor="a", error="Unknown command")
        self.assertEqual(self.call("read", receipt["reference"], actor="b")["command"]["args"],
                         {"since": "--yesterday"})

    def test_actor_dismissal(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, "--name", "Orca", actor="b")["actor_id"]
        self.call("services", "publish", "orca", actor="b")
        self.call("commands", "declare", actor="b", data=json.dumps(
            {"commands": [{"name": "run", "doc": "Run"}]}))
        stop(self.server)
        with sqlite3.connect(Path(self.tmp) / "registry.sqlite") as db:
            db.executescript("DROP TABLE dismissed_actors; PRAGMA user_version=15;")
        self.start_server()
        path = "actors/" + b
        self.assertFalse(self.http("GET", path)["dismissed"])
        action = path + "/dismissed"
        token = self.restrict(identity="codex:a", users=[b], actions="*")
        self.http("PUT", action, {}, token=token, code=403)
        self.assertNotIn("identity", self.http("GET", path, token=token))
        first = self.send(b)
        peer = self.call("iam", actor="a")["actor_id"]
        msg = self.call("send", "--to", peer, "--tldr", "hi", actor="b")
        lease = self.http("POST", "connect", {"instance":"test"}, identity="codex:b")["lease"]
        self.assertTrue(self.http("GET", path)["connected"])
        for _ in range(2):
            self.assertEqual(self.http("PUT", action, {}), {"id": b, "dismissed": True})
        self.http("POST", "connection/renew", {}, identity="codex:b", code=409, **{"X-Ting-Lease":lease})
        self.assertTrue(self.call("status", actor="b")["dismissed"])
        stop(self.server)
        self.start_server()
        actor = self.http("GET", "actors/orca")
        self.assertEqual((actor["identity"], actor["dismissed"], actor["connected"]), ("codex:b", True, False))
        self.assertEqual(actor["commands"][0]["name"], "run")
        self.assertTrue(self.call("services")["items"][0]["dismissed"])
        refused = self.http("POST", "connect", {"instance":"test"}, identity="codex:b", code=409)
        self.assertEqual(refused["error"], "actor_dismissed")
        self.send("orca", error="actor_dismissed")
        self.call("send", "--reply", msg["reference"], "--tldr", "reply", actor="a", error="actor_dismissed")
        self.call("commands", "orca", "run", "--in", self.ting_id, actor="a", error="actor_dismissed")
        for _ in range(2):
            self.assertEqual(self.http("DELETE", action), {"id": b, "dismissed": False})
        self.send(b, "again")
        conn, actor = self.connect("b")
        self.assertEqual(actor, b)
        self.assertEqual(json.loads(line(conn.stdout))["reference"], first["reference"])
        self.assertEqual(json.loads(line(conn.stdout))["tldr"], "again")
        stop(conn)

    def test_actor_commands(self):
        declaration = {"commands": [{"name": "sync", "doc": "Import issues", "params": [
            {"name": "since", "type": "text", "required": True, "doc": "Start here"},
            {"name": "count", "type": "number"},
            {"name": "fast", "type": "flag"},
            {"name": "state", "type": "enum", "values": ["open", "all"]},
        ]}]}
        self.call("update", self.ting_id, "--slug", "github")
        a = self.call("join", "github", actor="a")["actor_id"]
        b = self.call("join", "--all", actor="b")["actor_id"]
        self.call("commands", "declare", actor="b", data=json.dumps(declaration))
        self.assertEqual(self.call("services")["items"], [])
        self.assertEqual(self.call("commands", b)["commands"][0]["name"], "sync")
        for _ in range(2):
            self.call("services", "publish", "github", actor="b")
        self.call("services", "publish", "github", actor="a", error="taken")
        self.call("services", "unpublish", "github", actor="a", error="not_found")
        self.assertEqual(self.call("services", "--in", "github")["items"][0]["id"], b)
        self.assertEqual(self.call("commands", "github", "sync", "--help")["doc"], "Import issues")
        self.assertIn("--since", self.slug_cli("commands", "github", "sync", "--help").stdout)
        self.call("commands", "github", "sync", actor="a", error="Missing --since")
        self.call("commands", "github", "sync", "--since", "now", "--state", "bad", actor="a", error="Invalid --state")
        args = ("commands", "github", "sync", "--since", "last week", "--in", "github",
                "--count", "3", "--fast", "--state=open", "--request-id", "sync-once")
        receipt = self.call(*args, actor="a")
        self.assertEqual(self.call(*args, actor="a")["reference"], receipt["reference"])
        stop(self.server)
        self.start_server()
        self.assertEqual(self.call("commands", "github")["id"], b)
        self.send("github", "/github sync")
        proc, _ = self.connect("b", "--commands")
        msg = json.loads(line(proc.stdout))
        self.assertEqual(msg["command"], {"name": "sync", "args": {
            "since": "last week", "fast": True, "count": 3, "state": "open"}})
        self.assertEqual((msg["reference"], msg["sender"], msg["to"]), (receipt["reference"], a, [b]))
        result = self.call("send", "--reply", msg["reference"], "--tldr", "OK",
                           "--result", '{"updated":3}', actor="b")
        self.assertEqual(self.call("read", result["reference"], actor="a")["result"], {"updated": 3})
        self.assertEqual(self.call("messages", "--from", "github", actor="a")["items"][0]["thread_id"], receipt["id"])
        self.assertEqual(len(self.call("messages", "--to", "github", actor="a")["items"]), 2)
        self.call("exec", "ting commands github sync --since today", actor="a")
        self.assertEqual(json.loads(line(proc.stdout))["command"]["args"], {"since": "today"})
        stop(proc)
        self.call("services", "unpublish", "github", actor="b")
        self.assertEqual(self.call("services")["items"], [])
        self.assertEqual(self.call("commands", b)["commands"][0]["name"], "sync")
        self.call("services", "publish", "github", actor="a")
        self.assertEqual(self.call("read", receipt["reference"], actor="a")["to"], [b])
        self.call("iam", "close", actor="a")
        self.assertEqual(self.call("services")["items"], [])

    def test_actor_commands_in_future_ting(self):
        params = [{"name": key, "type": "text"} for key in ("name", "description", "prompt")]
        declaration = {"commands": [{"name": "summon", "doc": "Start an agent.", "params": params}]}
        b = self.call("commands", "declare", actor="b", data=json.dumps(declaration))["actor_id"]
        self.call("services", "publish", "spinor", actor="b")
        self.call("join", "--all", actor="b")
        proc, _ = self.connect("b", "--commands", native=True)
        new = self.call("create", "--title", "Project", "--slug", "project")["id"]
        self.call("join", new, actor="a")
        self.call("send", "--to", "spinor", "--tldr", "/spinor summon", actor="a")
        receipt = self.call("commands", "spinor", "summon", "--name", "Orca", "--in", "project",
                            "--description", "Spinor maintainer", "--prompt", "Review /projects/spinor", actor="a")
        msg = json.loads(line(proc.stdout))
        self.assertEqual((msg["reference"], msg["ting"], msg["to"]), (receipt["reference"], new, [b]))
        self.assertEqual(msg["command"]["args"], {
            "name": "Orca", "description": "Spinor maintainer", "prompt": "Review /projects/spinor"})
        self.assertEqual(self.call("feed", "--from", "spinor", actor="a")["items"], [])
        stop(proc)
        self.connect("b", self.ting_id)
        status = self.call("status", actor="b")
        self.assertFalse(status["join_all"])
        self.assertEqual([t["id"] for t in status["joined"]], [self.ting_id])

    def test_join_all_and_actor_slug(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", "--all", actor="b")["actor_id"]
        self.call("services", "publish", "worker", actor="b")
        self.call("leave", self.ting_id, actor="b")
        new = self.call("create", "--title", "New", "--slug", "project")["id"]
        self.assertEqual([row["id"] for row in self.call("status", actor="b")["joined"]], [new])
        self.assertEqual(self.call("services", "--in", self.ting_id)["items"], [])
        self.call("join", new, actor="a")
        self.call("send", "--to", "project:worker", "--tldr", "Hi", actor="a")
        self.call("exec", "--in", "project", "echo x >/task", actor="a")
        self.assertEqual(self.call("workflow", "start", "project:/task", "--assign", "worker", actor="a")["assignee"], b)
        self.call("meta", "project:/task", "--owner", "worker", actor="a")
        self.call("feed", "subscribe", "/task", actor="b")
        matches = self.call("search", "--in", "project", "/**", "--owner", "worker", "--assigned-to", "worker",
                            "--subscribed-by", "worker", actor="a")
        self.assertEqual([r["path"] for r in matches["items"]], ["/task"])
        q = {"type": "resources", "ting": "project", "path": "/**", "owner": "worker", "assigned_to": "worker"}
        self.assertEqual(self.call("query", json.dumps(q), actor="a")["items"][0]["path"], "/task")
        profile = self.call("exec", "--in", "project", "cat /.actors/worker", actor="a")
        self.assertEqual(json.loads(profile["stdout"])["id"], b)
        self.call("join", "--all", actor="b")
        self.assertEqual(len(self.call("status", actor="b")["joined"]), 2)

    def test_slug_lifecycle(self):
        first = self.ting_id
        self.assertIsNone(self.call("read", first)["slug"])
        self.assertIn(first, self.slug_cli("list").stdout)
        second = self.call("create", "--title", "Engineering", "--slug", "eng")
        self.assertEqual(second["slug"], "eng")
        self.assertEqual(self.call("read", "eng"), second)
        self.call("update", "eng", "--slug", "engineering", "--description", "Main")
        self.call("update", "engineering", "--title", "New title")
        for name in ("eng", "engineering"):
            self.call("update", first, "--title", "Overwritten", "--slug", name, error="409")
            self.call("create", "--title", "Collision", "--slug", name, error="409")
        self.assertEqual(self.call("read", first)["title"], "Review")
        self.assertEqual(len(self.call("list")["items"]), 2)
        p = self.slug_cli("--json", "read", "eng")
        self.assertIn("'eng' is deprecated. Use 'engineering'", p.stderr)
        self.assertEqual(json.loads(p.stdout)["slug"], "engineering")
        self.assertEqual(json.loads(p.stdout)["id"], second["id"])
        self.assertTrue(self.slug_cli("read", "eng").stdout.startswith("engineering "))
        self.assertNotIn("eng  ", self.slug_cli("list").stdout)
        self.assertIn("engineering  " + second["id"], self.slug_cli("list").stdout)
        changed = self.slug_cli("update", "eng", "--slug", "team")
        self.assertIn("Use 'team'", changed.stderr)
        reclaimed = self.slug_cli("update", "eng", "--slug", "eng")
        self.assertIn("was deprecated", reclaimed.stderr)
        self.assertEqual(self.slug_cli("read", "eng").stderr, "")
        self.assertIn("deprecated", self.slug_cli("read", "engineering").stderr)
        self.call("update", "eng", "--slug", "eng")
        self.call("archive", "engineering")
        stop(self.server)
        self.start_server()
        self.assertEqual(self.call("read", "engineering")["state"], "archived")
        self.assertEqual(self.call("list", "--archived")["items"][0]["slug"], "eng")
        for name in ("eng", "engineering"):
            self.call("update", first, "--slug", name, error="409")
        with sqlite3.connect(Path(self.tmp) / "registry.sqlite") as db:
            self.assertEqual(db.execute("SELECT slug,ting_id FROM ting_slugs ORDER BY slug").fetchall(),
                             [("eng", second["id"]), ("engineering", second["id"]), ("team", second["id"])])

    def test_slug_validation_and_concurrent_claim(self):
        for slug in ["", "BAD", "not ok", "déjà", ".", "x.y", "a/b", "a:b", "x_y",
                     "-a", "a-", "a--b", "123", "subscribed", "t-12345", "t-a1bc2", "res-abcd1234",
                     "x" * 64, None, 123, {}, []]:
            with self.subTest(slug=slug):
                self.http("POST", "tings", {"slug": slug, "title": "Invalid"}, code=422)
                self.http("PATCH", "tings/" + self.ting_id, {"slug": slug}, code=422)
        self.call("update", self.ting_id, "--slug", "x" * 63)
        self.call("read", "unknown", error="404")

        def claim(n):
            return self.http("POST", "tings", {"title": str(n), "slug": "release-3"}, code=(200, 409))

        with ThreadPoolExecutor(8) as pool:
            results = list(pool.map(claim, range(12)))
        self.assertEqual([r for r in results if "id" in r], [self.call("read", "release-3")])
        self.assertEqual(len(self.call("list")["items"]), 2)
        self.assertEqual(len(list((Path(self.tmp) / "tings").glob("*.sqlite"))), 2)

    def test_slug_migrate_registry(self):
        self.call("join", self.ting_id, actor="a")
        self.call("exec", "echo retained >/note", actor="a")
        stop(self.server)
        with sqlite3.connect(Path(self.tmp) / "registry.sqlite") as db:
            self.downgrade_registry(db, 10)
        self.start_server()
        self.assertIsNone(self.call("status", actor="a")["joined"][0]["slug"])
        self.call("update", self.ting_id, "--slug", "notes")
        self.assertEqual(self.call("exec", "--in", "notes", "cat /note", actor="a")["stdout"], "retained\n")
        with sqlite3.connect(Path(self.tmp) / "registry.sqlite") as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (16,))

    def test_slug_upgrade_preserves_reused_identity(self):
        closed = self.call("join", self.ting_id, actor="a")["actor_id"]
        self.call("iam", "close", actor="a")
        current = self.call("join", self.ting_id, actor="a")["actor_id"]
        stop(self.server)
        with sqlite3.connect(Path(self.tmp)/"registry.sqlite") as db:
            db.executescript("DROP TABLE ting_slugs; ALTER TABLE tings DROP COLUMN slug; PRAGMA user_version=12;")
        self.start_server()
        self.call("update", self.ting_id, "--slug", "review")
        self.assertEqual(self.call("join", "review", actor="a")["actor_id"], current)
        self.send(closed, error="identity_closed")
        rows = {row["id"]: row for row in self.call("list", "actors", "--all")["items"]}
        self.assertIsNotNone(rows[closed]["closed_ms"])
        self.assertIsNone(rows[current]["closed_ms"])
        self.assertNotEqual(rows[closed]["public_keys"], rows[current]["public_keys"])

    def test_slug_selectors_and_rendering(self):
        first = self.ting_id
        self.call("update", first, "--slug", "review")
        second = self.call("create", "--title", "Archive", "--slug", "store")["id"]
        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)
        self.connect("a", "review", "store")
        self.assertEqual({r["id"] for r in run("status")["joined"]}, {first, second})
        self.assertIn("review", self.slug_cli("status").stdout)
        self.assertIn("review", run("exec", "pwd", error="--in"))
        run("exec", "echo special >/note", env={"TING_IN": "review"})
        self.assertEqual(run("meta", "--in", first, "review:/note")["reference"], first + ":/note")
        self.assertEqual(run("meta", "--in", "review", first + ":/note")["path"], "/note")
        run("meta", "--in", "review", "store:/note", error="Conflicting ting")
        run("cp", "review:/note", first + ":/copy")
        run("cp", "review:/copy", "store:/copy")
        self.assertEqual(run("exec", "--in", "store", "cat /copy")["stdout"], "special\n")
        self.assertIn("review:/note", self.slug_cli("search", "special", "review:/note").stdout)
        task = run("workflow", "start", "review:/note")
        self.assertIn("review:" + task["id"], self.slug_cli("workflow", "show", "review:" + task["id"]).stdout)
        self.assertTrue(run("history", "review:/note")["items"])
        sub = run("feed", "subscribe", "review:/note")
        self.assertEqual(run("feed", "subscriptions", "--in", first, "--matching", "review:/note")["items"][0]["id"], sub["id"])
        self.assertIn("review." + sub["id"], self.slug_cli("feed", "subscriptions").stdout)
        run("feed", "unsubscribe", "review." + sub["id"])
        self.call("update", first, "--slug", "final")
        shell = run("exec", "--in", "final", "ting meta review:/note")
        self.assertIn("deprecated", shell["stderr"])
        self.assertIn("final:/note", shell["stdout"])
        self.assertIn("another ting", self.slug_cli("exec", "--in", first, "ting meta store:/copy", error=True).stderr)
        self.assertIn("deprecated", self.slug_cli("meta", "review:/missing", error=True).stderr)
        self.assertTrue(run("list", "actors", "--in", "review")["items"])
        self.assertEqual(run("leave", "review")["joined"][0]["id"], second)

    def test_slug_delivery_and_permissions(self):
        first = self.ting_id
        self.call("update", first, "--slug", "old")
        self.call("join", "old", actor="a")
        self.call("join", "old", actor="b")
        self.call("exec", "echo hello >/note", actor="a")
        sub = self.call("feed", "subscribe", "old:/note", actor="b")
        token = self.restrict(identity="codex:a", tings=["old"], actions=["resource.read"])
        args = ["--tldr", "literal old:/note", "--request-id", "one"]
        msg = self.call("send", "--to", "old:/note", *args, actor="a")
        self.assertEqual(msg["reference"], first + "." + msg["id"])
        self.call("update", "old", "--slug", "new")
        self.assertEqual(self.call("send", "--to", "new:/note", *args, actor="a"), msg)
        self.assertEqual(self.http("GET", "tings/new", token=token)["id"], first)
        self.http("PATCH", "tings/new", {"slug": "stolen"}, token=token, code=403)
        self.http("GET", "tings/old", token=self.restrict(), code=404)
        self.http("GET", "tings/old", token="invalid", code=401)
        self.assertEqual(self.http("POST", "query", {"type":"messages","ting":"old"}, token=token)["items"][0]["id"], msg["id"])
        conn = self.http("POST", "connect", {"instance":"slug", "tings":["new"]}, identity="codex:b")
        brief = self.http("GET", "connection/events?view=brief", identity="codex:b", **{"X-Ting-Lease":conn["lease"]})["text"]
        for ref in ["new:/note", "new." + msg["id"], "new." + sub["id"], "literal old:/note"]:
            self.assertIn(ref, brief)
        self.assertNotIn(first, brief)
        for cmd in [("feed", "--in", "old"), ("feed", "show", "1"),
                    ("messages", "--to", "new:/note"), ("read", "old." + msg["id"])]:
            p = self.slug_cli(*cmd, actor="b")
            self.assertIn("new." + msg["id"], p.stdout)
            self.assertIn("new:/note", p.stdout)
            self.assertIn("literal old:/note", p.stdout)
            self.assertNotIn(first, p.stdout)
        reply = self.slug_cli("send", "--reply", "old." + msg["id"], "--tldr", "answer", actor="b")
        self.assertIn("deprecated", reply.stderr)
        self.assertTrue(reply.stdout.startswith("new.msg-"))
        self.assertIn("Reply to new." + msg["id"], self.slug_cli("read", reply.stdout.strip()).stdout)
        self.assertEqual(self.call("feed", "poll", "--in", "old", actor="b")["events"][0]["ting"], first)
        self.call("leave", "new", actor="b")
        reader = self.restrict(identity="codex:b", tings="subscribed")
        self.assertEqual(self.http("GET", "feed?ting=new", token=reader)["items"][0]["id"], msg["id"])
        self.assertEqual(self.http("GET", "tings/new/events/" + msg["id"], token=reader)["id"], msg["id"])
        self.http("GET", "tings/new", token=reader, code=403)

    def test_ting_selection(self):
        first = self.ting_id
        second = self.call("create", "--title", "Release review")["id"]
        self.assertRegex(first, r"^t-[a-z0-9]{5}$")

        def run(*args, **kw):
            return self.call(*args, actor="a", **kw)

        run("iam", "--name", "Reviewer")
        run("exec", "pwd", error="ting join")
        run("join", first)
        run("exec", "echo first >/note")
        run("join", second)
        hint = run("messages", error="--in")
        for value in (first, second, "Review", "Release review"):
            self.assertIn(value, hint)

        env = {"TING_IN": second}
        run("exec", "echo second >/note", env=env)
        self.assertEqual(run("exec", "--in", first, "cat /note", env=env)["stdout"], "first\n")
        self.assertEqual(run("exec", "cat /note", env=env)["stdout"], "second\n")
        self.assertEqual(run("meta", first + ":/note", env=env)["reference"], first + ":/note")
        self.assertEqual(run("history", "current", "--in", first, env=env)["ting"], first)
        self.assertTrue(run("search", "--in", first, "first")["items"])
        run("cp", "--in", second, first + ":/note", ":/copied")
        self.assertEqual(run("exec", "cat /copied", env=env)["stdout"], "first\n")
        task = run("workflow", "start", "--in", first, "/note")
        run("workflow", "claim", "--in", first, task["id"])
        sub = run("feed", "subscribe", "--in", first, "/note")
        run("feed", "unsubscribe", "--in", second, sub["reference"], error="Conflicting ting")
        run("feed", "unsubscribe", "--in", first, sub["id"])

        for args in [
            ("meta", "--in", first, second + ":/note"),
            ("messages", "--in", first, "--to", second + ":/note"),
            ("send", "--to", first + ":/note", "--to", second + ":/note", "--tldr", "mixed"),
        ]:
            run(*args, error="Conflicting ting")
        self.http(
            "POST", f"tings/{first}/messages",
            {"to": [second + ":/note"], "tldr": "mixed"},
            identity="codex:a", code=422, **{"Idempotency-Key": "mixed"},
        )
        shell = run("exec", "--in", first, f"ting history current --in {second} || echo rejected")
        self.assertIn("rejected", shell["stdout"])
        self.assertIn("--in", shell["stderr"])
        self.assertEqual(run("messages", "--in", first)["items"], [])
        self.assertEqual(run("messages", "--in", second)["items"], [])

    def test_actor_scope_and_replies(self):
        first = self.ting_id
        second = self.call("create", "--title", "Other")["id"]
        _, a = self.connect("a", first)
        _, b = self.connect("b", first, second)
        self.connect("c", second)
        env = {"TING_IN": second}

        def run(*args):
            return self.call(*args, actor="b", env=env)

        self.assertEqual(len(run("status")["joined"]), 2)
        self.assertEqual(len(run("list", "actors")["items"]), 3)
        self.assertCountEqual([r["id"] for r in run("list", "actors", "--in", first)["items"]], [a, b])
        self.call("send", "--to", b, "--tldr", "Ready for review", actor="a")
        self.call("send", "--to", b, "--tldr", "Other", actor="c")
        self.assertEqual({e["ting"] for e in run("feed", "poll")["events"]}, {first, second})
        self.assertEqual(len(run("feed")["items"]), 2)
        msg = run("feed", "--in", first)["items"][0]
        reply = run("send", "--reply", str(msg["ordinal"]), "--tldr", "Done")
        self.assertTrue(reply["reference"].startswith(first + ".msg-"))
        self.assertEqual(len(run("messages")["items"]), 1)
        self.assertEqual(len(run("messages", "--in", first)["items"]), 2)

    def test_registry_requires_fresh_directory(self):
        stop(self.server)
        with sqlite3.connect(Path(self.tmp) / "registry.sqlite") as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (16,))
            db.execute("PRAGMA user_version=9")
        attempt = subprocess.run(
            [BIN / "tingd", "--data-dir", self.tmp, "--listen", "127.0.0.1:0"],
            env=self.env, capture_output=True, text=True, timeout=5,
        )
        self.assertNotEqual(attempt.returncode, 0)
        self.assertIn("fresh data directory", attempt.stderr)

    def test_catalog_and_actor_kinds(self):
        ting = self.ting_id
        other = self.call("create", "--title", "Other")["id"]
        a = self.call("join", ting, "--kind", "human", "--name", "Luca", actor="a")
        self.assertEqual(
            self.call("update", ting, "--title", "Renamed"), self.call("read", ting)
        )
        self.call("join", other, actor="a")
        b = self.call("join", ting, actor="b")
        self.assertEqual(b["joined"][0]["id"], ting)
        self.assertNotIn("channels", b["joined"][0])
        actors = self.call("list", "actors", "--all")["items"]
        self.assertEqual(
            {x["id"]: x["kind"] for x in actors},
            {a["actor_id"]: "human", b["actor_id"]: "agent"},
        )
        self.call("archive", ting)
        self.assertEqual(self.call("list")["items"][0]["id"], other)
        self.assertEqual(
            self.call("list", "--archived")["items"][0]["id"], ting
        )
        self.assertEqual(self.call("status", actor="b")["joined"], [])
        self.call("join", ting, actor="b", error="409")
        self.call("update", ting, "--title", "oops", error="409")

    def test_ting_has_only_resource_destinations(self):
        self.call("join", self.ting_id, actor="a")
        self.http("GET", "channels", identity="codex:a", code=404)
        self.http("POST", "channels", {"title": "old"}, identity="codex:a", code=404)
        self.http(
            "POST", f"tings/{self.ting_id}/messages",
            {"channel": "ch-12345", "tldr": "old"},
            identity="codex:a", code=422, **{"Idempotency-Key": "old"},
        )
        self.call("exec", "echo text >/notes.ch; mv /notes.ch /notes", actor="a")
        self.assertEqual(self.call("exec", "cat /notes", actor="a")["stdout"], "text\n")

    def test_resource_subscription_depth_and_moves(self):
        self.call("join", self.ting_id, actor="a")
        self.call("exec", "mkdir -p /docs/sub; echo t >/docs/x; echo t >/docs/sub/y", actor="a")
        rid = self.call("meta", "/docs", actor="a")["id"]
        actors = {}
        for actor, path in [
            ("folder", "/docs"), ("stable", rid),
            ("children", "/docs/*"), ("tree", "/docs/**"),
        ]:
            actors[actor] = self.call("join", self.ting_id, actor=actor)["actor_id"]
            self.assertEqual(self.call("feed", "subscribe", path, actor=actor)["target"], path)
        self.send("/docs", "folder")
        self.send("/docs/x", "child")
        self.send("/docs/sub/y", "deep")
        self.call("exec", "mv /docs /moved; mkdir /docs; echo fresh >/docs/z", actor="a")
        self.assertEqual(self.call("meta", "/moved", actor="a")["subscribers"], [actors["stable"]])
        self.assertEqual(self.call("meta", "/docs", actor="a")["subscribers"], [actors["folder"]])
        self.send("/docs", "new folder")
        self.send("/moved", "same folder")
        self.send("/moved/sub/y", "outside")
        self.send("/docs/z", "replacement")
        def messages(actor):
            self.connect(actor)
            events = self.call("feed", actor=actor)["items"]
            return [r["summary"] for r in reversed(events) if r["type"] == "message"]
        self.assertEqual(messages("folder"), ["folder", "new folder"])
        self.assertEqual(messages("stable"), ["folder", "same folder"])
        self.assertEqual(messages("children"), ["child", "replacement"])
        self.assertEqual(messages("tree"), ["child", "deep", "replacement"])

    def test_glob_subscription_and_search(self):
        self.call("join", self.ting_id, actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        sid = self.call("feed", "subscribe", "/future", actor="b")["id"]
        self.call("feed", "unsubscribe", sid, actor="b")
        self.call("exec", """mkdir -p /docs/sub /src
echo text >/docs/a1.md
echo text >/docs/a2.txt
echo text >/docs/sub/b5.md
echo text >/src/a3.md
echo text >'/docs/[draft].md'
""", actor="a")
        patterns = {
            "/{src,docs}/a?.md": ["/docs/a1.md", "/src/a3.md"],
            "/docs/**/[ab][0-9].{md,txt}": ["/docs/a1.md", "/docs/a2.txt", "/docs/sub/b5.md"],
            "/docs/[!b]?.txt": ["/docs/a2.txt"],
            r"/docs/\[draft\].md": ["/docs/[draft].md"],
        }
        for pattern, expected in patterns.items():
            hits = self.call("search", pattern, actor="a")["items"]
            self.assertEqual(sorted(item["path"] for item in hits), expected)
            sub = self.call("feed", "subscribe", pattern, actor="b")
            if pattern == "/{src,docs}/a?.md":
                sid = sub["id"]
        self.call("feed", "subscribe", "/docs/[", actor="b", error="422")
        paths = sorted(set().union(*patterns.values()))
        for path in paths:
            self.assertEqual(self.call("meta", path, actor="a")["subscribers"], [b])
            self.send(path, path)
        self.call("feed", "unsubscribe", sid, actor="b")
        self.send("/src/a3.md", "outside")
        listener, _ = self.connect("b")
        items = self.call("feed", actor="b")["items"]
        self.assertEqual([e["tldr"] for e in reversed(items)], paths)
        self.send("/docs/a2.txt", "live")
        for _ in range(len(items)):
            line(listener.stdout)
        self.assertEqual(json.loads(line(listener.stdout))["tldr"], "live")

    def test_resource_distribution_and_replies(self):
        u = self.ting_id
        self.connect("a", u)
        path = "/rotation.ch"
        self.call("exec", "echo Rotate >/rotation.ch", actor="a")
        self.call("feed", "subscribe", path, actor="a")
        listener, b = self.connect("b", u)
        self.call("join", u, actor="c")
        self.call("feed", "subscribe", path, actor="b")
        self.call("feed", "subscribe", path, actor="b")
        sid = self.call("feed", "subscribe", path, actor="c")["id"]
        direct, d = self.connect("d", u)
        self.call("join", u, actor="e")
        args = [
            "send",
            "--to",
            path,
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
        rid = self.call("meta", path, actor="a")["id"]
        self.assertEqual(root["resources"], [rid])
        self.assertNotIn("channel", root)
        for proc in [listener, direct]:
            event = json.loads(line(proc.stdout))
            self.assertEqual(event["kind"], "resource")
            self.assertEqual(event["ting"], u)
            self.assertEqual(event["resources"], [{"id": rid, "reference": u + ":" + path}])
            self.assertEqual(set(event["to"]), {d, b})
            self.assertNotIn("body", event)

        def feed(actor):
            return self.call("feed", "--in", u, actor=actor)["items"]

        self.assertEqual(feed("c"), [])
        self.connect("c")
        self.connect("e")
        self.assertEqual([len(feed(actor)) for actor in "abcde"], [0, 1, 1, 1, 0])
        self.assertEqual(
            self.call("read", root["reference"], actor="c")["body"], "details"
        )
        self.call("feed", "unsubscribe", sid, actor="c")
        self.call("feed", "subscribe", path, actor="e")
        self.assertEqual(self.call("read", root["reference"], actor="e")["body"], "details")
        self.assertEqual(root, self.call(*args, data="details", actor="a"))
        self.assertEqual(feed("e"), [])
        reply = self.call(
            "send", "--reply", root["reference"], "--tldr", "Done", actor="d"
        )
        self.assertEqual(reply["resources"], [rid])
        self.assertEqual(reply["thread_id"], root["id"])
        self.assertEqual([len(feed(actor)) for actor in "abcde"], [1, 2, 1, 1, 1])
        self.assertEqual(
            self.call("read", reply["reference"], actor="e")["reply_to"],
            root["reference"],
        )
        self.assertEqual(self.call("read", reply["reference"], actor="c")["tldr"], "Done")
        self.call("send", "--to", path, "--tldr", "Public", actor="a")
        self.assertEqual([len(feed(actor)) for actor in "abcde"], [1, 3, 1, 1, 2])
        self.call("archive", path, actor="a")
        self.call(
            "send",
            "--to",
            path,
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
        self.assertEqual(len(feed("d")), 1)
        self.assertEqual(
            self.call("read", root["reference"], actor="b")["body"], "details"
        )
        self.assertEqual(self.send(d)["resources"], [])

    def test_thread_keeps_root_resources(self):
        self.connect("a", self.ting_id)
        _, b = self.connect("b", self.ting_id)
        self.connect("c", self.ting_id)
        target = "/coordination"
        self.call("exec", "echo text >/coordination", actor="a")
        root = self.call(
            "send", "--to", target, "--to", b, "--tldr", "Root", actor="a"
        )
        # A subscriber joining after the root can reply to a delivered child.
        self.call("feed", "subscribe", target, actor="c")
        self.assertEqual(self.call("read", root["reference"], actor="c")["tldr"], "Root")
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
            self.assertEqual(message["resources"], root["resources"])
            self.assertEqual(message["reply_to"], parent["reference"])
            viewed = self.call("read", message["reference"], actor=actor)
            self.assertEqual([r["id"] for r in viewed["resources"]], root["resources"])
            parent = message
        self.assertEqual(len(self.call("feed", actor="c")["items"]), 3)
        self.call(
            "send",
            "--reply",
            parent["reference"],
            "--to",
            target,
            "--tldr",
            "override",
            actor="a",
            error="cannot be used",
        )
        self.call("archive", target, actor="a")
        self.call(
            "send",
            "--reply",
            parent["reference"],
            "--tldr",
            "closed",
            actor="a",
            error="409",
        )

    def test_resource_boundaries_and_restart(self):
        u = self.ting_id
        v = self.call("create", "--title", "Another")["id"]
        sender, _ = self.connect("a", u, v)
        path = u + ":/testing"
        self.call("exec", "echo test >/testing", "--in", u, actor="a")
        self.call("join", u, actor="b")
        self.call("feed", "subscribe", path, actor="b")
        self.call(
            "send", "--in", v, "--to", path, "--tldr", "cross-ting", actor="a", error="Conflicting ting"
        )
        self.call(
            "send",
            "--to",
            path,
            "--to",
            "iam-xxxxx",
            "--tldr",
            "bad",
            actor="a",
            error="422",
        )
        self.assertEqual(self.call("feed", actor="b")["items"], [])
        self.call("send", "--in", u, "--to", path, "--tldr", "saved", actor="a")
        stop(sender)
        stop(self.server)
        self.start_server()
        listener, _ = self.connect("b")
        row = json.loads(line(listener.stdout))
        self.assertEqual(row["resources"][0]["reference"], path)
        self.assertEqual(row["summary"], "saved")
        self.assertIsNone(self.call("feed", "poll", "--after", str(row["ordinal"]), actor="b"))
        self.call("send", "--to", path, "--tldr", "again", actor="a")
        self.assertEqual(json.loads(line(listener.stdout))["summary"], "again")

    def test_revocation(self):
        override = {"TING_ADMIN_TOKEN": self.token["token"]}
        self.call("token", "list", env=override, error="403")
        self.call("list", env={"TING_TOKEN": self.env["TING_ADMIN_TOKEN"]}, error="401")
        p, a = self.connect("a", self.ting_id)
        self.call("token", "revoke", self.token["id"])
        self.assertNotEqual(p.wait(timeout=5), 0)
        self.call("list", error="401")
        self.env["TING_TOKEN"] = self.call("token", "mint", "--label", "other")["token"]
        self.assertEqual(a, self.call("status", actor="a")["actor_id"])
        self.call("token", "revoke-all")
        self.call("list", error="401")
        self.assertNotIn("token", self.call("token", "list")["items"][0])

    def test_recovery_and_validation(self):
        u = self.ting_id
        _, a = self.connect("a", u)
        listener, b = self.connect("b", u)
        self.send(b, "é" * 1025, error="1024")
        self.call(
            "send", "--in", u, "--to", b, "--to", a, "--tldr", "self", actor="a", error="422"
        )
        self.assertEqual(self.call("feed", actor="b")["items"], [])
        self.send(b, "é" * 1024)
        event = json.loads(line(listener.stdout))
        addr = self.env["TING_URL"].split("//")[1]
        self.wait_for_cursor(b, event["ordinal"])
        stop(self.server)
        self.start_server(addr)
        self.send(b, "after restart")
        self.assertEqual(json.loads(line(listener.stdout))["tldr"], "after restart")
        self.assertEqual(self.call("status", actor="a")["actor_id"], a)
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
            self.call("list", "actors", "--in", u, "--inactive")["items"][0][
                "actor_id"
            ],
            b,
        )
        # Inactive only affects the default actor list. A joined member still gets DMs.
        self.send(b, "still joined")
        polled = self.call("feed", "poll", "--wait", "0", actor="b")["events"]
        self.assertEqual(polled[-1]["tldr"], "still joined")

    def test_file_routes_crud_conditions_and_binary(self):
        u = self.ting_id
        who = "codex:a"
        self.call("join", u, actor="a")
        self.call("join", u, actor="b")
        self.call("feed", "subscribe", "/todos/**", "--in", u, actor="b")

        # PUT creates missing parent folders, returns commit version, metadata and ETag.
        html = b"<html><script>alert(1)</script></html>"
        raw, hdrs = self.raw_http("PUT", f"tings/{u}/files/todos/a1.html", html, identity=who)
        r1 = json.loads(raw)
        self.assertEqual(r1["path"], "/todos/a1.html")
        self.assertTrue(r1["id"].startswith("res-"))
        v1 = r1["version"]
        self.assertGreaterEqual(v1, 1)
        self.assertEqual(r1["revision"], v1)
        self.assertTrue(r1["commit"].startswith("cmt-"))
        h1 = r1["blake3"]
        self.assertEqual(hdrs["ETag"], f'"{h1}"')

        # GET and HEAD return safe text/plain + nosniff + no-store + ETag.
        body, gh = self.raw_http("GET", f"tings/{u}/files/todos/a1.html", identity=who)
        self.assertEqual(body, html)
        self.assertEqual(gh["Content-Type"], "text/plain; charset=utf-8")
        self.assertEqual(gh["X-Content-Type-Options"], "nosniff")
        self.assertEqual(gh["Cache-Control"], "no-store")
        self.assertEqual(gh["ETag"], f'"{h1}"')

        head_body, hh = self.raw_http("HEAD", f"tings/{u}/files/todos/a1.html", identity=who)
        self.assertEqual(head_body, b"")
        self.assertEqual(hh["ETag"], f'"{h1}"')
        self.assertEqual(hh["Content-Length"], str(len(html)))
        self.assertEqual(hh["X-Content-Type-Options"], "nosniff")

        # Events, history and feed subscriptions still fire on file route writes.
        polled = self.call("feed", "poll", "--after", "0", "--wait", "5", "--in", u, actor="b")
        self.assertTrue(any(item["type"] == "resource.created" for item in polled["events"]))
        hist = self.call("history", "changed", "/todos/**", "--since", "0", "--in", u, actor="a")
        self.assertTrue(any(c["path"] == "/todos/a1.html" for c in hist["items"]))

        # If-None-Match on GET and HEAD returns 304 for exact, W/, list, and *.
        for tag in [f'"{h1}"', f'W/"{h1}"', f'"0000", W/"{h1}"', "*"]:
            b304, h304 = self.raw_http(
                "GET", f"tings/{u}/files/todos/a1.html", identity=who, code=304,
                **{"If-None-Match": tag},
            )
            self.assertEqual(b304, b"")
            self.assertEqual(h304["ETag"], f'"{h1}"')
            self.assertEqual(h304["X-Content-Type-Options"], "nosniff")
        self.raw_http(
            "HEAD", f"tings/{u}/files/todos/a1.html", identity=who, code=304,
            **{"If-None-Match": f'W/"{h1}"'},
        )
        b200, _ = self.raw_http(
            "GET", f"tings/{u}/files/todos/a1.html", identity=who, code=200,
            **{"If-None-Match": '"deadbeef"'},
        )
        self.assertEqual(b200, html)
        self.raw_http(
            "GET", f"tings/{u}/files/todos/a1.html", identity=who, code=422,
            **{"If-Match": f'"{h1}"'},
        )

        # No-op PUT commits nothing and keeps existing revision while returning ETag.
        noop_raw, noop_h = self.raw_http("PUT", f"tings/{u}/files/todos/a1.html", html, identity=who)
        noop = json.loads(noop_raw)
        self.assertNotIn("version", noop)
        self.assertNotIn("commit", noop)
        self.assertEqual(noop["id"], r1["id"])
        self.assertEqual(noop["revision"], v1)
        self.assertEqual(noop_h["ETag"], f'"{h1}"')

        # Overwrite with matching If-Match preserves resource ID and advances version.
        v2 = b'{"done":true}'
        r2_raw, r2_h = self.raw_http(
            "PUT", f"tings/{u}/files/todos/a1.html", v2, identity=who,
            **{"If-Match": f'"{h1}"'},
        )
        r2 = json.loads(r2_raw)
        self.assertEqual(r2["id"], r1["id"])
        self.assertEqual(r2["version"], v1 + 1)
        self.assertEqual(r2["revision"], v1 + 1)
        h2 = r2["blake3"]
        self.assertEqual(r2_h["ETag"], f'"{h2}"')

        # Stale If-Match returns 412 with actual hash/revision and commits nothing.
        err412_raw, _ = self.raw_http(
            "PUT", f"tings/{u}/files/todos/a1.html", b"stale", identity=who, code=412,
            **{"If-Match": f'"{h1}"'},
        )
        err412 = json.loads(err412_raw)
        self.assertEqual(err412["error"], "precondition_failed")
        self.assertEqual(err412["failed"], [{
            "path": "/todos/a1.html", "expected": h1, "actual": h2, "revision": v1 + 1,
        }])
        self.assertEqual(self.raw_http("GET", f"tings/{u}/files/todos/a1.html", identity=who)[0], v2)

        # Create-only PUT with If-None-Match: * fails on existing and succeeds on absent.
        c412_raw, _ = self.raw_http(
            "PUT", f"tings/{u}/files/todos/a1.html", b"dup", identity=who, code=412,
            **{"If-None-Match": "*"},
        )
        self.assertEqual(json.loads(c412_raw)["failed"][0]["expected"], None)
        self.raw_http(
            "PUT", f"tings/{u}/files/todos/fresh.txt", b"new", identity=who,
            **{"If-None-Match": "*"},
        )
        # Invalid PUT condition forms rejected with 422.
        self.raw_http(
            "PUT", f"tings/{u}/files/todos/fresh.txt", b"x", identity=who, code=422,
            **{"If-Match": f'W/"{h2}"'},
        )
        self.raw_http(
            "PUT", f"tings/{u}/files/todos/fresh.txt", b"x", identity=who, code=422,
            **{"If-None-Match": f'"{h2}"'},
        )
        self.raw_http(
            "PUT", f"tings/{u}/files/todos/fresh.txt", b"x", identity=who, code=422,
            **{"If-Match": f'"{h2}"', "If-None-Match": "*"},
        )

        # Binary content round-trips with application/octet-stream and nosniff.
        blob = bytes([0x89, 0x50, 0x4E, 0x47, 0x00, 0xFF, 0xFE, 0x01])
        bin_raw, _ = self.raw_http("PUT", f"tings/{u}/files/img.bin", blob, identity=who)
        bin_meta = json.loads(bin_raw)
        got_bin, bin_h = self.raw_http("GET", f"tings/{u}/files/img.bin", identity=who)
        self.assertEqual(got_bin, blob)
        self.assertEqual(bin_h["Content-Type"], "application/octet-stream")
        self.assertEqual(bin_h["X-Content-Type-Options"], "nosniff")
        self.assertEqual(bin_h["ETag"], f'"{bin_meta["blake3"]}"')

        # File > 8 MiB uploaded via transfer returns 422 pointing at transfers on GET.
        big = Path(self.tmp) / "big.bin"
        big.write_bytes(b"\0" * (8 * 1024 * 1024 + 17))
        self.call("cp", str(big), f"{u}:/big.bin", actor="a")
        big_err, _ = self.raw_http("GET", f"tings/{u}/files/big.bin", identity=who, code=422)
        self.assertIn("transfers", json.loads(big_err)["message"].lower())

        # DELETE: stale If-Match -> 412, matching If-Match -> 200, missing -> 404.
        self.raw_http(
            "DELETE", f"tings/{u}/files/todos/a1.html", identity=who, code=412,
            **{"If-Match": f'"{h1}"'},
        )
        del_raw, _ = self.raw_http(
            "DELETE", f"tings/{u}/files/todos/a1.html", identity=who,
            **{"If-Match": f'"{h2}"'},
        )
        del_res = json.loads(del_raw)
        self.assertEqual(del_res["id"], r1["id"])
        self.assertIsNone(del_res["blake3"])
        self.assertEqual(del_res["revision"], del_res["version"])
        self.raw_http("DELETE", f"tings/{u}/files/todos/a1.html", identity=who, code=404)
        self.raw_http(
            "DELETE", f"tings/{u}/files/todos/a1.html", identity=who, code=412,
            **{"If-Match": f'"{h2}"'},
        )

        # Archived resource cannot be overwritten or deleted; active workflow blocks delete.
        self.call("archive", "/todos/fresh.txt", "--in", u, actor="a")
        self.raw_http("PUT", f"tings/{u}/files/todos/fresh.txt", b"edit", identity=who, code=422)
        self.raw_http("DELETE", f"tings/{u}/files/todos/fresh.txt", identity=who, code=422)

        self.raw_http("PUT", f"tings/{u}/files/work.md", b"task", identity=who)
        self.call("workflow", "start", "/work.md", "--in", u, actor="a")
        self.raw_http("DELETE", f"tings/{u}/files/work.md", identity=who, code=409)

    def test_file_routes_batch_structure_permissions_and_idempotency(self):
        u = self.ting_id
        who = "codex:a"
        self.call("join", u, actor="a")

        # Atomic batch creating files, checking absent path, with commit message.
        b1 = self.http("POST", f"tings/{u}/files", {
            "message": "Initial batch",
            "changes": [
                {"op": "put", "path": "/app/a.json", "content": "one", "if_match": None},
                {"op": "put", "path": "/app/b.json", "content": "two", "if_match": None},
                {"op": "check", "path": "/app/lock.json", "if_match": None},
            ],
        }, identity=who)
        self.assertEqual(b1["version"], 1)
        self.assertEqual(len(b1["files"]), 2)
        ha = b1["files"][0]["blake3"]
        hb = b1["files"][1]["blake3"]
        id_a = b1["files"][0]["id"]

        # Mixed batch: a.json is no-op (keeps rev 1), b.json updated (rev 2), check a.json omitted.
        b2 = self.http("POST", f"tings/{u}/files", {
            "changes": [
                {"op": "put", "path": "/app/a.json", "content": "one", "if_match": ha},
                {"op": "put", "path": "/app/b.json", "content": "two-v2", "if_match": hb},
                {"op": "put", "path": "/app/c.json", "content": "three", "if_match": None},
            ],
        }, identity=who)
        self.assertEqual(b2["version"], 2)
        self.assertEqual(b2["files"][0]["id"], id_a)
        self.assertEqual(b2["files"][0]["revision"], 1)
        self.assertEqual(b2["files"][1]["revision"], 2)
        self.assertEqual(b2["files"][2]["revision"], 2)
        hb2 = b2["files"][1]["blake3"]

        # Pure no-op batch with check commits nothing.
        noop = self.http("POST", f"tings/{u}/files", {
            "changes": [
                {"op": "put", "path": "/app/a.json", "content": "one", "if_match": ha},
                {"op": "check", "path": "/app/b.json", "if_match": hb2},
            ],
        }, identity=who)
        self.assertNotIn("version", noop)
        self.assertNotIn("commit", noop)
        self.assertEqual(noop["files"][0]["revision"], 1)

        # Atomic batch with failed conditions returns 412 listing EVERY failed path and commits nothing.
        fail = self.http("POST", f"tings/{u}/files", {
            "changes": [
                {"op": "put", "path": "/app/new.json", "content": "never"},
                {"op": "put", "path": "/app/b.json", "content": "stale", "if_match": hb},
                {"op": "check", "path": "/app/a.json", "if_match": None},
                {"op": "delete", "path": "/app/c.json"},
            ],
        }, identity=who, code=412)
        self.assertEqual(fail["error"], "precondition_failed")
        self.assertEqual([f["path"] for f in fail["failed"]], ["/app/b.json", "/app/a.json"])
        self.raw_http("GET", f"tings/{u}/files/app/new.json", identity=who, code=404)
        self.assertEqual(self.raw_http("GET", f"tings/{u}/files/app/c.json", identity=who)[0], b"three")

        # Validation: check without if_match, misspelled if_match, duplicate paths, condition headers on batch -> 422.
        self.http("POST", f"tings/{u}/files", {
            "changes": [{"op": "check", "path": "/app/a.json"}],
        }, identity=who, code=422)
        self.http("POST", f"tings/{u}/files", {
            "changes": [{"op": "put", "path": "/app/typo.json", "content": "nope", "ifMatch": None}],
        }, identity=who, code=422)
        self.raw_http("GET", f"tings/{u}/files/app/typo.json", identity=who, code=404)
        self.http("POST", f"tings/{u}/files", {
            "changes": [
                {"op": "put", "path": "/app/a.json", "content": "1"},
                {"op": "put", "path": "/app/./a.json", "content": "2"},
            ],
        }, identity=who, code=422)
        self.http("POST", f"tings/{u}/files", {
            "changes": [{"op": "put", "path": "/app/x.json", "content": "1"}],
        }, identity=who, code=422, **{"If-Match": f'"{ha}"'})

        # Batch delete of a missing file returns 404 naming the missing path.
        missing_del = self.http("POST", f"tings/{u}/files", {
            "changes": [{"op": "delete", "path": "/app/no-such-file.json"}],
        }, identity=who, code=404)
        self.assertIn("/app/no-such-file.json", missing_del["message"])

        # Upper-case hex hashes are accepted consistently in headers and batches.
        self.raw_http(
            "GET", f"tings/{u}/files/app/a.json", identity=who, code=304,
            **{"If-None-Match": f'"{ha.upper()}"'},
        )
        upper_b = self.http("POST", f"tings/{u}/files", {
            "changes": [
                {"op": "check", "path": "/app/a.json", "if_match": ha.upper()},
                {"op": "put", "path": "/app/a.json", "content": "one-u", "if_match": ha.upper()},
            ],
        }, identity=who, code=422)  # duplicate path rejected before check
        upper_ok = self.http("POST", f"tings/{u}/files", {
            "changes": [{"op": "check", "path": "/app/a.json", "if_match": ha.upper()}],
        }, identity=who)
        self.assertEqual(upper_ok["files"], [])
        self.raw_http(
            "PUT", f"tings/{u}/files/app/a.json", b"one", identity=who, code=200,
            **{"If-Match": f'"{ha.upper()}"'},
        )

        # Restricted tokens: read-only allows GET/HEAD and blocks writes; write-only without read blocks all.
        ro = self.restrict(identity=who, tings=[u], actions=["resource.read"])
        wo = self.restrict(identity=who, tings=[u], actions=["resource.write"])
        self.raw_http("GET", f"tings/{u}/files/app/a.json", token=ro, identity=who, code=200)
        self.raw_http("HEAD", f"tings/{u}/files/app/a.json", token=ro, identity=who, code=200)
        self.raw_http("PUT", f"tings/{u}/files/app/ro.json", b"x", token=ro, identity=who, code=403)
        self.raw_http("DELETE", f"tings/{u}/files/app/a.json", token=ro, identity=who, code=403)
        self.http("POST", f"tings/{u}/files", {
            "changes": [{"op": "put", "path": "/app/ro.json", "content": "x"}],
        }, token=ro, identity=who, code=403)
        self.raw_http("GET", f"tings/{u}/files/app/a.json", token=wo, identity=who, code=403)
        self.raw_http("PUT", f"tings/{u}/files/app/wo.json", b"x", token=wo, identity=who, code=403)
        self.raw_http("DELETE", f"tings/{u}/files/app/a.json", token=wo, identity=who, code=403)
        self.http("POST", f"tings/{u}/files", {
            "changes": [{"op": "put", "path": "/app/wo.json", "content": "x"}],
        }, token=wo, identity=who, code=403)

        # Idempotent retry & key reuse across PUT, DELETE, POST /files and restart.
        k_put = "file-put-key-1"
        p1_raw, p1_h = self.raw_http(
            "PUT", f"tings/{u}/files/app/idem.txt", b"hello", identity=who,
            **{"Idempotency-Key": k_put, "If-None-Match": "*"},
        )
        p1 = json.loads(p1_raw)
        # Reusing same key with different content, condition, or method returns 409.
        self.raw_http(
            "PUT", f"tings/{u}/files/app/idem.txt", b"other", identity=who, code=409,
            **{"Idempotency-Key": k_put, "If-None-Match": "*"},
        )
        self.raw_http(
            "PUT", f"tings/{u}/files/app/idem.txt", b"hello", identity=who, code=409,
            **{"Idempotency-Key": k_put},
        )
        self.raw_http(
            "DELETE", f"tings/{u}/files/app/idem.txt", identity=who, code=409,
            **{"Idempotency-Key": k_put},
        )
        self.http("POST", f"tings/{u}/files", {
            "changes": [{"op": "put", "path": "/app/idem.txt", "content": "hello"}],
        }, identity=who, code=409, **{"Idempotency-Key": k_put})

        k_batch = "file-batch-key-1"
        br1 = self.http("POST", f"tings/{u}/files", {
            "changes": [{"op": "put", "path": "/app/b_idem.txt", "content": "ok", "if_match": None}],
        }, identity=who, **{"Idempotency-Key": k_batch})
        k_del = "file-del-key-1"
        dr1 = json.loads(self.raw_http(
            "DELETE", f"tings/{u}/files/app/b_idem.txt", identity=who,
            **{"Idempotency-Key": k_del},
        )[0])

        stop(self.server)
        self.start_server()
        # Exact retries return original receipts (and ETag on PUT) even after restart.
        p1_retry_raw, p1_retry_h = self.raw_http(
            "PUT", f"tings/{u}/files/app/idem.txt", b"hello", identity=who,
            **{"Idempotency-Key": k_put, "If-None-Match": "*"},
        )
        self.assertEqual(json.loads(p1_retry_raw), p1)
        self.assertEqual(p1_retry_h["ETag"], p1_h["ETag"])
        br1_retry = self.http("POST", f"tings/{u}/files", {
            "changes": [{"op": "put", "path": "/app/b_idem.txt", "content": "ok", "if_match": None}],
        }, identity=who, **{"Idempotency-Key": k_batch})
        self.assertEqual(br1_retry, br1)
        dr1_retry = json.loads(self.raw_http(
            "DELETE", f"tings/{u}/files/app/b_idem.txt", identity=who,
            **{"Idempotency-Key": k_del},
        )[0])
        self.assertEqual(dr1_retry, dr1)

    def test_file_routes_structure_validation(self):
        u = self.ting_id
        who = "codex:a"
        self.structured()

        # Invalid schema on single PUT -> 422 with findings, commits nothing.
        bad_put = json.loads(self.raw_http(
            "PUT", f"tings/{u}/files/data.json", b'{"status":"bogus"}', identity=who, code=422,
        )[0])
        self.assertIn("findings", bad_put)
        self.raw_http("GET", f"tings/{u}/files/data.json", identity=who, code=404)

        # Invalid path on single PUT -> 422 with findings, commits nothing.
        bad_path = json.loads(self.raw_http(
            "PUT", f"tings/{u}/files/forbidden.txt", b"no", identity=who, code=422,
        )[0])
        self.assertIn("findings", bad_path)

        # Invalid schema inside batch -> 422 with findings, commits nothing (atomic).
        bad_batch = self.http("POST", f"tings/{u}/files", {
            "changes": [
                {"op": "put", "path": "/open/ok.txt", "content": "fine"},
                {"op": "put", "path": "/data.json", "content": '{"status":"bogus"}'},
            ],
        }, identity=who, code=422)
        self.assertIn("findings", bad_batch)
        self.raw_http("GET", f"tings/{u}/files/open/ok.txt", identity=who, code=404)

        # Valid single PUT and valid batch succeed.
        ok_put = json.loads(self.raw_http(
            "PUT", f"tings/{u}/files/data.json", b'{"title":"Demo","status":"open"}', identity=who,
        )[0])
        self.assertEqual(ok_put["path"], "/data.json")
        ok_batch = self.http("POST", f"tings/{u}/files", {
            "changes": [
                {"op": "put", "path": "/open/nested/ok.txt", "content": "fine", "if_match": None},
            ],
        }, identity=who)
        self.assertEqual(ok_batch["files"][0]["path"], "/open/nested/ok.txt")

    def test_file_routes_slugs_encoding_awkward_names_and_proofs(self):
        u = self.ting_id
        who = "codex:a"
        self.call("join", u, actor="a")

        # Slugs and deprecated slug warnings on GET/HEAD/PUT/DELETE/POST /files.
        self.call("update", u, "--slug", "old-files")
        self.raw_http("PUT", "tings/old-files/files/note.txt", b"v1", identity=who)
        self.call("update", u, "--slug", "new-files")
        _, gh = self.raw_http("GET", "tings/old-files/files/note.txt", identity=who)
        self.assertIn("Use 'new-files'", gh["X-Ting-Warning"])
        _, hh = self.raw_http("HEAD", "tings/old-files/files/note.txt", identity=who)
        self.assertIn("Use 'new-files'", hh["X-Ting-Warning"])
        _, ph = self.raw_http("PUT", "tings/old-files/files/note.txt", b"v2", identity=who)
        self.assertIn("Use 'new-files'", ph["X-Ting-Warning"])
        _, bh = self.raw_http(
            "POST", "tings/old-files/files",
            json.dumps({"changes": [{"op": "put", "path": "/note.txt", "content": "v3"}]}),
            identity=who,
        )
        self.assertIn("Use 'new-files'", bh["X-Ting-Warning"])
        _, dh = self.raw_http("DELETE", "tings/old-files/files/note.txt", identity=who)
        self.assertIn("Use 'new-files'", dh["X-Ting-Warning"])

        # Percent-decoded exactly once; traversal and bad escapes rejected.
        self.raw_http("PUT", "tings/new-files/files/hello%20world.txt", b"space", identity=who)
        self.assertEqual(
            self.call("exec", "cat '/hello world.txt'", "--in", u, actor="a")["stdout"], "space"
        )
        self.raw_http("PUT", "tings/new-files/files/a%2520b.txt", b"once", identity=who)
        self.assertEqual(
            self.call("exec", "cat '/a%20b.txt'", "--in", u, actor="a")["stdout"], "once"
        )
        self.raw_http("PUT", "tings/new-files/files/caf%C3%A9.txt", b"coffee", identity=who)
        self.assertEqual(
            self.raw_http("GET", "tings/new-files/files/caf%C3%A9.txt", identity=who)[0], b"coffee"
        )
        self.raw_http("PUT", "tings/new-files/files/%2e%2e/escape", b"no", identity=who, code=422)
        self.raw_http("PUT", "tings/new-files/files/bad%ZZ.txt", b"no", identity=who, code=422)

        # Reserved paths and folders rejected with 422.
        self.call("exec", "mkdir -p /folder", "--in", u, actor="a")
        for bad in ["", "folder", "tmp", "tmp/x", ".actors", ".actors/iam-abcde"]:
            self.raw_http("PUT", f"tings/{u}/files/{bad}", b"x", identity=who, code=422)
            self.raw_http("GET", f"tings/{u}/files/{bad}", identity=who, code=422)
            self.raw_http("DELETE", f"tings/{u}/files/{bad}", identity=who, code=422)

        # Awkward filenames do not trigger suffix matchers (commit, exec, messages, resources, data).
        for name in ["commit", "exec", "messages", "resources", "subscriptions", "data", "transfers/x/data"]:
            first = json.loads(
                self.raw_http("PUT", f"tings/{u}/files/{name}", b"payload", identity=who)[0]
            )
            self.assertIn("version", first)
            # No-op PUT on /commit must NOT skip the no-op shortcut.
            second = json.loads(
                self.raw_http("PUT", f"tings/{u}/files/{name}", b"payload", identity=who)[0]
            )
            self.assertNotIn("version", second, f"no-op on /{name} committed unexpectedly")
            self.assertEqual(
                self.raw_http("GET", f"tings/{u}/files/{name}", identity=who)[0], b"payload"
            )

        # /files/transfers/x/data must still enforce content-digest (tampered body -> 403).
        path = f"/v1/tings/{u}/files/transfers/x/data"
        base_h = {"X-Ting-Identity": who, "Authorization": "Bearer " + self.env["TING_TOKEN"]}
        signed_data = self.signed("PUT", path, base_h, b"good")
        conn = http.client.HTTPConnection(self.env["TING_URL"].split("//")[1], timeout=5)
        try:
            conn.request("PUT", path, b"evil", signed_data)
            r = conn.getresponse()
            r.read()
            self.assertEqual(r.status, 403)
        finally:
            conn.close()

        # Tampered or stripped If-Match / If-None-Match fails RFC 9421 signature (403).
        target = f"/v1/tings/{u}/files/proof.txt"
        h_put = json.loads(self.raw_http("PUT", f"tings/{u}/files/proof.txt", b"v1", identity=who)[0])["blake3"]
        signed_im = self.signed("PUT", target, {**base_h, "If-Match": f'"{h_put}"'}, b"v2")

        def send_raw(method, hdrs, body):
            c = http.client.HTTPConnection(self.env["TING_URL"].split("//")[1], timeout=5)
            try:
                c.request(method, target, body, hdrs)
                resp = c.getresponse()
                resp.read()
                return resp.status
            finally:
                c.close()

        self.assertEqual(send_raw("PUT", {**signed_im, "If-Match": '"other"'}, b"v2"), 403)
        stripped_im = {k: v for k, v in signed_im.items() if k.lower() != "if-match"}
        self.assertEqual(send_raw("PUT", stripped_im, b"v2"), 403)

        signed_inm = self.signed("PUT", target, {**base_h, "If-None-Match": "*"}, b"v2")
        self.assertEqual(send_raw("PUT", {**signed_inm, "If-None-Match": '"other"'}, b"v2"), 403)
        stripped_inm = {k: v for k, v in signed_inm.items() if k.lower() != "if-none-match"}
        self.assertEqual(send_raw("PUT", stripped_inm, b"v2"), 403)

        # Duplicate If-Match header rejected with 422 even without proof.
        sock = socket.create_connection(
            (self.env["TING_URL"].split("//")[1].split(":")[0],
             int(self.env["TING_URL"].split(":")[-1])),
            timeout=5,
        )
        try:
            host = self.env["TING_URL"].split("//")[1]
            req_bytes = (
                f"PUT {target} HTTP/1.1\r\n"
                f"Host: {host}\r\n"
                f"Authorization: Bearer {self.env['TING_TOKEN']}\r\n"
                f"X-Ting-Identity: {who}\r\n"
                f'If-Match: "{h_put}"\r\n'
                f'If-Match: "{h_put}"\r\n'
                f"Content-Length: 2\r\n"
                f"Connection: close\r\n\r\nv2"
            ).encode()
            sock.sendall(req_bytes)
            resp_head = sock.recv(4096).decode(errors="replace")
            self.assertIn("422", resp_head.splitlines()[0])
        finally:
            sock.close()


if __name__ == "__main__":
    unittest.main(verbosity=2)

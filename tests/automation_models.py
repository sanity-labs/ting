"""Exercise the complete script -> model -> Bashkit -> report path locally."""

from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import json
import threading
import time
import os
import sqlite3
import unittest

DIR = "/.config/scripts/automations"

ROLES = """version = 1
[roles.decision]
description = "Default decision model"
routes = [{provider="fixture", model="check"}]
[roles.judge]
description = "Triage"
routes = [{provider="fixture", model="check"}]
[roles.review]
description = "Proofread"
routes = [{provider="fixture", model="writer"}]
"""

SCRIPT = """# ting: name = Editor
from ting import custodian, decision, subscribe, schedule
from pathlib import Path

@subscribe("/notice", events="resource")
@schedule("0 7 * * *", tz="Europe/Oslo")
def review(event):
    Path("/started").write_text("yes")
    answer = decision(role="judge", state={"notice": "Preserve historic uses"},
                      questions={"exception": {"type":"binary","instructions":"Exception?"}})
    if answer.answers["exception"].probability > 0.8:
        result = custodian(prompt="prompts/editor.md", role="review",
                           mission="Update glossary and report")
        Path("/report").write_text(result.report)
"""


def tool_request(index):
    return {
        "id": f"tool-{index}",
        "type": "function",
        "function": {
            "name": "exec",
            "arguments": json.dumps({"script": f"echo edit-{index} >> /article"}),
        },
    }


class AutomationModels:
    def model_fixture(self, batches=1, width=1, bulk=False, scripts=None):
        self.automation_setup()
        requests = []
        ready = threading.Event()
        resume = threading.Event()
        batch = 0

        class Server(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                requests.append((self.path, data))
                if self.path == "/systemone" and "q1" in data["questions"]:
                    instruction = data["questions"]["q1"]["instructions"]
                    if instruction == "wait":
                        ready.set()
                        resume.wait(timeout=6)
                    if instruction == "too many tokens":
                        self.send_response(400)
                        self.end_headers()
                        self.wfile.write(json.dumps({"error": {
                            "code": "systemone_invalid_request",
                            "message": "request exceeds max_input_tokens of 32768 (private detail)",
                        }}).encode())
                        return
                    if instruction == "malformed":
                        response = {"answers": {}}
                    else:
                        p = 0.8 if "useful evidence" in instruction and "current" in data["state"] else 0.2
                        if instruction == "This is current.":
                            p = 0.9 if "current" in data["state"] else 0.1
                        if instruction == "This is historical.":
                            p = 0.9 if "old" in data["state"] else 0.1
                        response = {"model": "check", "answers": {"q1": {"type": "noul", "noul": p}}}
                elif self.path == "/systemone":
                    response = {
                        "model": "check",
                        "answers": {"exception": {"type": "noul", "noul": 0.875}},
                    }
                else:
                    nonlocal batch
                    compact = "Checkpoint this unfinished mission" in str(
                        data["messages"][-1]
                    )
                    n = batch
                    if not compact:
                        batch += 1
                    if n == 1 and not compact:
                        ready.set()
                        resume.wait(timeout=30)
                    msg = {"role": "assistant", "content": "Completed article"}
                    reason = "stop"
                    if compact:
                        msg["content"] = "Finished batch " + str(n)
                    elif n < batches:
                        reason = "tool_calls"
                        calls = [tool_request(n * width + i) for i in range(width)]
                        if scripts:
                            calls[0]["function"]["arguments"] = json.dumps(
                                {"script": scripts[n]}
                            )
                        if "Acorn is now Oak" in str(data["messages"][-1]):
                            calls[0]["function"]["arguments"] = json.dumps(
                                {
                                    "script": "echo 'The current name is Oak.' > /knowledge/today.md"
                                }
                            )
                        if bulk:
                            start = n * 15 // 2
                            calls = []
                            for i in range(start, (n + 1) * 15 // 2):
                                tool = tool_request(i)
                                script = f"echo edit-{i} >> /article-{i}"
                                if i == 1407:
                                    script = (
                                        "for x in $(seq 1 1000); do true; done; "
                                        + script
                                    )
                                tool["function"]["arguments"] = json.dumps(
                                    {"script": script}
                                )
                                calls.append(tool)
                        msg = {
                            "role": "assistant",
                            "content": None,
                            "tool_calls": calls,
                        }
                    response = {
                        "id": f"reply-{n}",
                        "object": "chat.completion",
                        "created": 100,
                        "model": "writer",
                        "choices": [
                            {"index": 0, "finish_reason": reason, "message": msg}
                        ],
                        "usage": {
                            "prompt_tokens": 30,
                            "completion_tokens": 25,
                            "total_tokens": 55,
                        },
                    }
                self.send_response(200)
                self.end_headers()
                try:
                    self.wfile.write(json.dumps(response).encode())
                except BrokenPipeError:
                    pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Server)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.addCleanup(resume.set)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        path = Path(self.tmp) / "providers.toml"
        path.write_text(f"""version = 1
[providers.fixture]
family="openai-compatible"
base_url="http://127.0.0.1:{server.server_port}"
anonymous=true
[providers.fixture.models.check]
protocol="systemone"
capabilities=["binary","box","image"]
[providers.fixture.models.writer]
protocol="openai-chat"
capabilities=["tools"]
""")
        self.env["TING_MODELS_FILE"] = str(path)
        self.restart_automation()
        result = self.shell(f"""mkdir -p {DIR}/prompts
echo 'Check carefully.' > {DIR}/prompts/editor.md
cat > /.config/models.toml <<'END'
{ROLES}
END
cat > {DIR}/edit.py <<'END'
{SCRIPT}
END""")
        self.assertEqual(result["exit_code"], 0, result)
        return requests, ready, resume

    def terminal(self, timeout=12):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            runs = self.automation("runs")["items"]
            if runs and runs[0]["status"] in (
                "failed",
                "skipped",
                "succeeded",
                "interrupted",
            ):
                return self.automation("show", name=runs[0]["id"])
            time.sleep(0.05)
        self.fail(str(runs)[:1000])

    def test_decide_unconfigured(self):
        self.automation_setup()
        help_result = self.shell("decide --help")
        self.assertEqual(help_result["exit_code"], 0)
        for hint in ["--paths", "--glob", "--tsv", "--json", "default: decision", "rg -l", "ting search -l"]:
            self.assertIn(hint, help_result["stdout"])
        invalid = self.shell("decide --statment test")
        self.assertEqual(invalid["exit_code"], 2)
        self.assertIn("--statement", invalid["stderr"])
        result = self.shell("echo current | decide -s test")
        self.assertEqual(result["exit_code"], 1, result)
        self.assertEqual(result["stdout"], "")
        self.assertIn("No decision model is currently configured for this ting", result["stderr"])

    def test_decide_default_role(self):
        requests, _, _ = self.model_fixture()
        # A custom binary role never silently becomes the default.
        config = ROLES.replace("[roles.decision]", "[roles.other]")
        self.shell(f"cat > /.config/models.toml <<'END'\n{config}END")
        result = self.shell("echo current | decide -q test")
        self.assertIn("No decision model", result["stderr"])
        self.assertEqual(requests, [])
        result = self.shell("echo current | decide --role judge -q test")
        self.assertEqual(result["stdout"], "0.800   Relevance: test\n", result)
        result = self.shell("echo current | decide --role review -q test")
        self.assertIn("No eligible route", result["stderr"])
        self.assertEqual(len(requests), 1)

    def test_decide_search_skill(self):
        import re

        self.model_fixture()
        self.shell("echo start >/marker")
        self.shell("mkdir /docs /guides; echo 'Acorn login sign in' >/docs/login.md; echo current >/notice")
        guide = self.shell("ting skill search")["stdout"]
        blocks = re.findall(r"```sh\n(.*?)```", guide, re.S)
        self.assertEqual(len(blocks), 6)
        for block in blocks[:-1]:
            for script in block.replace("\\\n", "").splitlines():
                result = self.shell(script)
                self.assertEqual(result["exit_code"], 0, (script, result))
                expected = "login.md" if script.startswith("ls ") else "/docs/login.md"
                self.assertIn("0.200" if script.startswith("cat") else expected, result["stdout"])
                if script.startswith("ting meta"):
                    dates = json.loads(result["stdout"])
                    self.assertGreater(dates["created_ms"], 0)
                    self.assertEqual(dates["created_ms"], dates["updated_ms"])
        self.assertEqual(
            self.text("exec", 'ting search -l Acorn /docs | decide -p -q "How do I sign in?" --tsv | head -n 3', actor="a").stdout,
            "0.2\t/docs/login.md\n",
        )

    def test_decide_shell(self):
        requests, _, _ = self.model_fixture()
        self.shell("mkdir /docs; echo old Acorn >'/docs/a file.md'; echo current Acorn >/docs/b.md")

        def decide(script):
            return self.call("exec", script, actor="a")["stdout"]

        self.assertEqual(decide("echo /docs/b.md | decide -s test"), "0.200   test\n")
        self.assertEqual(requests[0][1]["state"], "/docs/b.md\n")
        self.assertEqual(decide("cat /docs/b.md | decide -q test"), "0.800   Relevance: test\n")
        result = json.loads(
            decide(
                "cd /docs; decide -g '*.md' -g 'b.*' -s first -q 'Where is Acorn?' -s second --json"
            )
        )
        self.assertEqual(result["statements"], ["first", "second"])
        self.assertEqual(
            [row["path"] for row in result["items"]], ["/docs/b.md", "/docs/a file.md"]
        )
        self.assertEqual([row["relevance"] for row in result["items"]], [0.8, 0.2])
        self.assertEqual(result["items"][0]["probabilities"], [0.2, 0.2])
        self.assertIn("content_revision", result["items"][0]["source"])
        self.assertEqual(len(requests), 8)
        for source in ["ting search -l Acorn /docs", "rg -l Acorn /docs", "grep -rl Acorn /docs"]:
            self.assertEqual(
                decide(f"set -o pipefail; {source} | decide --paths -q test --tsv | head -n 1"),
                "0.8\t/docs/b.md\n",
            )
        self.assertEqual(
            set(self.text("search", "-l", "Acorn", "/docs", actor="a").stdout.splitlines()),
            {"/docs/a file.md", "/docs/b.md"},
        )
        self.assertEqual(
            decide("cd /docs; printf 'b.md\\nb.md\\n' | decide -p -s test --tsv"),
            "0.2\t/docs/b.md\n",
        )
        self.assertEqual(len(requests), 15)
        self.assertEqual(decide("printf '' | decide --paths -s test"), "")
        self.assertEqual(decide("decide -g '/docs/*.missing' -s test"), "")
        self.shell("decide -s test /docs/b.md /missing", code=422)
        self.assertEqual(len(requests), 15)
        self.shell("decide -s malformed /docs/b.md", code=422)
        self.assertEqual(len(requests), 16)
        self.assertIn("--paths", self.shell("decide --help")["stdout"])
        self.shell("echo /docs/b.md >/list")
        self.assertEqual(decide("decide --paths -s test --tsv </list"), "0.2\t/docs/b.md\n")
        restricted = self.restrict(
            identity="codex:a", tings=[self.ting_id], actions=["resource.read"]
        )
        result = self.http(
            "POST",
            f"tings/{self.ting_id}/exec",
            {"read_only": True, "script": "decide -s test --tsv /docs/b.md"},
            token=restricted,
        )
        self.assertEqual(result["stdout"], "0.2\t/docs/b.md\n")
        self.assertEqual(len(requests), 18)
        script = (
            "decide -g '/docs/*.md' -q 'Where is Acorn?' "
            "-s 'This is current.' -s 'This is historical.'"
        )
        self.assertEqual(
            self.call("exec", "--read-only", script, actor="a")["stdout"],
            "Relevance: Where is Acorn?\nS1: This is current.\nS2: This is historical.\n\n"
            "Relevance   P(S1)   P(S2)   Path\n"
            "    0.800   0.900   0.100   /docs/b.md\n"
            "    0.200   0.100   0.900   /docs/a file.md\n",
        )

    def test_decide_index_size_limit(self):
        requests, _, _ = self.model_fixture()
        # The last word must be indexed and reach the provider, even with multibyte text.
        tail = " current"
        body = "ø" + "x" * (65536 - len(tail) - 2) + tail
        self.assertEqual(len(body.encode()), 65536)
        self.call("cp", "-", ":/exact", actor="a", data=body)
        self.call("cp", "-", ":/over", actor="a", data=body + "!")
        for source in ["ting search -l current /exact | decide -p", "cat /exact | decide"]:
            result = self.shell(f"{source} -q test --tsv")
            self.assertTrue(result["stdout"].startswith("0.8"), result)
            self.assertEqual(requests[-1][1]["state"], body)
        for script in ["decide -s test /exact /over", "cat /over | decide -s test"]:
            self.shell(script, code=422)
        self.assertEqual(len(requests), 2)
        failure = self.shell("decide -s 'too many tokens' /exact", code=422)
        self.assertIn("input token limit exceeded", failure["message"])
        self.assertNotIn("private detail", str(failure))
        self.assertEqual(len(requests), 3)

    def test_decide_concurrent_edit(self):
        requests, ready, resume = self.model_fixture()
        self.shell("echo old >/article")
        with ThreadPoolExecutor(max_workers=1) as pool:
            result = pool.submit(
                self.call,
                "exec",
                "decide -s wait /article",
                actor="a",
                error="Tree changed",
            )
            try:
                self.assertTrue(ready.wait(timeout=3))
                self.assertEqual(self.shell("echo changed >/article")["exit_code"], 0)
            finally:
                resume.set()
            result.result(timeout=6)
        self.assertEqual(len(requests), 1)

    def test_decide_custodian(self):
        requests, _, resume = self.model_fixture(scripts=["echo current | decide -q test"])
        resume.set()
        self.install("""from ting import subscribe, custodian

@subscribe("/notice", events="resource")
def review(event):
    custodian(prompt="prompts/editor.md", role="review", mission="Find evidence")
""", name="edit")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", str(run)[:2000])
        self.assertEqual(
            [p for p, _ in requests],
            ["/chat/completions", "/systemone", "/chat/completions"],
        )
        self.assertIn("0.800   Relevance: test", str(requests[-1][1]["messages"][-1]))
        self.assertEqual(requests[1][1]["state"], "current\n")

    def test_decide_custodian_separates_writes(self):
        scripts = [
            "echo secret >/unpublished; decide -s test /unpublished",
            "echo current | decide -q test; echo forbidden >/forbidden",
            "echo done >/done",
        ]
        requests, _, resume = self.model_fixture(batches=len(scripts), scripts=scripts)
        resume.set()
        self.install(SCRIPT, name="edit", allow=["resource.write"])
        self.shell("echo notice >/notice")
        self.assertEqual(self.terminal()["status"], "succeeded")
        self.assertEqual(
            [data["state"] for path, data in requests if path == "/systemone"],
            [{"notice": "Preserve historic uses"}, "current\n"],
        )
        self.assertNotEqual(self.shell("cat /unpublished")["exit_code"], 0)
        self.assertNotEqual(self.shell("cat /forbidden")["exit_code"], 0)
        self.assertEqual(self.shell("cat /done")["stdout"], "done\n")

    def test_durable_mission(self):
        requests, ready, resume = self.model_fixture()
        preview = self.automation(
            "test", name="edit", at="2027-01-02T06:00:00Z", apply=False
        )
        self.assertEqual(preview.get("operation", {}).get("role"), "judge", preview)
        self.assertEqual(requests, [])
        self.assertNotEqual(self.shell("cat /started")["exit_code"], 0)
        self.call(
            "automation",
            "enable",
            "edit",
            "--revision",
            str(preview["revision"]),
            actor="a",
        )
        self.shell("echo notice >/notice")
        if not ready.wait(timeout=8):
            self.fail(str(self.terminal())[:1400])
        self.assertEqual(self.shell("cat /started")["stdout"], "yes")
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\n")
        resume.set()
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", str(run)[:2000])
        self.assertEqual(self.shell("cat /report")["stdout"], "Completed article")
        self.assertEqual(
            [p for p, _ in requests],
            ["/systemone", "/chat/completions", "/chat/completions"],
        )
        self.assertEqual(requests[0][1]["questions"]["exception"]["type"], "noul")
        self.assertEqual(
            [v["kind"] for v in run["operations"]["items"]],
            ["request", "result", "request", "model", "tool", "result"],
        )
        self.assertNotIn("_rig", str(run))
        report = run["operations"]["items"][-1]["detail"]
        self.assertEqual(
            (report["turns"], report["tools"], report["usage"]["input_tokens"]),
            (2, 1, 60),
        )
        older = self.automation(
            "show", name=run["id"], before=run["operations"]["items"][2]["seq"]
        )
        self.assertEqual(older["operations"]["items"], run["operations"]["items"][:2])
        self.assertTrue(run["identity"].startswith("iam-"))
        self.restart_automation()
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\n")
        self.shell(f"echo changed >{DIR}/prompts/editor.md")
        self.assertFalse(self.automation("show", name="edit")["enabled"])

    def test_mission_interrupted_inference(self):
        requests, ready, resume = self.model_fixture()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        self.assertTrue(ready.wait(timeout=8))
        self.restart_automation(crash=True)
        resume.set()
        run = self.terminal()
        self.assertEqual(run["status"], "failed", run)
        self.assertIn("unknown", run["details"]["error"])
        self.assertEqual(len(requests), 3)
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\n")
        self.assertNotEqual(self.shell("cat /report")["exit_code"], 0)

    def test_mission_stop_prevents_replay(self):
        requests, ready, resume = self.model_fixture()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        self.assertTrue(ready.wait(timeout=8))
        self.automation("stop", because="Review")
        resume.set()
        run = self.terminal()
        self.assertEqual(run["status"], "interrupted")
        self.automation("start")
        replay = self.automation(
            "replay", **{"from": run["seq"], "to": run["seq"], "apply": True}
        )
        self.assertEqual(replay["submitted"], 0)
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\n")
        self.assertNotEqual(self.shell("cat /report")["exit_code"], 0)

    def test_mission_concurrent_correction(self):
        requests, ready, resume = self.model_fixture(batches=2)
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        self.assertTrue(ready.wait(timeout=8))
        self.shell("echo correction > /article")
        resume.set()
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", str(run)[:1000])
        self.assertIn("Article changed", str(requests[-1][1]["messages"][-1]))
        self.assertEqual(self.shell("cat /article")["stdout"], "correction\n")

    @unittest.skipUnless(
        os.getenv("TING_LONG_MISSION"), "opt-in 3000 command recovery test"
    )
    def test_mission_scale(self):
        requests, _, resume = self.model_fixture(batches=400, bulk=True)
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        with sqlite3.connect(
            Path(self.tmp) / "tings" / (self.ting_id + ".sqlite")
        ) as db:
            until = time.monotonic() + 300
            while time.monotonic() < until:
                n = db.execute(
                    "SELECT count(*) FROM operation_history WHERE kind='tool'"
                ).fetchone()[0]
                if n >= 1407:
                    self.restart_automation(crash=True)
                    break
                if n < 1405:
                    time.sleep(0.003)
            else:
                self.fail(f"stalled after {n} calls")
            self.assertEqual(n, 1407)
            run = self.terminal(timeout=300)
            self.assertEqual(run["status"], "succeeded", str(run)[:1200])
            counts = dict(
                db.execute("SELECT kind,count(*) FROM operation_history GROUP BY kind")
            )
            self.assertEqual(counts["tool"], 3000)
            self.assertEqual(counts["model"], 400)
            self.assertGreater(counts["compaction"], 0)
            self.assertEqual(counts["result"], 2)
            actual = dict(
                db.execute(
                    "SELECT path,CAST(content AS TEXT) FROM versions JOIN resources USING(id) WHERE path LIKE '/article-%'"
                )
            )
            self.assertEqual(
                actual, {f"/article-{n}": f"edit-{n}\n" for n in range(3000)}
            )
            self.assertEqual(
                db.execute(
                    "SELECT count(*) FROM versions JOIN resources USING(id) WHERE path LIKE '/article-%'"
                ).fetchone()[0],
                3000,
            )

    def test_mission_review(self):
        requests, _, _ = self.model_fixture()
        review = self.automation("show", name="edit")
        self.assertEqual(
            review["destinations"]["review"]["routes"][0]["model"], "writer"
        )
        self.shell(f"echo updated > {DIR}/prompts/editor.md")
        self.automation("enable", name="edit", review=review["review_id"], code=409)
        current = self.automation("show", name="edit")
        self.call(
            "automation", "enable", "edit", "--review", current["review_id"], actor="a"
        )
        self.assertTrue(self.automation("show", name="edit")["enabled"])
        self.shell(
            "cat > /.config/models.toml <<'END'\n"
            + ROLES.replace("Proofread", "Verify")
            + "\nEND"
        )
        self.assertFalse(self.automation("show", name="edit")["enabled"])
        self.assertEqual(requests, [])

    def test_mission_denied_write(self):
        requests, _, _ = self.model_fixture()
        self.call("automation", "enable", "edit", "--allow", "resource.read", actor="a")
        self.shell("echo notice >/notice")
        self.assertEqual(self.terminal()["status"], "failed")
        self.assertNotEqual(self.shell("cat /started")["exit_code"], 0)
        self.assertEqual(requests, [])

    def test_library_example(self):
        requests, _, resume = self.model_fixture()
        resume.set()
        example = Path(__file__).resolve().parents[1] / "design/automation/example"
        source = (example / "library.py").read_text()
        prompt = (example / "prompts/librarian.md").read_text()
        roles = (
            ROLES
            + """
[roles.flash]
description="Small edit"
routes=[{provider="fixture", model="writer"}]
"""
        )
        t = self.shell(f"""mkdir -p /knowledge /changes /reviews
echo 'The current name is Acorn.' >/knowledge/today.md
echo 'The first name was Acorn.' >/knowledge/history.md
cat > /.config/models.toml <<'END'
{roles}
END
cat > {DIR}/prompts/librarian.md <<'END'
{prompt}
END
cat > {DIR}/library.py <<'END'
{source}
END""")
        self.assertEqual(t["exit_code"], 0, t)
        self.call("automation", "enable", "library", actor="a")
        self.shell(
            "echo 'Acorn is now Oak. Preserve historical uses.' > /changes/name.md"
        )
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", str(run)[:1900])
        self.assertEqual(run["operations"]["items"][-1]["detail"]["role"], "review")
        self.assertEqual(run["operations"]["items"][1]["detail"]["role"], "decision")
        self.assertIn("Acorn is now Oak", requests[1][1]["messages"][-1]["content"])
        self.assertIn("Completed article", self.shell("cat /reviews/*.md")["stdout"])
        self.assertEqual(
            self.shell("cat /knowledge/today.md")["stdout"],
            "The current name is Oak.\n",
        )
        self.assertEqual(
            self.shell("cat /knowledge/history.md")["stdout"],
            "The first name was Acorn.\n",
        )
        next_day = self.automation("test", name="library", at="2027-01-02T06:00:00Z")
        self.assertIsNone(next_day.get("operation"))
        self.assertNotIn("error", next_day)
        self.assertEqual(next_day["effects"], [])

    def test_pinned_decision_image(self):
        requests, _, _ = self.model_fixture()
        src = Path(self.tmp) / "image.png"
        import base64

        src.write_bytes(
            base64.b64decode(
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
            )
        )
        self.call("cp", str(src), ":/image.png", actor="a")
        self.install("""from ting import subscribe, resource, decision
@subscribe("/notice", events="resource")
def inspect(e):
    image = resource("/image.png")
    r = decision(role="judge",
        questions={"exception":{"type":"binary","instructions":"Exception?"}},
        state=[{"type":"image","resource":image.path,"revision":image.content_revision}])
    assert r.answers["exception"].probability > 0.5
""")
        self.shell("echo check >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", str(run)[:1200])
        self.assertEqual(
            requests[0][1]["state"][0]["image_url"]["url"],
            "data:image/png;base64," + base64.b64encode(src.read_bytes()).decode(),
        )

    def test_automation_upgrade_legacy_grant(self):
        self.automation_setup()
        self.install(
            """from pathlib import Path
@subscribe("/start")
def test(event):
    Path("/forbidden").write_text("attempt")""",
            allow=["resource.read"],
        )
        self.server.terminate()
        self.server.wait(timeout=4)
        with sqlite3.connect(
            Path(self.tmp) / "tings" / (self.ting_id + ".sqlite")
        ) as db:
            old = db.execute("SELECT agent_id FROM automation_actors").fetchone()[0]
            db.executescript("""
                UPDATE definitions SET grants=json_remove(grants,'$.iam','$.approval');
                DROP TABLE automation_actors;
                ALTER TABLE hooks DROP COLUMN exclude_self;
                DROP TRIGGER retire_schedule;
                DROP TABLE occurrences;
                DROP TABLE schedules;
                DROP TABLE sent_once;
                DROP TABLE continuations;
                DROP TABLE operation_history;
                DROP INDEX active_operations;
                ALTER TABLE resources DROP COLUMN created;
                ALTER TABLE deleted DROP COLUMN created;
                PRAGMA user_version=13;
            """)
        with sqlite3.connect(Path(self.tmp) / "registry.sqlite") as db:
            db.executescript("DROP TABLE automation_keys; PRAGMA user_version=13;")
            for table in ("joined_tings", "identity_tings", "participation", "agents"):
                db.execute(f"DELETE FROM {table} WHERE agent_id=?", (old,))
        self.start_server()
        self.shell("echo test >/start")
        run = self.terminal()
        self.assertTrue(run["identity"].startswith("automation-res-"))
        self.assertEqual(run["status"], "failed")
        self.assertNotEqual(self.shell("cat /forbidden")["exit_code"], 0)
        record = self.automation("enable", name="check", allow=["resource.write"])
        self.assertTrue(record["iam"].startswith("iam-"))
        self.shell("echo again >/start")
        self.assertEqual(self.wait_runs(2)[0]["status"], "succeeded")

    def test_mission_listing_cannot_refresh_stale_write(self):
        scripts = [
            "echo original > /article",
            "ls /",
            "echo stale > /article",
            "cat /article",
            "echo checked >> /article",
        ]
        requests, ready, resume = self.model_fixture(
            batches=len(scripts), scripts=scripts
        )
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        self.assertTrue(ready.wait(timeout=8))
        self.shell("echo correction > /article")
        resume.set()
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", str(run)[:1000])
        self.assertIn("Article changed", str(requests[4][1]["messages"][-1]))
        self.assertEqual(self.shell("cat /article")["stdout"], "correction\nchecked\n")

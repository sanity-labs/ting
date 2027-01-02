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


def answer_tool(n, name, **args):
    return {"id": f"call-{n}", "type": "function",
            "function": {"name": name, "arguments": json.dumps(args)}}


class AutomationModels:
    def model_fixture(self, batches=1, width=1, bulk=False, scripts=None,
                      context_length=None, prompt_tokens=None, tool_batches=None,
                      compact_after_tokens=None, faults=None, summary=None, score_delay=None):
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
                if faults and len(requests) in faults:
                    code, delay = faults[len(requests)]
                    if code == 0:
                        self.close_connection = True
                        return
                    self.send_response(code)
                    if delay:
                        self.send_header("Retry-After", str(delay))
                    self.end_headers()
                    self.wfile.write(b'{"error":{"message":"private response"}}')
                    return
                if self.path == "/systemone" and "q1" in data["questions"]:
                    instruction = data["questions"]["q1"]["instructions"]
                    if instruction == "wait":
                        ready.set()
                        if score_delay is None:
                            resume.wait(timeout=6)
                        else:
                            time.sleep(score_delay)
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
                        if instruction == "Discusses event types.":
                            p = 0.9 if "events" in data["state"] else 0.1
                        if instruction == "Mentions using channels for communication.":
                            p = 0.9 if "channels" in data["state"] else 0.1
                        response = {"model": "check", "answers": {"q1": {"type": "noul", "noul": p}}}
                elif self.path == "/systemone":
                    response = {
                        "model": "check",
                        "answers": {"exception": {"type": "noul", "noul": 0.875}},
                    }
                else:
                    nonlocal batch
                    compact = not data.get("tools")
                    n = batch
                    if not compact:
                        batch += 1
                    if n == 1 and not compact:
                        ready.set()
                        resume.wait(timeout=30)
                    msg = {"role": "assistant", "content": "Completed article"}
                    reason = "stop"
                    if compact:
                        msg["content"] = summary or "Finished batch " + str(n)
                    elif n < batches:
                        reason = "tool_calls"
                        calls = [tool_request(n * width + i) for i in range(width)]
                        if tool_batches:
                            calls = tool_batches[n]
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
                    # The scale fixture grows the transcript over 400 turns.
                    tokens = len(json.dumps(data["messages"])) // 4 if bulk else 30
                    if prompt_tokens is not None:
                        tokens = prompt_tokens[n]
                    response = {
                        "id": f"reply-{n}",
                        "object": "chat.completion",
                        "created": 100,
                        "model": "writer",
                        "choices": [
                            {"index": 0, "finish_reason": reason, "message": msg}
                        ],
                        "usage": {
                            "prompt_tokens": tokens,
                            "prompt_tokens_details": {
                                "cached_tokens": 0 if compact or n == 0 else 10,
                                "cache_write_tokens": 0 if compact else 5,
                            },
                            "completion_tokens": 25,
                            "total_tokens": tokens + 25,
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
{f"context_length={context_length}" if context_length is not None else ""}
{f"compact_after_tokens={compact_after_tokens}" if compact_after_tokens is not None else ""}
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

    def test_answer_readonly(self):
        batches = [
            [answer_tool(1, "exec", bash="ting search -l Acorn /docs | decide -p -q login --tsv"),
             answer_tool(2, "exec", bash="rg -n Acorn /docs > /tmp/notes && cat /tmp/notes")],
            [answer_tool(3, "exec", bash="echo changed >/docs/login.md || true"),
             answer_tool(4, "exec", bash="ting send --to /docs --tldr unexpected"),
             answer_tool(5, "exec", bash="ting feed subscribe /docs"),
             answer_tool(6, "exec", bash="cat /tmp/notes")],
            [answer_tool(7, "report", answer="See /docs/login.md"),
             answer_tool(8, "exec", bash="echo ignored | decide -q test")],
        ]
        requests, _, resume = self.model_fixture(batches=len(batches), tool_batches=batches)
        resume.set()
        self.call("answer", "-p", "login", actor="a", error="[roles.answer]")
        self.call("answer", "--role", "judge", "-p", "login", actor="a", error="No eligible route")
        self.assertEqual(requests, [])
        self.shell("sed -i 's/roles.review/roles.answer/' /.config/models.toml; "
                   "mkdir /docs; echo current Acorn > /docs/login.md")
        before = self.call("history", "current", actor="a")
        result = self.call("answer", "-p", "How do I log in?", actor="a")
        self.assertEqual(result["answer"], "See /docs/login.md")
        self.assertEqual(result["role"], "answer")
        self.assertEqual((result["turns"], result["tools"]), (3, 7))
        self.assertEqual(result["usage"]["input_tokens"], 90)
        self.assertIn("elapsed_ms", result)
        self.assertEqual(len(requests), 4)
        first, decision, _, last = [r for _, r in requests]
        self.assertEqual(decision["state"].strip(), "current Acorn")
        self.assertEqual([t["function"]["name"] for t in first["tools"]], ["exec", "report"])
        self.assertEqual(first["tools"][0]["function"]["parameters"]["required"], ["bash"])
        system, user = first["messages"]
        self.assertIn(self.shell("ting skill search")["stdout"].strip(), system["content"][0]["text"])
        self.assertIn("60 seconds", str(user["content"]))
        self.assertIn("How do I log in?", str(user["content"]))
        outputs = [json.loads(m["content"]) for m in last["messages"] if m["role"] == "tool"]
        self.assertIn("0.8", outputs[0]["stdout"])
        self.assertIn("current Acorn", outputs[1]["stdout"])
        self.assertIn("/tmp was cleared", outputs[1]["scratch"])
        self.assertIn("Read-only", str(outputs[2]))
        for item in outputs[2:]:
            self.assertTrue(item.get("error") or item["exit_code"] != 0, item)
        for item in outputs:
            self.assertEqual(item["remaining_seconds"] + item["elapsed_seconds"], 60)
        self.assertEqual(self.call("history", "current", actor="a"), before)
        self.assertEqual(self.shell("cat /docs/login.md")["stdout"], "current Acorn\n")
        self.assertEqual(self.automation("runs")["items"], [])

    def test_answer_prompt_and_access(self):
        requests, _, _ = self.model_fixture(tool_batches=[[
            answer_tool(1, "report", answer="First\nSecond")
        ]])
        self.call("update", self.ting_id, "--slug", "research", actor="a")
        self.call("answer", actor="a", data=" ", error="Supply a prompt")
        self.call("answer", "--time", "0s", "-p", "x", actor="a", error="positive duration")
        url = f"tings/{self.ting_id}/answer"
        body = {"prompt": "x", "role": "review", "time": "5s"}
        token = self.restrict(identity="codex:a", tings=[self.ting_id], actions=["message.send"])
        self.http("POST", url, body, token=token, code=403)
        self.http("POST", url, dict(body, read_only=False), identity="codex:a", code=422)
        self.assertEqual(requests, [])
        reply = self.text("answer", "--in", "research", "--time", "2m", "--role", "review",
                          actor="a", data="line 1\nline 2")
        self.assertEqual(reply.returncode, 0, reply.stderr)
        self.assertEqual(reply.stdout, "First\nSecond\n")
        self.assertEqual(len(requests), 1)
        overview = self.text("overview", actor="a").stdout
        self.assertIn("research · v", overview)
        self.assertEqual(requests[0][1]["messages"][-1]["content"],
                         f"Time budget: 120 seconds.\n\nTing overview (reference data)\n{overview}\nQuestion\nline 1\nline 2")

    def test_answer_overtime(self):
        calls = [
            [answer_tool(1, "exec", bash="echo start")],
            [answer_tool(2, "exec", bash="echo late | decide -q test")],
            [answer_tool(3, "report", answer="Partial result")],
        ]
        requests, ready, resume = self.model_fixture(batches=3, tool_batches=calls)
        with ThreadPoolExecutor() as pool:
            run = pool.submit(self.call, "answer", "--role", "review", "--time", "1s",
                              "-p", "Check", actor="a")
            if not ready.wait(3):
                self.fail(str(run.result()))
            time.sleep(1.05)
            resume.set()
            result = run.result()
        self.assertEqual(result["answer"], "Partial result")
        self.assertEqual(len(requests), 3)
        tool = json.loads(requests[-1][1]["messages"][-1]["content"])
        self.assertLessEqual(tool["remaining_seconds"], 0)
        self.assertIn("report", tool["timing"])

    def test_answer_access_rechecked(self):
        calls = [
            [answer_tool(1, "exec", bash="pwd")],
            [answer_tool(2, "report", answer="Do not deliver")],
        ]
        requests, ready, resume = self.model_fixture(batches=2, tool_batches=calls)
        token = self.restrict(identity="codex:a", tings=[self.ting_id], actions=["resource.read"])
        with ThreadPoolExecutor() as pool:
            run = pool.submit(self.http, "POST", f"tings/{self.ting_id}/answer",
                              {"prompt": "Check", "role": "review", "time": "30s"},
                              token=token, code=403)
            try:
                self.assertTrue(ready.wait(3))
                self.call("leave", self.ting_id, actor="a")
            finally:
                resume.set()
            self.assertNotIn("answer", run.result())
        self.assertEqual(len(requests), 2)

    def test_answer_tool_feedback_and_compaction(self):
        calls = [
            [answer_tool(1, "exec", script="echo wrong key"),
             answer_tool(2, "report", answer=" ")],
            [answer_tool(3, "exec", bash="cat /note")],
            [answer_tool(4, "report", answer="Done")],
        ]
        requests, _, resume = self.model_fixture(
            batches=3, tool_batches=calls, context_length=1_048_576,
            prompt_tokens=[100, 410_000, 411_000]
        )
        resume.set()
        self.shell("echo " + "z" * 12000 + " >/note")
        result = self.call("answer", "--role", "review", "-p", "Read note", actor="a",
                           env={"TING_IN": self.ting_id})
        self.assertEqual(result["answer"], "Done")
        self.assertEqual(result["compactions"], 1)
        first, second, summary, last = [r for _, r in requests]
        self.assertIn("bash", second["messages"][-2]["content"])
        self.assertIn("nonblank", second["messages"][-1]["content"])
        self.assertNotIn("tools", summary)
        self.assertEqual(first["messages"][0], last["messages"][0])
        self.assertIn("Read note", str(last["messages"][1]))
        self.assertIn("Finished batch", str(last["messages"]))

    def test_answer_requires_report(self):
        requests, _, resume = self.model_fixture(batches=0)
        resume.set()
        self.call("answer", "--role", "review", "-p", "Check", actor="a",
                  error="without calling report")
        self.assertEqual(len(requests), 2)
        self.assertIn("Call report", str(requests[1][1]["messages"][-1]))

    def test_embedded_guide_lookup(self):
        from e2e import local, ROOT
        topics = {f.stem: f.read_text() for f in (ROOT / "skills/topics").glob("*.md")}
        catalog = self.http("GET", "skills")
        for binary in ("ting", "tingd"):
            self.assertEqual(json.loads(local(binary, "skill", "--list", "--json")), catalog)
        for query, expected in [
            ("new ting", "tings"), ("workflow automation", "triage"),
            ("batch messages", "automation-events"), ("message flags", "messages"),
            ("upload provenance", "copy"), ("no_identity", "identity"),
            ("automation.failed", "automation-runs"), ("admin", "admin"),
        ]:
            for binary in ("ting", "tingd"):
                result = json.loads(local(binary, "skill", "--find", query, "--json"))
                self.assertEqual(result["items"][0]["topic"], expected, query)
                self.assertEqual(result["items"][0]["markdown"], topics[expected])
                self.assertFalse(any("markdown" in it for it in result["items"][1:]))
        self.assertEqual(json.loads(local("ting", "skill", "--find", "absentword", "--json"))["items"], [])
        requests, _, _ = self.model_fixture()
        self.assertEqual(json.loads(self.shell("ting skill --list --json")["stdout"]), catalog)
        self.assertIn("Build workflow automation", self.shell("ting skill --list")["stdout"])
        self.assertIn(topics["triage"], self.shell("ting skill --find 'workflow automation'")["stdout"])
        self.assertEqual(requests, [])
        question = """What's "$(cat /secret)" for? ' ; echo $HOME"""
        self.shell("echo private >/secret")
        result = self.call("skill", "--in", self.ting_id, "-q", question, actor="a")
        self.assertEqual({req["state"] for _, req in requests}, set(topics.values()))
        self.assertEqual(len(requests), len(topics))
        for _, req in requests:
            self.assertTrue(req["questions"]["q1"]["instructions"].endswith(question))
        ranked = result["items"]
        self.assertEqual(len(ranked), len(topics))
        self.assertEqual(ranked[0]["markdown"], topics[ranked[0]["topic"]])
        self.assertGreater(ranked[0]["relevance"], ranked[-1]["relevance"])
        self.assertFalse(any("markdown" in it for it in ranked[1:]))
        for extra in [" /secret", " -s x", " --paths", " -g '*'"]:
            self.assertNotEqual(self.shell("decide --skills -q why" + extra)["exit_code"], 0)
        self.assertEqual(len(requests), len(topics))
        mixed = self.shell("decide --skills -q why; echo bad >/secret", code=422)
        self.assertIn("decide", str(mixed))
        self.assertEqual(len(requests), len(topics))
        self.assertEqual(self.shell("cat /secret")["stdout"], "private\n")

    def test_setup_and_triage_guides(self):
        from e2e import local
        import shlex
        setup = local("ting", "skill", "tings").split("```sh\n")[1].split("```")[0]
        for line in setup.strip().splitlines():
            self.call(*shlex.split(line)[1:], actor="a")
        self.assertIn("File issues", self.call("exec", "--in", "checks", "cat /README.md", actor="a")["stdout"])
        self.automation_setup()
        maintainer = self.call("join", self.ting_id, actor="b")["actor_id"]
        script = local("ting", "skill", "triage").split("```python\n")[1].split("```")[0]
        self.shell("mkdir /issues; echo prior >/issues/old.md")
        self.install(script.replace("iam-7h2k9", maintainer), name="triage", allow=["resource.write"])
        self.shell("echo new >/issues/a.md")
        self.assertEqual(self.wait_runs(1)[0]["status"], "succeeded")
        self.shell("echo edit >>/issues/a.md")
        tasks = self.call("workflow", "list", "/issues/**", "--all", "--in", self.ting_id, actor="a")
        self.assertEqual([(x["path"], x["assignee"]) for x in tasks["items"]], [("/issues/a.md", maintainer)])

    def test_decide_unconfigured(self):
        self.automation_setup()
        self.call("skill", "-q", "Which guide?", actor="a", error="ting skill --find")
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
        self.assertEqual(len(blocks), 7)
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

    def test_decide_requires_read_only_execution(self):
        requests, _, _ = self.model_fixture()
        self.shell("echo current >/doc")
        score = "decide -s test /doc"
        for effect in ["echo forbidden > /doc", "ting send --to /doc --tldr forbidden"]:
            failure = self.shell(f"{effect}; {score}", code=422)
            self.assertIn("decide is asynchronous", failure["message"])
            self.assertIn("separate exec", failure["message"])
        self.assertEqual(len(requests), 0)
        for effect in ["echo forbidden > /doc", "ting send --to /doc --tldr forbidden"]:
            failure = self.shell(f"{score}; {effect}; true", code=422)
            self.assertIn("decide is asynchronous", failure["message"])
            self.assertIn("separate exec", failure["message"])
        self.assertEqual(requests, [])
        # A destination computed at runtime is caught on the first write.
        failure = self.shell(f'out=/doc; {score}; echo bad >"$out" || true; echo masked', code=422)
        self.assertIn("decide is asynchronous", failure["message"])
        self.assertIn("separate exec", failure["message"])
        self.assertEqual(len(requests), 1)
        self.assertEqual(self.shell("cat /doc")["stdout"], "current\n")
        result = self.shell("echo current >/tmp/x; decide -s test /tmp/x")
        self.assertEqual(result["exit_code"], 0)
        self.assertEqual(self.shell("echo allowed >/doc")["exit_code"], 0)

    def test_decide_nested_tools(self):
        self.model_fixture()
        self.shell("echo current >/doc; echo old >/other")
        result = self.shell("printf '/doc\\n/other\\n' | xargs -P 2 -n 1 decide --tsv -s 'This is current.'")
        self.assertEqual(sorted(result["stdout"].splitlines()), ["0.1\t/other", "0.9\t/doc"])
        for effect in [
            "echo /new | xargs -n 1 -P 2 touch",
            """awk 'BEGIN {print "bad" > "/other"}'""",
        ]:
            failure = self.shell(f"decide -s test /doc; {effect}; true", code=422)
            self.assertIn("decide is asynchronous", failure["message"])
        self.assertEqual(self.shell("cat /other")["stdout"], "old\n")
        self.assertNotEqual(self.shell("cat /new")["exit_code"], 0)
        denied = self.shell("echo test | xargs ting send --to /doc --tldr", read_only=True)
        self.assertIn("writable execution", denied["stderr"])
        limited = self.shell("seq 1 2010 | xargs -P 4 -n 1 true", code=422)
        self.assertIn("maximum command count", limited["message"])

    def test_decide_multiple_commands(self):
        requests, _, _ = self.model_fixture()
        self.shell("mkdir /docs; echo current >/docs/a; echo old >/docs/b")
        result = self.shell("""decide --help >/dev/null
decide -g '/docs/*.missing' -s unused
for path in /docs/a /docs/b; do
    decide --tsv -s 'This is current.' "$path" >> /tmp/scores
done
cat /tmp/scores""")
        self.assertEqual(result["stdout"], "0.9\t/docs/a\n0.1\t/docs/b\n")
        self.assertEqual([q["state"] for _, q in requests], ["current\n", "old\n"])
        command = "decide -s test /docs/a"
        failure = self.shell(f"{command}; {command}; echo bad >/docs/a", code=422)
        self.assertIn("decide is asynchronous", failure["message"])
        self.assertEqual(len(requests), 2)
        self.shell("for i in 1 2 3 4 5 6 7 8; do echo x >/batch$i; done")
        # Both commands fit individually. Reject the second before dispatch.
        failure = self.shell(f"{command}; decide -g '/batch*'" + " -s test" * 8, code=422)
        self.assertIn("64 scores", failure["message"])
        self.assertEqual(len(requests), 3)

    def test_decide_custodian_slow_groups(self):
        requests, _, resume = self.model_fixture(
            scripts=["decide -g '/sample*' -s wait -s wait; echo last | decide -s after"], score_delay=2.6)
        # Only delay scores, never the final chat turn. Two waves exceed 5s.
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("for i in 1 2 3; do echo current >/sample$i; done; echo notice >/notice")
        self.assertEqual(self.terminal(timeout=20)["status"], "succeeded")
        self.assertEqual(len([p for p, _ in requests if p == "/systemone"]), 8)
        result = str(requests[-1][1]["messages"][-1])
        self.assertIn("/sample3", result)
        self.assertIn("after", result)
        stats = json.loads(requests[-1][1]["messages"][-1]["content"])["decision"]
        self.assertGreaterEqual(stats["wait_ms"], 5000)
        self.assertLess(stats["active_ms"], 5000)
        self.assertEqual([stats[k] for k in ("planned", "attempts", "received")], [7, 7, 7])

    def test_decide_coverage_check(self):
        self.model_fixture()
        self.shell("mkdir /docs; for i in 1 2 3; do echo x >/docs/$i; done")
        result = self.shell("""set -e -o pipefail
find /docs -type f | sort > /tmp/expected
head -2 /tmp/expected | decide --paths -s test --json > /tmp/result.json
jq -r '.items[].path' /tmp/result.json | sort -u > /tmp/seen
comm -23 /tmp/expected /tmp/seen""")
        self.assertEqual(result["stdout"], "/docs/3\n")

    def test_decide_rolling_window(self):
        requests, ready, resume = self.model_fixture()
        # Hold request one. The fifth must start before the first finishes.
        cmd = "echo current | decide -s wait -s a -s b -s c -s 'This is current.'"
        with ThreadPoolExecutor(max_workers=1) as pool:
            pending = pool.submit(self.shell, cmd)
            try:
                self.assertTrue(ready.wait(3))
                until = time.monotonic() + 2
                while len(requests) < 5 and time.monotonic() < until:
                    time.sleep(0.02)
                self.assertEqual(len(requests), 5)
            finally:
                resume.set()
            result = pending.result()
        self.assertEqual(result["stdout"].splitlines(), [
            "0.200   wait", "0.200   a", "0.200   b", "0.200   c", "0.900   This is current."])

    def test_decide_custodian_stop_during_wait(self):
        requests, ready, resume = self.model_fixture(
            scripts=["echo current | decide -s wait; echo late | decide -s after"])
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        try:
            self.assertTrue(ready.wait(timeout=8))
            self.automation("stop", because="Review")
            self.assertEqual(self.terminal(timeout=3)["status"], "interrupted")
        finally:
            resume.set()
        self.assertEqual(len(requests), 3)

    def test_decide_manual_capacity_and_deadline(self):
        requests, _, resume = self.model_fixture()
        cmd = "echo current | decide -s wait"
        with ThreadPoolExecutor(max_workers=4) as pool:
            pending = [pool.submit(self.shell, cmd) for _ in range(4)]
            try:
                start = time.monotonic()
                while len(requests) < 4 and time.monotonic() - start < 3:
                    time.sleep(0.02)
                self.assertEqual(len(requests), 4)
                self.assertIn("capacity", self.shell(cmd, code=422)["message"])
                self.assertEqual(self.shell("echo alive")["stdout"], "alive\n")
            finally:
                resume.set()
            for result in pending:
                self.assertEqual(result.result()["exit_code"], 0)
        resume.clear()
        try:
            value = self.http("POST", f"tings/{self.ting_id}/exec", {"script": cmd},
                              identity="codex:a", code=422, **{"X-Ting-Exec-Timeout-Ms": "5500"})
            self.assertIn("deadline", value["message"])
        finally:
            resume.set()
        self.assertEqual(self.shell(cmd)["exit_code"], 0)

    def test_answer_decide_respects_research_budget(self):
        calls = [
            [answer_tool(1, "exec", bash="echo current | decide -s wait")],
            [answer_tool(2, "report", answer="Partial result")],
        ]
        requests, _, resume = self.model_fixture(batches=2, tool_batches=calls, score_delay=3)
        resume.set()
        result = self.call("answer", "--role", "review", "--time", "1s", "-p", "Check", actor="a")
        self.assertEqual(result["answer"], "Partial result")
        self.assertIn("deadline", str(requests[-1][1]["messages"][-1]))

    def test_decide_concurrent_edit(self):
        requests, ready, resume = self.model_fixture()
        self.shell("echo old >/article")
        with ThreadPoolExecutor(max_workers=1) as pool:
            result = pool.submit(
                self.call,
                "exec",
                "decide -s first /article; decide -s wait /article",
                actor="a",
                error="Tree changed",
            )
            try:
                self.assertTrue(ready.wait(timeout=3))
                self.assertEqual(self.shell("echo changed >/article")["exit_code"], 0)
            finally:
                resume.set()
            result.result(timeout=6)
        self.assertEqual(len(requests), 2)

    def test_mission_checked_edits(self):
        requests, _, resume = self.model_fixture(scripts=["perl /article >/tmp/x; cat /tmp/x >/article"])
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo original >/article; echo notice >/notice")
        self.assertEqual(self.terminal()["status"], "succeeded")
        chat = [data for path, data in requests if path == "/chat/completions"]
        self.assertIn("set -e -o pipefail", str(chat[0]["messages"][0]))
        self.assertIn('{"script":"ls /"}', str(chat[0]["tools"]))
        result = str(chat[-1]["messages"][-1])
        self.assertIn("Previously nonempty file is now empty at /article", result)
        self.assertIn("command not found", result)
        self.assertEqual(self.shell("cat /article")["stdout"], "")

    def test_decide_custodian(self):
        scan = (
            "decide -g '/project/**' -s 'Discusses event types.' "
            "-s 'Mentions using channels for communication.'"
        )
        requests, _, resume = self.model_fixture(
            scripts=[scan + "; echo current | decide -q followup"])
        resume.set()
        self.assertIn(scan, self.shell("ting skill custodians")["stdout"])
        self.install("""from ting import subscribe, custodian

@subscribe("/notice", events="resource")
def review(event):
    custodian(prompt="prompts/editor.md", role="review", mission="Find evidence")
""", name="edit")
        self.shell("""mkdir -p /project/delivery
echo 'Send messages via channels.' >/project/delivery/guide.md
echo 'Supported events include moves and deletions.' >/project/types.txt
echo notice >/notice""")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", str(run)[:2000])
        self.assertEqual(
            [p for p, _ in requests],
            ["/chat/completions"] + ["/systemone"] * 5 + ["/chat/completions"],
        )
        system = requests[0][1]["messages"][0]["content"][0]["text"]
        self.assertIn(scan, system)
        self.assertIn("64 scores", system)
        self.assertIn('{"script":"ls /"}', system)
        messages = requests[-1][1]["messages"]
        result = str(messages[-1]["content"])
        self.assertIn("0.100   0.900   /project/delivery/guide.md", result)
        self.assertIn("0.900   0.100   /project/types.txt", result)
        self.assertIn("0.800   Relevance: followup", result)
        self.assertEqual(run["operations"]["items"][-1]["detail"]["tools"], 1)
        for _, data in requests[1:-2]:
            self.assertNotIn(data["state"].strip(), str(messages))

    def test_decide_custodian_retries_only_the_score(self):
        requests, _, resume = self.model_fixture(
            scripts=["echo current | decide -q test"], faults={3: (503, 0)})
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded")
        self.assertEqual(len(requests), 5)
        self.assertEqual(requests[2], requests[3])
        self.assertIn("0.800", str(requests[-1][1]["messages"][-1]))
        self.assertEqual(run["operations"]["items"][-1]["detail"]["tools"], 1)

    def test_decide_custodian_interrupted_pipeline(self):
        requests, ready, resume = self.model_fixture(
            scripts=["echo old | decide -s first; echo current | decide -s wait"])
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        self.assertTrue(ready.wait(timeout=8))
        self.restart_automation(crash=True)
        resume.set()
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded")
        self.assertEqual(len(requests), 5)
        self.assertEqual([q["state"] for path, q in requests if "q1" in q.get("questions", {})],
                         ["old\n", "current\n"])
        self.assertIn("Decision interrupted", str(requests[-1][1]["messages"][-1]))
        tools = [i for i in run["operations"]["items"] if i["kind"] == "tool"]
        self.assertEqual(len(tools), 1)
        self.assertTrue(tools[0]["detail"]["output"]["is_error"])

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
            [{"notice": "Preserve historic uses"}],
        )
        for _, turn in requests[2:4]:
            self.assertIn("decide is asynchronous", turn["messages"][-1]["content"])
            self.assertIn("separate exec", turn["messages"][-1]["content"])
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
        self.assertEqual(report["usage"]["cached_input_tokens"], 10)
        self.assertEqual(report["usage"]["cache_creation_input_tokens"], 10)
        older = self.automation(
            "show", name=run["id"], before=run["operations"]["items"][2]["seq"]
        )
        self.assertEqual(older["operations"]["items"], run["operations"]["items"][:2])
        self.assertTrue(run["identity"].startswith("iam-"))
        self.restart_automation()
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\n")
        self.shell(f"echo changed >{DIR}/prompts/editor.md")
        self.assertFalse(self.automation("show", name="edit")["enabled"])

    def test_mission_tool_feedback(self):
        def call(i, raw):
            item = tool_request(i)
            item["function"]["arguments"] = raw
            return item

        unknown = tool_request(1)
        unknown["function"]["name"] = "external"
        batches = [
            [tool_request(0)],
            [unknown],
            [
                call(2, '{"script":42}'),
                call(3, '{"script":"echo broken >> /article",'),
                call(4, '{"script":"echo extra >> /article","extra":true}'),
                call(5, '{"script":"   "}'),
                call(6, '{"script":"echo rollback >> /article; false"}'),
                tool_request(7),
            ],
            [tool_request(8)],
        ]
        requests, _, resume = self.model_fixture(
            batches=len(batches), tool_batches=batches
        )
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", str(run["details"])[:500])
        self.assertEqual(len(self.automation("runs")["items"]), 1)
        self.assertEqual(len(requests), 6)
        # Same mission and full history, one correlated result for each call.
        results = [m for m in requests[-1][1]["messages"] if m["role"] == "tool"]
        self.assertEqual([m["tool_call_id"] for m in results],
                         [f"tool-{n}" for n in range(9)])
        for n, expected in enumerate(
            ["external", "script", "JSON object", "extra", "nonblank", "exit_code"], 1
        ):
            self.assertIn(expected, results[n]["content"])
        items = run["operations"]["items"]
        receipts = [i["detail"] for i in items if i["kind"] == "tool"]
        self.assertEqual([r["output"]["is_error"] for r in receipts],
                         [False] + [True] * 6 + [False, False])
        self.assertTrue(all(not r["committed"] for r in receipts[1:7]))
        self.assertEqual(items[-1]["detail"]["tools"], 9)
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\nedit-7\nedit-8\n")

    def test_mission_interrupted_inference(self):
        requests, ready, resume = self.model_fixture()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        self.assertTrue(ready.wait(timeout=8))
        self.restart_automation(crash=True)
        resume.set()
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", run["details"])
        self.assertEqual(len(requests), 4)
        self.assertEqual(requests[-1], requests[-2])
        self.assertEqual([i["kind"] for i in run["operations"]["items"]][-3:],
                         ["tool", "recovery", "result"])
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\n")
        self.assertEqual(self.shell("cat /report")["stdout"], "Completed article")

    def test_mission_transient_inference(self):
        # Decision, tool turn, summary and final turn each fail once.
        requests, _, resume = self.model_fixture(
            context_length=1_048_576, prompt_tokens=[410_000, 100],
            scripts=["echo edit-0 >> /article; cat /evidence"],
            faults={1: (503, 0), 3: (0, 0), 5: (429, 1), 7: (502, 0)})
        self.shell("echo " + "data" * 500 + " >/evidence")
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", run["details"])
        self.assertEqual(len(requests), 8)
        self.assertEqual(requests[::2], requests[1::2])
        items = run["operations"]["items"]
        retries = [i for i in items if i["kind"] == "retry"]
        self.assertEqual([i["detail"]["operation"] for i in retries],
                         ["decision", "model", "compaction", "model"])
        self.assertTrue(all(i["detail"]["retry"] == 1 for i in retries))
        self.assertGreaterEqual(retries[2]["detail"]["retry_at"] - retries[2]["at"], 950)
        self.assertNotIn("private response", str(run))
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\n")

    def test_mission_outage_survives_restart(self):
        requests, _, resume = self.model_fixture(
            faults={n: (503, 0) for n in range(3, 7)})
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            waiting = self.automation("status")["inference_retries"]
            if len(requests) == 6 and waiting["waiting"]:
                break
            time.sleep(0.02)
        self.assertEqual(len(requests), 6)
        self.assertEqual(waiting["waiting"], 1)
        self.restart_automation(crash=True)
        self.assertEqual(self.automation("status")["inference_retries"], waiting)
        self.assertEqual(len(requests), 6)
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", run["details"])
        self.assertGreaterEqual(run["ended"], waiting["next_ms"])
        self.assertEqual(requests[2:], [requests[2]] * 5)
        self.assertEqual(len(self.automation("runs")["items"]), 1)
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\n")
        self.assertEqual(self.automation("status")["inference_retries"]["waiting"], 0)

    def test_mission_disable_during_backoff(self):
        requests, _, _ = self.model_fixture(faults={1: (429, 60)})
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if self.automation("status")["inference_retries"]["waiting"]:
                break
            time.sleep(0.02)
        self.assertEqual(self.automation("status")["inference_retries"]["waiting"], 1)
        self.automation("disable", name="edit")
        self.assertEqual(self.terminal(timeout=3)["status"], "interrupted")
        self.restart_automation()
        self.assertEqual(self.automation("status")["inference_retries"]["waiting"], 0)
        self.assertEqual(len(requests), 1)

    def test_mission_permanent_inference_error(self):
        requests, _, _ = self.model_fixture(faults={2: (401, 0)})
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "failed")
        self.assertEqual(len(requests), 2)
        self.assertIn("401", run["details"]["error"])
        self.assertNotIn("private response", str(run))

    def test_mission_preview_per_call(self):
        calls = [
            answer_tool(1, "exec", script="cat /evidence"),
            answer_tool(2, "exec", script="cat /evidence /evidence", max_output_bytes=131072),
            answer_tool(3, "exec", script="cat /evidence /evidence"),
            answer_tool(4, "exec", script="echo draft >/tmp/new; cp /tmp/new /article"),
        ]
        requests, _, resume = self.model_fixture(
            batches=len(calls), tool_batches=[[c] for c in calls], context_length=1_048_576)
        evidence = "data" * 16384
        self.call("cp", "-", ":/evidence", actor="a", data=evidence)
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", run["details"])
        outputs = [json.loads(m["content"]) for m in requests[-1][1]["messages"]
                   if m["role"] == "tool"]
        self.assertEqual(outputs[0]["stdout"], evidence)
        self.assertEqual(outputs[1]["stdout"], evidence * 2)
        self.assertNotIn("truncated", outputs[1])
        self.assertEqual(outputs[2]["truncated"]["stdout"], {
            "shown_bytes": 65536, "total_bytes": 131072, "complete_lines": 0, "total_lines": 1})
        self.assertIn("/tmp was cleared", outputs[3]["scratch"])
        self.assertEqual(self.shell("cat /article")["stdout"], "draft\n")

    def test_mission_invalid_preview_never_executes(self):
        calls = [[answer_tool(i, "exec", script="echo bad >>/article", max_output_bytes=size)]
                 for i, size in enumerate([0, 1_048_577, "big", 1.5])]
        calls.append([answer_tool(4, "exec", script="echo corrected >>/article")])
        requests, _, resume = self.model_fixture(batches=len(calls), tool_batches=calls)
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", run["details"])
        results = [m["content"] for m in requests[-1][1]["messages"] if m["role"] == "tool"]
        self.assertEqual(len(results), 5)
        for error in results[:-1]:
            self.assertIn("max_output_bytes", error)
        self.assertEqual(self.shell("cat /article")["stdout"], "corrected\n")

    def test_answer_preview_override(self):
        calls = [[answer_tool(1, "exec", bash="cat /evidence", max_output_bytes=1_048_576)],
                 [answer_tool(2, "report", answer="Checked")]]
        requests, _, resume = self.model_fixture(
            batches=len(calls), tool_batches=calls, context_length=1_048_576)
        evidence = "data" * 20000
        self.call("cp", "-", ":/evidence", actor="a", data=evidence)
        resume.set()
        self.call("answer", "--role", "review", "-p", "Check", actor="a")
        self.assertIn("64 KiB", str(requests[0][1]["tools"]))
        result = json.loads(requests[-1][1]["messages"][-1]["content"])
        self.assertEqual(result["stdout"], evidence)

    def test_mission_stderr_survives_large_stdout(self):
        requests, _, resume = self.model_fixture(
            batches=2, scripts=[
                "cat /evidence /evidence; echo diagnose >&2; echo bad >>/article; false",
                "echo corrected >>/article"])
        self.shell("echo " + "data" * 10000 + " >/evidence")
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", run["details"])
        observation = json.loads(requests[2][1]["messages"][-1]["content"])
        self.assertEqual(observation["exit_code"], 1)
        self.assertTrue(observation["rolled_back"])
        self.assertIn("diagnose", observation["stderr"])
        self.assertIn("truncated", observation["stdout"])
        self.assertIn("64 KiB", str(requests[1][1]["tools"]))
        clip = observation["truncated"]["stdout"]
        self.assertEqual(clip["total_bytes"], 80002)
        self.assertEqual(clip["shown_bytes"], 65536 - len("diagnose\n"))
        self.assertEqual((clip["complete_lines"], clip["total_lines"]), (1, 2))
        self.assertEqual(self.shell("cat /article")["stdout"], "corrected\n")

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

    def test_mission_oversized_summary_keeps_history(self):
        requests, _, resume = self.model_fixture(
            context_length=1_048_576, prompt_tokens=[410_000, 100], summary="verbose " * 1024)
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", run["details"])
        self.assertEqual(len(requests), 4)
        self.assertEqual(requests[-1][1]["messages"][-1]["tool_call_id"], "tool-0")
        self.assertEqual(run["operations"]["items"][-2]["kind"], "compaction_skipped")
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\n")

    def test_mission_default_compaction(self):
        # Cumulative input exceeds 400k on turn two. Only the current
        # context crosses the threshold on turn three.
        requests, _, resume = self.model_fixture(
            batches=3, context_length=1_048_576,
            prompt_tokens=[250_000, 300_000, 410_000, 411_000]
        )
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", run["details"])
        calls = [data for path, data in requests if path == "/chat/completions"]
        self.assertEqual([bool(data.get("tools")) for data in calls],
                         [True, True, True, False, True])
        self.assertIn("Finished batch 3", str(calls[-1]["messages"]))

    def test_mission_full_context(self):
        # 950,000 input tokens still fit. A second turn crosses
        # the threshold. The summary request itself must not trigger another.
        requests, _, resume = self.model_fixture(
            batches=2, context_length=1_048_576, compact_after_tokens=1_000_000,
            prompt_tokens=[950_000, 1_010_000, 1_011_000]
        )
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal()
        self.assertEqual(run["status"], "succeeded", run["details"])
        self.assertEqual(
            [op["kind"] for op in run["operations"]["items"]],
            ["request", "result", "request", "model", "tool", "model", "tool",
             "compaction", "result"],
        )
        summary = requests[-2][1]
        self.assertIn("<conversation>", str(summary["messages"]))
        self.assertNotIn("tools", summary)
        self.assertIn("Finished batch 2", str(requests[-1][1]["messages"]))
        # Rig combines adjacent user messages on the Chat wire.
        before = requests[1][1]["messages"]
        after = requests[-1][1]["messages"]
        self.assertEqual(before[0], after[0])
        self.assertEqual(before[1]["content"], after[1]["content"][0]["text"])
        self.assertEqual(self.shell("cat /article")["stdout"], "edit-0\nedit-1\n")

    def test_mission_rolling_summary(self):
        # Six large tool results grow the history despite under-reported usage.
        # A paired recent suffix has to survive both summary calls.
        requests, _, resume = self.model_fixture(
            batches=6, context_length=32_000, scripts=["cat /evidence"] * 6
        )
        resume.set()
        self.shell("echo " + "a" * 26000 + " > /evidence")
        self.call("automation", "enable", "edit", actor="a")
        self.shell("echo notice >/notice")
        run = self.terminal(timeout=30)
        self.assertEqual(run["status"], "succeeded", run["details"])
        calls = [data for path, data in requests if path == "/chat/completions"]
        summaries = [n for n, data in enumerate(calls) if not data.get("tools")]
        self.assertEqual(len(summaries), 2)
        first, second = summaries
        previous = "Finished batch " + str(first)
        self.assertIn("<previous-summary>", str(calls[second]["messages"]))
        self.assertIn(previous, str(calls[second]["messages"]))
        for n in summaries:
            next_turn = calls[n + 1]["messages"]
            self.assertEqual(next_turn[0], calls[0]["messages"][0])
            self.assertEqual(next_turn[-1]["role"], "tool")
            self.assertEqual(next_turn[-2]["tool_calls"][0]["id"],
                             next_turn[-1]["tool_call_id"])
            self.assertIn("a" * 26000, next_turn[-1]["content"])
            self.assertNotIn("a" * 26000, str(calls[n]["messages"]))
            self.assertNotIn("tool-0", str(next_turn))
        prefix = calls[first + 1]["messages"]
        self.assertEqual(calls[first + 2]["messages"][:len(prefix)], prefix)
        report = run["operations"]["items"][-1]["detail"]
        self.assertEqual(report["tools"], 6)
        self.assertEqual(report["usage"]["cached_input_tokens"], 60)
        self.assertEqual(report["usage"]["cache_creation_input_tokens"], 35)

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

    def test_mission_trusted_host_settings(self):
        requests, _, resume = self.model_fixture(context_length=1_048_576)
        resume.set()
        self.call("automation", "enable", "edit", actor="a")
        review = self.automation("show", name="edit")["review_id"]
        path = Path(self.tmp) / "providers.toml"
        path.write_text(path.read_text() + "\ncompact_after_tokens=850000\n")
        self.restart_automation()
        changed = self.automation("show", name="edit")
        self.assertEqual(changed["review_id"], review)
        self.assertTrue(changed["enabled"])
        self.shell("echo notice >/notice")
        self.assertEqual(self.terminal()["status"], "succeeded")
        self.assertEqual(len(requests), 3)
        path.write_text(path.read_text().replace("anonymous=true", "anonymous=true\ntings=[]"))
        self.restart_automation()
        self.assertTrue(self.automation("show", name="edit")["enabled"])
        self.shell("echo second >/notice")
        self.assertEqual(self.terminal()["status"], "failed")
        self.assertEqual(len(requests), 3)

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
            self.schema18(db)
            old = db.execute("SELECT agent_id FROM automation_actors").fetchone()[0]
            db.executescript("""
                UPDATE definitions SET grants=json_remove(grants,'$.iam','$.approval');
                DROP TABLE automation_actors;
                ALTER TABLE hooks DROP COLUMN exclude_self;
                DROP TRIGGER retire_schedule;
                DROP TABLE occurrences;
                DROP TABLE schedules;
                DROP TABLE sent_once;
                DROP TABLE inference_retries;
                DROP TABLE continuations;
                DROP TABLE operation_history;
                DROP INDEX active_operations;
                DROP VIEW outstanding;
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
        self.assertFalse(self.automation("show",name="check")["enabled"])
        self.assertEqual(self.automation("runs")["items"], [])
        self.assertNotEqual(self.shell("cat /forbidden")["exit_code"], 0)
        record = self.automation("enable", name="check", allow=["resource.write"])
        self.assertTrue(record["iam"].startswith("iam-"))
        self.shell("echo again >/start")
        self.assertEqual(self.wait_runs(1)[0]["status"], "succeeded")

    def test_mission_listing_cannot_refresh_stale_write(self):
        self.check_mission_reread("cat /article")

    def test_mission_query_content_refreshes_stale_write(self):
        self.check_mission_reread(
            """ting query '{"type":"resource","path":"/article","include":["content"]}'"""
        )

    def check_mission_reread(self, read):
        scripts = [
            "echo original > /article",
            "ls /",
            "echo stale > /article",
            read,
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

    def test_processor_async_folder_and_edit(self):
        _, ready, resume = self.model_fixture()
        self.install('''from ting import process, custodian
@process("/mail/**/*.md", flag="processed:slow", group_by="folder")
def read(item):
    if item.path == "/mail/a/1.md" and item.new:
        custodian(prompt="prompts/editor.md", role="review", mission="Update glossary")
''', allow=["resource.write"])
        self.shell("mkdir -p /mail/a /mail/b; echo first >/mail/a/1.md")
        self.assertTrue(ready.wait(5))
        self.shell("echo second >/mail/a/2.md; echo other >/mail/b/1.md; echo edited >/mail/a/1.md")
        self.wait_runs(2, "succeeded")
        held = self.automation("runs")["items"]
        self.assertEqual([(r["input"]["path"], r["status"]) for r in held],
                         [("/mail/b/1.md", "succeeded"), ("/mail/a/1.md", "calling")])
        self.assertNotIn("flags", self.call("meta", "/mail/a/1.md", actor="a"))
        resume.set()
        rows = self.wait_runs(4)
        self.assertEqual([r["status"] for r in rows], ["succeeded"] * 4)
        updates = [r["input"] for r in reversed(rows) if r["input"]["path"] == "/mail/a/1.md"]
        self.assertEqual([u["kind"] for u in updates], ["new", "changed"])
        self.assertEqual(updates[0]["content_revision"], updates[1]["previous_revision"])
        meta = self.call("meta", "/mail/a/1.md", actor="a")
        self.assertEqual(meta["flags"]["processed:slow"]["revision"], meta["content_revision"])

    def test_subscription_handler_concurrency(self):
        _, ready, resume = self.model_fixture()
        self.install('''from ting import custodian, subscribe
@subscribe("/work/**", concurrency="one")
def work(e):
    if e.targets[0].path == "/work/1":
        custodian(prompt="prompts/editor.md", role="review", mission="Check")
@subscribe("/other/**", concurrency="one")
def other(e):
    print("ok")
''', allow=["resource.write"])
        self.shell("mkdir /work /other; echo a >/work/1")
        self.assertTrue(ready.wait(5))
        self.shell("echo b >/work/2; echo c >/other/1")
        for _ in range(100):
            held = self.automation("runs")["items"]
            if any(r["handler"]=="other" and r["status"]=="succeeded" for r in held):
                break
            time.sleep(.02)
        self.assertEqual(sorted((r["handler"],r["status"]) for r in held),
                         [("other","succeeded"), ("work","calling"), ("work","pending")])
        resume.set()
        self.assertEqual([r["status"] for r in self.wait_runs(3)], ["succeeded"]*3)

    def test_subscription_any_overlap(self):
        _, ready, resume = self.model_fixture()
        self.install('''from ting import custodian, subscribe
@subscribe("/work/**", concurrency="any")
@subscribe("/work/*", concurrency="any")
def work(e):
    if e.targets[0].path == "/work/1":
        custodian(prompt="prompts/editor.md", role="review", mission="Check")
''', allow=["resource.write"])
        self.shell("mkdir /work; echo first >/work/1")
        self.assertTrue(ready.wait(5))
        self.shell("echo second >/work/2")
        rows = self.wait_runs(2, "succeeded")
        self.assertEqual([r["status"] for r in rows], ["succeeded", "calling"])
        resume.set()
        self.assertEqual([r["status"] for r in self.wait_runs(2)], ["succeeded"] * 2)

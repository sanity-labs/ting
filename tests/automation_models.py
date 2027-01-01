"""Exercise the complete script -> model -> Bashkit -> report path locally."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import json
import threading
import time

DIR = "/.config/scripts/automations"

ROLES = """version = 1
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
    return {"id": f"tool-{index}", "type": "function", "function": {
        "name": "exec", "arguments": json.dumps({"script": f"echo edit-{index} >> /article"})}}

class AutomationModels:
    def model_fixture(self, batches=1, width=1):
        self.automation_setup()
        requests = []
        ready = threading.Event()
        resume = threading.Event()
        class Server(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                requests.append((self.path, data))
                if self.path == "/systemone":
                    response = {"model":"check", "answers":{"exception":{"type":"noul","noul":.875}}}
                else:
                    n = sum(p == "/chat/completions" for p,_ in requests) - 1
                    if n == 1:
                        ready.set()
                        resume.wait(timeout=30)
                    msg = {"role":"assistant","content":"Completed article"}
                    reason = "stop"
                    if n < batches:
                        reason = "tool_calls"
                        msg = {"role":"assistant","content":None,"tool_calls":[tool_request(n*width+i) for i in range(width)]}
                    response = {"id": f"reply-{n}", "object":"chat.completion","created":100,"model":"writer",
                        "choices":[{"index":0,"finish_reason":reason,"message":msg}],
                        "usage":{"prompt_tokens":30,"completion_tokens":25,"total_tokens":55}}
                self.send_response(200)
                self.end_headers()
                try:
                    self.wfile.write(json.dumps(response).encode())
                except BrokenPipeError:
                    pass
        server = ThreadingHTTPServer(("127.0.0.1",0),Server)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.addCleanup(resume.set)
        threading.Thread(target=server.serve_forever,daemon=True).start()
        path = Path(self.tmp)/"providers.toml"
        path.write_text(f"""version = 1
[providers.fixture]
family="openai-compatible"
base_url="http://127.0.0.1:{server.server_port}"
anonymous=true
[providers.fixture.models.check]
protocol="systemone"
capabilities=["binary"]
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
        self.assertEqual(result["exit_code"],0,result)
        return requests,ready,resume

    def terminal(self,timeout=12):
        deadline=time.monotonic()+timeout
        while time.monotonic()<deadline:
            runs=self.automation("runs")["items"]
            if runs and runs[0]["status"] in ("failed","skipped","succeeded","interrupted"):
                return self.automation("show", name=runs[0]["id"])
            time.sleep(.05)
        self.fail(str(runs)[:1000])

    def test_durable_mission(self):
        requests, ready, resume = self.model_fixture()
        preview=self.automation("test",name="edit",at="2027-01-02T06:00:00Z",apply=False)
        self.assertEqual(preview.get("operation",{}).get("role"), "judge",preview)
        self.assertEqual(requests,[])
        self.assertNotEqual(self.shell("cat /started")["exit_code"],0)
        self.call("automation","enable","edit","--revision",str(preview["revision"]),actor="a")
        self.shell("echo notice >/notice")
        if not ready.wait(timeout=8):
            self.fail(str(self.terminal())[:1400])
        self.assertEqual(self.shell("cat /started")["stdout"],"yes")
        self.assertEqual(self.shell("cat /article")["stdout"],"edit-0\n")
        resume.set()
        run=self.terminal()
        self.assertEqual(run["status"],"succeeded",str(run)[:2000])
        self.assertEqual(self.shell("cat /report")["stdout"],"Completed article")
        self.assertEqual([p for p,_ in requests],["/systemone","/chat/completions","/chat/completions"])
        self.assertEqual(requests[0][1]["questions"]["exception"]["type"],"noul")
        self.assertEqual([v["kind"] for v in run["operations"]["items"]],["request","result","request","model","tool","result"])
        self.assertNotIn("_rig",str(run))
        self.assertTrue(run["identity"].startswith("iam-"))
        self.restart_automation()
        self.assertEqual(self.shell("cat /article")["stdout"],"edit-0\n")
        self.shell(f"echo changed >{DIR}/prompts/editor.md")
        self.assertFalse(self.automation("show", name="edit")["enabled"])

    def test_mission_interrupted_inference(self):
        requests, ready, resume = self.model_fixture()
        self.call("automation","enable","edit",actor="a")
        self.shell("echo notice >/notice")
        self.assertTrue(ready.wait(timeout=8))
        self.restart_automation(crash=True)
        resume.set()
        run=self.terminal()
        self.assertEqual(run["status"],"failed",run)
        self.assertIn("unknown",run["details"]["error"])
        self.assertEqual(len(requests),3)
        self.assertEqual(self.shell("cat /article")["stdout"],"edit-0\n")
        self.assertNotEqual(self.shell("cat /report")["exit_code"],0)

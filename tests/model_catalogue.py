"""Exercise ting models against four disposable providers, never live keys."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import threading


class ModelCatalogueTests:
    def test_model_catalogue(self):
        self.call("join", self.ting_id, actor="a")
        models = lambda *args, **kw: self.call("models", *args, actor="a", **kw)
        self.assertEqual(models()["items"], [])
        requests = []
        failure = False

        class Listings(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                requests.append((self.path, self.headers.get("Authorization"),
                                 self.headers.get("x-api-key")))
                code = 200
                if failure:
                    code, data = 403, {"error": "provider sent back secret123"}
                elif self.path == "/anthropic/models?limit=100":
                    data = {"data": [{"id": "a"}], "last_id": "a", "has_more": True}
                elif self.path == "/anthropic/models?limit=100&after_id=a":
                    data = {"data": [{"id": "b", "max_input_tokens": 24000}]}
                elif self.path == "/openrouter/models?output_modalities=decisions":
                    data = {"data": [{"id": "vendor/judge"}]}
                elif self.path == "/openrouter/models":
                    data = {"data": [{"id": "vendor/model:variant",
                                      "supported_parameters": ["tools"]}]}
                elif self.path == "/openai/models":
                    data = {"data": [{"id": "chat"}, {"id": "new"}]}
                else:
                    code, data = 404, {}
                self.send_response(code)
                self.end_headers()
                self.wfile.write(json.dumps(data).encode())

        server = ThreadingHTTPServer(("127.0.0.1", 0), Listings)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        url = f"http://127.0.0.1:{server.server_port}"
        path = Path(self.tmp) / "host.toml"
        config = "version = 1\n"
        for name in ["openai", "openrouter", "anthropic", "openai-compatible"]:
            config += f"""
[providers.{name}]
family = "{name}"
base_url = "{url}/{name}"
credential_env = "SAMPLE_KEY"
expose_discovered = {str(name != "openai").lower()}
"""
        path.write_text(config + """
[providers.openai.models.chat]
protocol = "openai-responses"
capabilities = ["tools"]
context_length = 1048576
compact_after_tokens = 750000
chat_timeout_seconds = 2700
[providers.openai-compatible.models.basic]
protocol = "openai-chat"
capabilities = ["tools"]
context_length = 524288
[providers.unavailable]
family = "openai"
credential_env = "MISSING"
[providers.unavailable.models.understudy]
protocol = "systemone"
capabilities = ["choice"]
[providers.hidden]
family = "anthropic"
anonymous = true
tings = []
""")
        self.env.update(TING_MODELS_FILE=str(path), SAMPLE_KEY="secret123")
        self.restart_automation()
        providers = models("providers")
        self.assertEqual(len(providers["items"]), 5)
        self.assertNotIn("hidden", str(providers))
        self.assertNotIn(url, str(providers))
        self.assertNotIn("secret123", str(providers))
        models("--provider", "hidden", "--refresh", error="inaccessible")
        self.assertEqual(len(models("--supports", "tools")["items"]), 2)
        token = self.restrict(identity="codex:a", tings=[self.ting_id], actions=["resource.read"])
        resource = f"tings/{self.ting_id}/models"
        self.http("GET", resource, token=token, identity="codex:a")
        self.http("POST", resource + "/refresh?provider=openai", {}, token=token,
                  identity="codex:a", code=403)
        self.assertEqual(requests, [])
        for name in ["openai", "openrouter", "anthropic"]:
            models("--refresh", "--provider", name)
        self.assertEqual(len(requests), 5)
        self.assertEqual(requests[0], ("/openai/models", "Bearer secret123", None))
        self.assertEqual(requests[-1][1:], (None, "secret123"))
        self.assertEqual(len(models("--provider", "openai")["items"]), 1)
        page = models("--provider", "anthropic", "--limit", "1")
        self.assertEqual(page["items"][0]["model"], "a")
        second = models("--provider", "anthropic", "--cursor", page["next"])
        self.assertEqual(second["items"][0]["context_length"], 24000)
        chat = models("show", "openrouter", "vendor/model:variant")
        self.assertEqual(chat["availability"], "discovered")
        self.assertTrue(chat["reported"]["tools"])
        self.assertNotIn("compact_after_tokens", chat)
        self.assertNotIn("chat_timeout_seconds", chat)
        self.assertIn("2700 seconds per request",
                      self.text("models", "show", "openai", "chat", actor="a").stdout)
        self.assertEqual(models("show", "openai", "chat")["chat_timeout_seconds"], 2700)
        self.assertEqual(models("show", "openai-compatible", "basic")["chat_timeout_seconds"], 1800)
        self.assertEqual(models("show", "openai", "chat")["compact_after_tokens"], 750000)
        self.assertEqual(models("show", "openai-compatible", "basic")["compact_after_tokens"], 507904)
        self.assertEqual(len(models("--supports", "decision")["items"]), 2)

        roles = """version = 1
[roles.review]
description = "Test"
routes = [
 { provider = "unavailable", model = "understudy" },
 { provider = "openai", model = "chat" },
 { provider = "openai-compatible", model = "basic" },
]"""
        save = "mkdir -p /.config; cat >/.config/models.toml <<'END'\n{}\nEND"
        staged = self.shell(save.format(roles) + "\nting --json models explain review --supports tools")
        self.assertEqual(json.loads(staged["stdout"])["routes"][1]["status"], "selected")
        self.assertIsNone(json.loads(staged["stdout"])["revision"])
        for args in [("providers",), ("--supports", "tools"), ("show", "openai", "chat"),
                     ("roles",), ("explain", "review", "--supports", "tools")]:
            shell = self.shell("ting --json models " + " ".join(args), read_only=True)
            self.assertEqual(json.loads(shell["stdout"]), models(*args))
        preview = models("explain", "review", "--supports", "tools")
        self.assertEqual([r["status"] for r in preview["routes"]],
                         ["unavailable", "selected", "fallback"])
        self.assertEqual(models("show", "openai", "chat")["roles"], ["review"])
        self.shell("echo broken >/broken; " + save.format(roles.replace("chat", "new")), 422)
        self.assertNotEqual(self.shell("cat /broken")["exit_code"], 0)
        self.assertEqual(models("roles")["revision"], preview["revision"])
        self.assertEqual(len(requests), 5)
        models("--provider", "openai-compatible", "--refresh", error="does not support listing")
        self.assertEqual(models("show", "openai-compatible", "basic")["availability"], "configured")
        failure = True
        error = models("--provider", "openrouter", "--refresh", error="denied listing")
        self.assertNotIn("secret123", error)
        cached = models("show", "openrouter", "vendor/model:variant")
        self.assertTrue(cached["stale"])
        self.assertNotIn("secret123", str(cached))

    def test_embedded_model_setup(self):
        from e2e import local, ROOT
        import re

        def examples(text):
            return re.findall(r"```toml\n(.*?)```", text, re.S)

        self.automation_setup()
        readme = (ROOT / "README.md").read_text().split("## Configure models for automations")[1].split("## Browse and build live views")[0]
        host, roles = examples(readme)
        self.assertEqual(examples(local("tingd", "skill", "providers")), [host])
        self.assertTrue(roles.startswith(examples(local("ting", "skill", "models"))[0]))
        self.assertIn("tingd skill providers", local("tingd", "skill"))
        self.assertIn("tingd skill providers", local("tingd", "--help"))
        config = Path(self.tmp) / "providers.toml"
        config.write_text(host.replace("t-12345", self.ting_id))
        self.env.update(TING_MODELS_FILE=str(config), GATEWAY_BASE_URL="http://127.0.0.1:1/v1",
                        GATEWAY_API_KEY="test-only")
        self.restart_automation()
        self.call("cp", "-p", "-", ":/.config/models.toml", data=roles, actor="a")
        for role, caps in [("answer", "tools"), ("review", "tools"), ("flash", "tools"), ("decision", "binary,choice")]:
            preview = self.call("models", "explain", role, "--supports", caps, actor="a")
            self.assertEqual(preview["routes"][0]["status"], "selected")
        for topic in ["automation", "automation-events", "schedules", "monty-workflow",
                      "decisions", "custodians"]:
            example = re.search(r"```python\n(.*?)```", local("ting", "skill", topic), re.S)[1]
            self.call("cp", "-p", "-", ":/.config/scripts/automations/demo.py",
                      data=example, actor="a")
            self.assertFalse(self.automation("show", name="demo")["enabled"])

"""Automation scenarios for the disposable tingd fixture in e2e.py."""

from contextlib import closing
import json
import os
import sqlite3
import subprocess
import time
from pathlib import Path

DIR = "/.config/scripts/automations"


class AutomationTests:
    @staticmethod
    def schema18(db):
        # Build the old constraints too. Dropping only the new columns would
        # leave the group-aware uniqueness constraint on the run ledger.
        db.executescript("""
            PRAGMA foreign_keys=OFF;
            DROP TRIGGER hold_interrupted;
            DROP TRIGGER release_file_hold;
            DROP TRIGGER release_post_hold;
            DROP TABLE upgrade_review;
            DROP TABLE holds;
            DROP TABLE members;
            DROP VIEW current_message_flags;
            DROP TABLE message_flags;
            DROP TABLE policies;
            DROP INDEX batch_order;
            DROP INDEX post_order;
            DROP INDEX flag_position;
            DROP INDEX group_failure;
            ALTER TABLE processor_work DROP COLUMN group_key;
            ALTER TABLE processor_work DROP COLUMN bytes;
            ALTER TABLE processor_work DROP COLUMN since;
            ALTER TABLE processor_work DROP COLUMN change_seq;
            ALTER TABLE processor_work DROP COLUMN cause;
            ALTER TABLE processor_work DROP COLUMN flush;
            ALTER TABLE processor_work DROP COLUMN retry_of;
            CREATE TABLE old_runs(
              id TEXT PRIMARY KEY, source INTEGER NOT NULL REFERENCES events(seq), definition INTEGER NOT NULL,
              resource TEXT NOT NULL, revision INTEGER NOT NULL, handler TEXT NOT NULL, epoch INTEGER NOT NULL,
              root INTEGER NOT NULL, depth INTEGER NOT NULL, status TEXT NOT NULL, attempt INTEGER NOT NULL DEFAULT 0,
              started INTEGER, ended INTEGER, outcome TEXT, snapshot INTEGER, UNIQUE(source,resource,revision,handler)
            ) STRICT;
            INSERT INTO old_runs SELECT id,source,definition,resource,revision,handler,epoch,root,depth,status,
              attempt,started,ended,outcome,snapshot FROM runs;
            DROP TABLE runs;
            ALTER TABLE old_runs RENAME TO runs;
            CREATE INDEX active_operations ON runs(status,resource) WHERE status IN ('waiting','calling','ready');
            PRAGMA user_version=18;
        """)

    def automation_setup(self):
        self.call("join", self.ting_id, actor="a")
        self.shell(f"mkdir -p {DIR}")

    def shell(self, script, code=200, **kw):
        return self.http(
            "POST",
            f"tings/{self.ting_id}/exec",
            {"script": script, **kw},
            identity="codex:a",
            code=code,
        )

    def automation(self, op, code=200, token=None, **kw):
        return self.http(
            "POST",
            f"tings/{self.ting_id}/automation",
            {"op": op, **kw},
            identity="codex:a",
            code=code,
            token=token,
        )

    def install(self, source, name="check", allow=()):
        result = self.shell(f"cat >{DIR}/{name}.py <<'END'\n{source}\nEND")
        self.assertEqual(result["exit_code"], 0, result)
        return self.automation("enable", name=name, allow=list(allow))

    def wait_runs(self, count, state=None, timeout=8):
        until = time.monotonic() + timeout
        while time.monotonic() < until:
            rows = self.automation("runs")["items"]
            if len(rows) >= count and (
                rows[0]["status"] == state
                if state
                else all(r["status"] not in ("running", "pending", "waiting", "calling", "ready") for r in rows)
            ):
                return rows
            time.sleep(0.01)
        self.fail(rows[:4])

    def restart_automation(self, crash=False):
        self.server.kill() if crash else self.server.terminate()
        self.server.wait(timeout=4)
        self.start_server()

    def test_script_commands(self):
        self.automation_setup()
        result = self.shell("""mkdir -p /.config/scripts/bin /work
cat >/.config/scripts/bin/m <<'END'
#!/usr/bin/env monty
\"\"\"First.

More help.
\"\"\"
from pathlib import Path
print(argv[0], argv[1], Path('local').read_text().strip())
END
cat >/.config/scripts/bin/w <<'END'
#!/bin/sh
# Call Monty.
echo here >local
m "$1"
END
echo false >/.config/scripts/bin/echo
cd /work && w 'a b'""")
        self.assertEqual(result["stdout"], "/.config/scripts/bin/m a b here\n", result)
        docs = self.call("scripts", actor="a")["items"]
        self.assertEqual([r["summary"] for r in docs], ["", "First.", "Call Monty."])
        self.assertIn("More help", self.call("scripts", "m", actor="a")["description"])
        self.assertNotIn(".config", self.shell("ls /")["stdout"])
        self.assertNotEqual(self.shell("w ignored", read_only=True)["exit_code"], 0)
        self.assertNotEqual(
            self.shell("mv /.config/scripts/bin/m /m; m hello")["exit_code"], 0
        )
        self.assertEqual(self.shell("cd /work; m hello")["exit_code"], 0)
        for cmd in ("sh", "bash", "source", "."):
            self.assertNotEqual(
                self.shell(f"{cmd} /.config/scripts/bin/w")["exit_code"], 0
            )

    def test_automation_static_validation_and_structure(self):
        self.automation_setup()
        self.shell("""mkdir /.config/structure
echo 'note: {}' >/.config/structure/root.yaml
mkdir -p /.config/other
echo hello >/.config/other/unrelated""")
        source = '''"""First paragraph.

Extra detail."""
from ting import subscribe
@subscribe("/note", events=["resource", "workflow.completed"])
def check(event):
    """Record change."""
    print(event.type)'''
        original = self.install(source)
        self.assertEqual(original["subscriptions"][0]["because"], "Record change.")
        self.assertEqual(
            self.call("automation", "list", actor="a")["items"][0]["summary"],
            "First paragraph.",
        )
        self.assertEqual(self.automation("runs")["items"], [])
        for bad in [
            "@subscribe(prefix)",
            '@subscribe("/note", events=types)',
            '@unknown("/note")',
        ]:
            v = self.shell(
                f"echo x >/note; cat >{DIR}/check.py <<'END'\n{bad}\ndef f(e): pass\nEND",
                422,
            )
            self.assertIn("check.py:1", v["message"])
        self.assertNotEqual(self.shell("cat /note")["exit_code"], 0)
        self.shell("mv /.config/other/unrelated /forbidden", 422)
        self.shell("echo ok >/.config/other/another")
        self.restart_automation()
        self.assertEqual(self.automation("show", name="check"), original)
        self.assertTrue(self.automation("explain", target="/note")["items"])
        self.shell("echo hi >/note")
        self.assertEqual(self.wait_runs(1)[0]["status"], "succeeded")
        self.shell(f"echo '# changed' >>{DIR}/check.py")
        self.assertFalse(self.automation("show", name="check")["enabled"])
        self.automation("enable", name="check", revision=original["revision"], code=409)
        self.shell(f"rm {DIR}/check.py")
        self.assertEqual(self.automation("list")["items"], [])

    def test_automation_subscription_overlap(self):
        self.automation_setup()
        self.shell("mkdir /x /y; echo hi >/x/note")
        rid = self.call("meta", "/x/note", actor="a")["id"]
        self.install(f'''@subscribe("/**", events="resource")
@subscribe("{rid}", events=["resource.moved"], because="follow")
def on_move(e):
    print(len(e.matches))
@subscribe("/.config/explicit")
def config(e):
    print(e.type)''')
        self.call("join", self.ting_id, actor="b")

        def subscribe(filters):
            return self.call("feed", "subscribe", "/**", "--events", filters, actor="b")

        a = subscribe("resource.moved,workflow.completed")
        self.assertEqual(
            a["id"], subscribe("workflow.completed,resource.moved,resource.moved")["id"]
        )
        b = subscribe("message")
        self.assertNotEqual(a["id"], b["id"])
        self.assertEqual(
            len(
                self.call("feed", "subscriptions", "--matching", "/x/note", actor="b")[
                    "items"
                ]
            ),
            2,
        )
        self.shell(
            "echo y >/.config/ignored; echo z >/.config/explicit; mv /x/note /y/note"
        )
        self.send("/y/note")
        self.assertEqual(
            self.call("meta", "/y/note", actor="a")["automations"], ["check"]
        )
        rows = self.wait_runs(2)
        self.assertEqual(sorted(r["handler"] for r in rows), ["config", "on_move"])
        run = next(r for r in rows if r["handler"] == "on_move")
        data = self.automation("show", name=run["id"])["details"]["input"]
        self.assertEqual({m["path"] for m in data["matches"]}, {"/x/note", "/y/note"})
        self.assertTrue(all(len(m["subscriptions"]) == 2 for m in data["matches"]))
        received = self.call("feed", "poll", "--wait", "0", actor="b")["events"]
        self.assertEqual([e["type"] for e in received], ["resource.moved", "message"])
        self.shell("mv /y/note /.config/note")
        data = self.automation("show", name=self.wait_runs(3)[0]["id"])["details"][
            "input"
        ]
        self.assertEqual(
            sorted(len(m["subscriptions"]) for m in data["matches"]), [1, 2]
        )

    def test_automation_four_approvals(self):
        self.automation_setup()
        design = Path(__file__).resolve().parents[1] / "design/automations.md"
        example = design.read_text().split("```python")[2].split("```")[0].strip()
        folder = "/projects/acme"
        docs = [
            f"{folder}/{name}.md"
            for name in ("ux", "design", "security", "tone-of-voice")
        ]
        self.shell(
            "mkdir -p " + folder + "; " + "; ".join("echo v1 >" + p for p in docs)
        )
        self.install(example, "implementation", ["resource.write"])
        for p in docs[:3]:
            flag = self.call("flag", p, actor="a")
            self.assertEqual(
                flag["flags"]["approved"]["revision"], flag["content_revision"]
            )
        self.wait_runs(3)
        self.assertIn(
            "waiting for tone-of-voice",
            self.automation("explain", target=docs[-1])["items"][0]["last_output"],
        )
        self.call("flag", docs[-1], actor="a")
        rows = self.wait_runs(4)
        tasks = self.call("workflow", "list", actor="a")["items"]
        self.assertEqual(len(tasks), 1)
        self.assertEqual(tasks[0]["path"], folder)
        self.assertEqual(
            self.automation("trace", id=rows[0]["event"])["items"][0]["effect_type"],
            "workflow.started",
        )
        self.call(
            "workflow", "update", tasks[0]["id"], "--state", "completed", actor="a"
        )
        self.assertEqual(
            self.automation(
                "replay",
                **{"from": rows[0]["seq"], "to": rows[0]["seq"], "apply": True},
            )["submitted"],
            0,
        )
        self.assertEqual(self.automation("reconcile", apply=True)["submitted"], 4)
        self.wait_runs(8)
        self.assertFalse(self.call("workflow", "list", actor="a")["items"])
        self.shell("mv /projects/acme/ux.md /projects/acme/old")
        self.assertIn(
            "approved", self.call("meta", folder + "/old", actor="a")["flags"]
        )
        self.shell("echo v2 >/projects/acme/old")
        self.assertEqual(self.call("meta", folder + "/old", actor="a")["flags"]["approved"]["status"], "superseded")

    def test_automation_pause_restart_and_replay(self):
        self.automation_setup()
        self.install(
            """from pathlib import Path
@subscribe("/src")
def copy(e):
    Path("/dest").write_text(Path("/src").read_text())""",
            allow=["resource.write"],
        )
        self.automation("stop", because="Import")
        self.shell("echo first >/src")
        self.restart_automation()
        self.assertEqual(self.automation("status")["reason"], "Import")
        self.automation("start")
        row = self.wait_runs(1)[0]
        self.assertEqual(row["status"], "skipped")
        args = {"from": row["seq"], "to": row["seq"]}
        self.assertEqual(self.automation("replay", **args)["eligible"], 1)
        self.assertNotEqual(self.shell("cat /dest")["exit_code"], 0)
        self.automation("replay", apply=True, **args)
        self.wait_runs(1, "succeeded")
        self.assertEqual(self.shell("cat /dest")["stdout"], "first\n")
        self.assertEqual(self.automation("replay", apply=True, **args)["submitted"], 0)
        self.automation("disable", name="check")
        self.automation("stop")
        self.automation("start")
        self.restart_automation()
        self.assertFalse(self.automation("show", name="check")["enabled"])

    def messages(self):
        with sqlite3.connect(
            Path(self.tmp) / "tings" / (self.ting_id + ".sqlite")
        ) as db:
            n = db.execute("SELECT count(*) FROM events WHERE type='message'").fetchone()[0]
        db.close()
        return n

    def test_automation_test_command(self):
        self.automation_setup()
        self.shell("echo 0 >/log; echo 0 >/trigger")
        self.call("join", self.ting_id, actor="b")
        self.call("feed", "subscribe", "/log", actor="b")
        source = """@subscribe("/trigger", events="resource")
def ping(e):
    print("saw", e.type)
    print(repr(e))
    send("/log", "handled")"""
        self.install(source, allow=["message.send"])
        self.shell("echo 1 >/trigger")
        row = self.wait_runs(1, "succeeded")[0]
        self.assertEqual(self.messages(), 1)
        # A dry run reports the staged send and commits nothing.
        dry = self.automation("test", name="check", event=str(row["seq"]))
        self.assertFalse(dry["committed"])
        self.assertIn("saw", dry["stdout"])
        self.assertIn("targets", dry["stdout"])
        self.assertEqual([e["kind"] for e in dry["effects"]], ["send"])
        self.assertEqual(dry["effects"][0]["tldr"], "handled")
        self.assertEqual(self.messages(), 1)
        self.assertEqual(len(self.automation("runs")["items"]), 1)
        # An event ID works too, and an event the handler does not watch warns.
        warn = self.automation("test", name="check", event="1")
        self.assertTrue(warn["warnings"])
        self.assertEqual(self.messages(), 1)
        # The same revision already handled this event, so --apply is refused.
        self.automation("test", name="check", event=str(row["seq"]), apply=True, code=409)
        # Fix the handler: a new revision can be applied to the old event.
        self.install(source.replace('"handled"', '"fixed"'), allow=["message.send"])
        done = self.automation("test", name="check", event=str(row["seq"]), apply=True)
        self.assertTrue(done["committed"])
        self.assertEqual(done["trigger"], "test")
        self.assertEqual(self.messages(), 2)
        self.assertEqual(self.automation("show", name=done["run"])["status"], "succeeded")
        text = self.text_call("messages", "--in", self.ting_id, "--limit", "5", actor="a")
        self.assertIn(f"check ({row['identity']})", text.stdout)
        self.automation("test", name="check", event="evt-nonexistent0", code=422)
        self.automation("test", name="missing", event="1", code=422)

    def test_automation_control_prints_text_by_default(self):
        self.automation_setup()
        self.shell(f"cat >{DIR}/check.py <<'END'\n@subscribe('/x')\ndef f(e): pass\nEND")
        run = lambda *a: self.text_call("automation", *a, actor="a")
        on = run("enable", "check", "--allow", "resource.write")
        self.assertEqual(on.returncode, 0, on.stderr)
        self.assertTrue(on.stdout.startswith("Enabled check at revision"), on.stdout)
        self.assertIn("allows resource.write", on.stdout)
        off = run("disable", "check")
        self.assertTrue(off.stdout.startswith("Disabled check"), off.stdout)
        for op in ("stop", "start"):
            out = run(op)
            self.assertFalse(out.stdout.startswith("{"), out.stdout)
        self.assertTrue(self.text_call("--json", "automation", "status", actor="a").stdout.startswith("{"))

    def test_automation_handlers_read_content_fields_and_workflows(self):
        self.automation_setup()
        self.shell("echo hello >/doc; echo 0 >/trigger")
        self.call("meta", "/doc", "--set", "title=Spec", actor="a")
        b = self.call("join", self.ting_id, actor="b")["actor_id"]
        task = self.call("workflow", "start", "/doc", "--assign", b,
                         "--description", "Write it", actor="a")["id"]
        self.install(
            f"""from ting import resource, workflow
@subscribe("/trigger", events="resource")
def check(e):
    print("content=" + open("/doc").read().strip())
    print("title=" + resource("/doc").fields.title)
    w = workflow.get("{task}")
    print("wf=" + w.state + "/" + w.assignee + "/" + w.description + "/" + w.path)
    print("missing=" + str(workflow.get("wf-none0000")))"""
        )
        self.shell("echo 1 >/trigger")
        row = self.wait_runs(1)[0]
        self.assertEqual(row["status"], "succeeded", row)
        out = self.automation("test", name="check", event=str(row["seq"]))
        self.assertIn("content=hello", out["stdout"])
        self.assertIn("title=Spec", out["stdout"])
        self.assertIn(f"/{b}/Write it//doc", out["stdout"])
        self.assertIn("missing=None", out["stdout"])

    def test_failed_automation_test_is_unsuccessful_for_scripts(self):
        self.automation_setup()
        self.shell("echo 0 >/trigger")
        self.install(
            """@subscribe("/trigger", events="resource")
def check(e):
    if open("/trigger").read().strip() == "2":
        raise ValueError("boom")
    print("fine")"""
        )
        self.shell("echo 1 >/trigger")
        row = self.wait_runs(1)[0]
        ok = self.text_call("automation", "test", "check", "--event", str(row["seq"]),
                            "--in", self.ting_id, actor="a")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertIn("Add --apply", ok.stdout)
        self.shell("echo 2 >/trigger")
        bad = self.text_call("automation", "test", "check", "--event", str(row["seq"]),
                             "--in", self.ting_id, actor="a")
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("boom", bad.stdout)
        self.assertNotIn("Add --apply", bad.stdout)
        js = self.text_call("--json", "automation", "test", "check", "--event", str(row["seq"]),
                            "--in", self.ting_id, actor="a")
        self.assertNotEqual(js.returncode, 0)
        self.assertTrue(json.loads(js.stdout)["error"])

    def test_automation_fires_on_own_event_but_feed_does_not_echo(self):
        self.automation_setup()
        self.shell("echo 0 >/trigger; echo 0 >/log")
        self.call("feed", "subscribe", "/trigger", actor="a")
        self.call("feed", "subscribe", "/log", actor="a")
        self.install(
            """@subscribe("/trigger", events="resource")
def ping(e):
    send("/log", "automation saw it")""",
            allow=["message.send"],
        )
        self.shell("echo 1 >/trigger")  # a's own event
        row = self.wait_runs(1)[0]
        self.assertEqual(row["status"], "succeeded", self.automation("show", name=row["id"]))
        events = self.call("feed", "poll", "--wait", "0", actor="a")["events"]
        # a never hears its own write, but hears the automation's message.
        self.assertEqual([e["tldr"] for e in events], ["automation saw it"])
        self.assertTrue(events[0]["sender"] == self.automation("show",name="check")["iam"])

    def test_automation_named_iam_and_direct_reply(self):
        self.automation_setup()
        script = """# ting: name = Knowledge keeper
from ting import reply, subscribe
@subscribe("me", events="message")
def answer(event):
    reply(event.reference, "Received " + event.tldr)"""
        actor = self.install(script, allow=["message.send"])
        self.assertEqual(actor["identity"], f"automation:{self.ting_id}:check")
        self.assertEqual(actor["display_name"], "Knowledge keeper")
        self.assertTrue(actor["iam"].startswith("iam-"))
        self.send(actor["iam"], "question")
        row = self.wait_runs(1)[0]
        self.assertEqual(row["status"], "succeeded", self.automation("show", name=row["id"]))
        event = self.call("feed", "poll", "--wait", "0", actor="a")["events"][0]
        self.assertEqual(event["sender"], actor["iam"])
        self.assertEqual(event["tldr"], "Received question")
        self.assertEqual(event["cause"]["run"], row["id"])
        self.shell(f"mv {DIR}/check.py {DIR}/renamed.py")
        self.restart_automation()
        new = self.automation("enable", name="renamed")
        self.assertEqual(new["iam"], actor["iam"])
        self.assertEqual(new["identity"], actor["identity"])
        self.shell(f"cp {DIR}/renamed.py {DIR}/check.py")
        self.automation("enable", name="check", code=409)

    def test_automation_excludes_self_and_protects_config(self):
        self.automation_setup()
        self.shell("echo topic >/topic")
        self.install("""@subscribe("/topic", events="message", exclude_self=True)
def react(event):
    send("/topic", "reply")""", allow=["message.send"])
        self.send("/topic", "question")
        self.assertEqual(self.wait_runs(1)[0]["status"], "succeeded")
        time.sleep(.1)
        self.assertEqual(len(self.automation("runs")["items"]), 1)
        self.install("""from pathlib import Path
@subscribe("/src")
def check(event):
    Path("/.config/dirty").write_text("bad")""", allow=["resource.write"])
        self.shell("echo text >/src")
        self.assertEqual(self.wait_runs(2)[0]["status"], "failed")
        self.assertNotEqual(self.shell("cat /.config/dirty")["exit_code"], 0)

    def test_automation_loop_stop_and_agent_alert(self):
        self.automation_setup()
        self.call("join", self.ting_id, actor="b")
        self.call("feed", "subscribe", DIR, "--events", "automation.stopped", actor="b")
        for a, b in (("one", "two"), ("two", "one")):
            self.install(
                f"""from pathlib import Path
@subscribe("/{a}")
def loop(event):
    Path("/{b}").write_text(event.id)""",
                a,
                ["resource.write"],
            )
        self.shell("echo start >/one")
        self.wait_runs(13)
        state = self.automation("status")
        self.assertEqual(state["state"], "stopped")
        self.assertEqual(state["enabled"], 2)
        incident = state["incident"]
        self.assertEqual(incident["limit"], "causal depth")
        self.assertEqual(
            len(self.automation("trace", id=incident["root"])["items"]), 13
        )
        events = self.call("feed", "poll", "--wait", "0", actor="b")["events"]
        self.assertEqual([e["type"] for e in events], ["automation.stopped"])
        self.restart_automation()
        self.assertEqual(self.automation("status")["incident"], incident)
        self.automation("disable", name="one")
        self.automation("start")
        self.shell("echo again >/two")
        self.assertEqual(self.wait_runs(14)[0]["status"], "succeeded")

    def test_automation_loop_isolation(self):
        self.automation_setup()
        original = self.ting_id
        self.install('@subscribe("/tick")\ndef check(e): print("healthy")')
        self.ting_id = self.call("create", "--title", "Loop")["id"]
        self.automation_setup()
        self.install(
            """from pathlib import Path
@subscribe("/tick")
def check(e):
    Path("/tick").write_text(e.id)""",
            allow=["resource.write"],
        )
        self.shell("echo start >/tick")
        self.wait_runs(13)
        self.assertEqual(self.automation("status")["state"], "stopped")
        self.ting_id = original
        self.shell("echo start >/tick")
        self.assertEqual(self.wait_runs(1)[0]["status"], "succeeded")
        self.assertEqual(self.automation("status")["state"], "running")

    def test_automation_signaling_and_receipts(self):
        self.automation_setup()
        self.shell("mkdir /project; echo test >/project/design")
        self.send("/project", "Review requested")
        self.install(
            """from ting import resource, signal, subscribe
@subscribe("/project/design",events="resource")
def notify(e):
    p = resource("/project")
    signal(p, "reviews", resource("/project/design").approved, "Ready")""",
            allow=["message.send"],
        )
        self.call("flag", "/project/design", actor="a")
        self.wait_runs(1)
        self.call("meta", "/project/design", "--set", "title=Design", actor="a")
        self.wait_runs(2)
        self.restart_automation()
        self.call("flag", "/project/design", "--clear", actor="a")
        self.wait_runs(3)
        self.call("flag", "/project/design", actor="a")
        self.wait_runs(4)
        page = self.call("feed", "poll", "--wait", "0", actor="a")
        self.assertEqual([e["summary"] for e in page["events"]], ["Ready", "Ready"])
        self.assertTrue(
            all(e["sender"] == self.automation("show",name="check")["iam"] for e in page["events"])
        )

    def test_automation_logs_and_access(self):
        self.automation_setup()
        script = """from pathlib import Path
@subscribe("/trigger")
def update(e):
    Path("/effect").write_text("result")
    print("started")
    if Path("/trigger").read_text().strip() == "fail":
        raise ValueError("secret details")"""
        self.install(script, allow=["resource.write"])
        self.call("join", self.ting_id, actor="b")
        self.call(
            "feed",
            "subscribe",
            DIR + "/**",
            "--events",
            "automation.failed,automation.recovered",
            actor="b",
        )
        for i in range(2):
            self.shell(f"printf 'fail{' ' * i}' >/trigger")
            fail = self.wait_runs(i + 1)[0]
            self.assertEqual(fail["status"], "failed")
            run = self.automation("show", name=fail["id"])
            self.assertIn("secret details", run["details"]["stderr"])
            self.assertEqual(run["details"]["attempted"]["paths"], ["/effect"])
            self.assertNotEqual(self.shell("cat /effect")["exit_code"], 0)
        first = self.automation("logs", tail=2)
        self.assertEqual(len(first["items"]), 2)
        self.shell("echo ok >/trigger")
        row = self.wait_runs(3)[0]
        self.assertEqual(row["status"], "succeeded")
        events = self.call("feed", "poll", "--wait", "0", actor="b")["events"]
        self.assertEqual(
            [e["type"] for e in events], ["automation.failed", "automation.recovered"]
        )
        self.assertNotIn("secret details", str(events))
        next_page = self.automation("logs", after=first["next"], handler="update")
        self.assertEqual(
            [l["stream"] for l in next_page["items"]], ["start", "stdout", "finish"]
        )
        self.assertEqual(self.automation("logs", run=row["id"]), next_page)
        token = self.restrict(
            identity="codex:a", tings=[self.ting_id], actions=["resource.read"]
        )
        self.automation("logs", token=token, code=403)
        self.automation("enable", name="check", token=token, code=403)
        self.automation("stop", token=token, code=403)
        self.assertEqual(self.automation("status")["state"], "running")
        with sqlite3.connect(
            Path(self.tmp) / "tings" / (self.ting_id + ".sqlite")
        ) as db:
            db.execute("UPDATE details SET at=0")
            db.execute("UPDATE automation_log SET at=0")
        db.close()
        self.assertTrue(self.automation("show", name=row["id"])["expired"])
        self.automation("logs", after=1, code=422)
        self.assertEqual(
            self.automation("trace", id=row["id"])["items"][0]["effect_type"],
            "resource.created",
        )

    def test_automation_live_tail_and_revocation(self):
        from e2e import BIN, line, stop

        self.automation_setup()
        self.install('@subscribe("/x")\ndef test(e): print("line")')
        extra = self.call("token", "mint", "--label", "reader")
        viewer = subprocess.Popen(
            [BIN / "ting", "--json", "automation", "logs", "--follow"],
            env=dict(self.env, CODEX_THREAD_ID="a", TING_TOKEN=extra["token"]),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self.addCleanup(stop, viewer)
        self.shell("echo x >/x")
        records = [json.loads(line(viewer.stdout)) for _ in range(3)]
        self.assertEqual([l["stream"] for l in records], ["start", "stdout", "finish"])
        self.call("token", "revoke", extra["id"])
        self.assertNotEqual(viewer.wait(timeout=4), 0)
        self.assertIn("401", viewer.stderr.read().decode())

    def test_automation_identity_closure(self):
        self.automation_setup()
        self.install('@subscribe("/x")\ndef test(e): print("line")')
        self.call("join", self.ting_id, actor="b")
        self.call("iam", "close", actor="a")
        state = self.call("automation", "show", "check", actor="b")
        self.assertFalse(state["enabled"])
        self.assertIn("closed", state["reason"])

    def test_automation_stop_during_execution(self):
        self.automation_setup()
        self.install(SLOW, allow=["resource.write"])
        self.shell("echo x >/src")
        self.wait_runs(1, "running")
        self.automation("stop")
        self.automation("start")
        self.assertEqual(self.wait_runs(1)[0]["status"], "skipped")
        self.assertNotEqual(self.shell("cat /out")["exit_code"], 0)

    def test_automation_conflict_and_revocation(self):
        self.automation_setup()
        self.install(SLOW, allow=["resource.write"])
        self.shell("echo x >/src")
        self.wait_runs(1, "running")
        time.sleep(0.025)
        self.shell("echo y >/observed")
        row = self.wait_runs(1)[0]
        self.assertEqual(row["attempt"], 2)
        self.assertEqual(self.shell("cat /out")["stdout"], "present")
        grant = self.call("token", "mint", "--label", "enabler")
        self.automation(
            "enable", name="check", allow=["resource.write"], token=grant["token"]
        )
        self.shell("rm /observed; echo z >/src")
        self.wait_runs(2, "running")
        self.call("token", "revoke", grant["id"])
        self.assertEqual(self.wait_runs(2)[0]["status"], "failed")
        self.assertEqual(self.shell("cat /out")["stdout"], "present")

    def test_automation_crash_recovery(self):
        self.automation_setup()
        self.install(SLOW, allow=["resource.write"])
        self.shell("echo trigger >/src")
        row = self.wait_runs(1, "running")[0]
        self.restart_automation(crash=True)
        recovered = self.wait_runs(1)[0]
        self.assertEqual(
            (row["id"], recovered["attempt"], recovered["status"]),
            (recovered["id"], 2, "succeeded"),
        )
        self.restart_automation()
        self.assertEqual(self.wait_runs(1), [recovered])
        self.assertEqual(self.shell("cat /out")["stdout"], "absent")

    def test_automation_sigterm_drains_running_run(self):
        self.automation_setup()
        self.install(SLOW, allow=["resource.write"])
        self.shell("echo trigger >/src")
        row = self.wait_runs(1, "running")[0]
        self.restart_automation()
        done = self.wait_runs(1)[0]
        self.assertEqual((done["id"], done["attempt"], done["status"]), (row["id"], 1, "succeeded"))

    def test_automation_timeout_and_default_grants(self):
        self.automation_setup()
        self.install("""from pathlib import Path
@subscribe("/x")
def slow(e):
    Path("/effect").write_text("discard")
    while True:
        pass""")
        self.shell("echo a >/x")
        self.assertEqual(self.wait_runs(1)[0]["status"], "failed")
        self.automation("enable", name="check", allow=["resource.write"])
        self.shell("echo b >/x")
        row = self.wait_runs(2)[0]
        self.assertEqual(row["status"], "failed")
        self.assertIn(
            "timed out", self.automation("show", name=row["id"])["details"]["stderr"]
        )
        self.assertNotEqual(self.shell("cat /effect")["exit_code"], 0)
        self.assertEqual(self.automation("status")["state"], "running")

    def test_processor_flags_history_and_grants(self):
        self.automation_setup()
        self.shell("echo old >/file")
        first = self.call("flag", "/file", actor="a")["content_revision"]
        self.shell("echo changed >/file")
        self.assertIn("superseded", self.text("meta", "/file", actor="a").stdout)
        second = self.call("flag", "/file", actor="a")["content_revision"]
        self.call("restore", "/file", "--revision", str(first), actor="a")
        meta = self.call("meta", "/file", actor="a")
        self.assertEqual(meta["flags"]["approved"]["revision"], second)
        self.assertEqual(meta["flags"]["approved"]["status"], "superseded")
        self.call("flag", "/file", "--clear", actor="a")
        history = self.call("history", "/file", actor="a")["items"]
        self.assertEqual([f["cleared"] for f in history[1]["flag_history"]], [True,False])
        self.assertEqual(history[2]["flag_history"][0]["name"], "approved")
        self.assertIn("flagged approved", self.text("history", "/file", actor="a").stdout)
        self.shell(f"""cat >{DIR}/read.py <<'END'
@process("/file", flag="read")
def run(item):
    print(item.id)
END""")
        self.automation("enable", name="read", allow=["resource.read"], code=422)
        self.automation("enable", name="read", allow=["resource.write"])
        self.assertEqual(self.wait_runs(1)[0]["status"], "succeeded")
        row = self.automation("explain", target="/file")["items"][0]
        self.assertEqual(row["flag"], "read")
        self.assertIn("last_run", row)

    def test_processor_manual_ack_and_exclusion(self):
        self.automation_setup()
        self.shell("mkdir -p /files/archive; echo old > /files/archive/a.md; echo a >/files/b.md")
        self.call("archive", "/files/archive", actor="a")
        self.call("flag", "/files/b.md", "done", actor="a")
        self.install('''@process("/**/*.md", flag="done", concurrency="any")
def check(item):
    print(item.path)
''', allow=["resource.write"])
        self.shell("echo one >/.config/private.md; echo two >/files/c.md")
        self.assertEqual(self.wait_runs(1)[0]["input"]["path"], "/files/c.md")
        self.shell("echo edited >/files/b.md")
        rows = self.wait_runs(2)
        self.assertEqual(rows[0]["input"]["kind"], "changed")
        self.assertEqual([r["status"] for r in rows], ["succeeded"]*2)

    def test_processor_flags_and_order(self):
        self.automation_setup()
        self.shell("mkdir -p /mail/a; echo z > /mail/a/z.md; echo ignore > /mail/a/z.txt")
        self.shell("echo a > /mail/a/a.md")
        script = '''from ting import process, resource
@process("/mail/**/*.md", flag="processed:mail", order="lexical")
def integrate(item):
    text = resource.read(item.id, revision=item.content_revision)
    print(item.kind, item.path, text.strip())'''
        info = self.install(script, allow=["resource.write"])
        self.assertEqual(info["processors"][0]["order"], "lexical")
        runs = self.wait_runs(2)
        self.assertEqual([r["input"]["path"] for r in reversed(runs)],
                         ["/mail/a/a.md", "/mail/a/z.md"])
        self.assertEqual([r["status"] for r in runs], ["succeeded"] * 2)
        def meta(path):
            return self.call("meta", path, actor="a")
        path = "/mail/a/z.md"
        old = meta(path)
        self.assertEqual(old["flags"]["processed:mail"]["status"], "current")
        self.automation("stop")
        self.shell("echo b > /mail/a/z.md")
        self.shell("echo c > /mail/a/z.md")
        self.assertEqual(meta(path)["flags"]["processed:mail"]["status"], "superseded")
        self.automation("start")
        row = self.wait_runs(3)[0]
        self.assertEqual(row["input"]["kind"], "changed")
        self.assertEqual(row["input"]["previous_revision"], old["content_revision"])
        self.assertEqual(self.automation("show", name=row["id"])["details"]["stdout"],
                         "changed /mail/a/z.md c\n")
        self.shell("mv /mail/a/z.md /mail/a/y.md")
        path = "/mail/a/y.md"
        self.assertEqual(meta(path)["flags"]["processed:mail"]["status"], "current")
        self.call("flag", path, "processed:mail", "--clear", actor="a")
        self.assertTrue(self.wait_runs(4)[0]["input"]["new"])
        self.restart_automation()
        self.install(script.replace("lexical", "createdDate"), allow=["resource.write"])
        self.assertEqual(len(self.automation("runs")["items"]), 4)
        self.install(script.replace("lexical", "createdDate").replace("processed:mail", "v2"),
                     allow=["resource.write"])
        rows = self.wait_runs(6)
        self.assertEqual([r["input"]["path"] for r in reversed(rows[:2])],
                         ["/mail/a/y.md", "/mail/a/a.md"])
        self.assertEqual(len(rows), 6)

    def test_processor_failure_repair(self):
        self.automation_setup()
        self.shell("mkdir -p /mail/a /mail/b; echo a >/mail/a/1; echo a >/mail/a/2; echo b >/mail/b/1")
        script = '''from ting import process, resource
@process("/mail/**", flag="indexed", group_by="folder", on_failure="pause")
def check(item):
    if item.path == "/mail/a/1" and not resource("/repair"):
        raise ValueError("Needs attention")
'''
        self.install(script, allow=["resource.write"])
        rows = self.wait_runs(2)
        self.assertEqual({r["input"]["path"]: r["status"] for r in rows},
                         {"/mail/a/1": "failed", "/mail/b/1": "succeeded"})
        self.restart_automation()
        self.assertTrue(self.automation("show", name="check")["failed"])
        self.shell("echo fix >/repair")
        self.assertEqual(self.automation("reconcile", name="check")["eligible"], 1)
        self.assertEqual(self.automation("reconcile", name="check", apply=True)["submitted"], 1)
        rows = self.wait_runs(4)
        self.assertEqual([r["input"]["path"] for r in rows[:2]], ["/mail/a/2", "/mail/a/1"])
        self.assertFalse(self.automation("show", name="check")["failed"])

    def test_collection_cross_post_flags(self):
        self.automation_setup()
        self.shell("echo a >/a.ch; echo b >/b.ch; echo c >/c")
        self.call("join", self.ting_id, actor="b")
        self.call("feed", "subscribe", "/a.ch", actor="b")
        msg = self.call("send", "--to", "/a.ch", "--to", "/b.ch", "--tldr", "hello", actor="a")
        self.call("flag", "--in", self.ting_id, "/a.ch", "decision", "--message", msg["id"], actor="a")
        self.call("flag", self.ting_id + ":/b.ch", "fyi", "--message", msg["reference"], actor="a")
        self.call("flag", "/c", "fyi", "--message", msg["id"], actor="a", error="posted to")
        self.call("flag", self.ting_id + ":/a.ch", "bad", "--message", "t-00000." + msg["id"],
                  actor="a", error="Conflicting ting selectors")

        def flags(post):
            return {r["reference"].split(":")[1]: [f["name"] for f in r.get("flags", [])]
                    for r in post["resources"]}

        self.assertEqual(flags(self.call("read", msg["reference"], actor="a")),
                         {"/a.ch": ["decision"], "/b.ch": ["fyi"]})
        self.assertEqual(flags(self.call("read", msg["reference"], actor="b")),
                         {"/a.ch": ["decision"], "/b.ch": ["fyi"]})
        self.assertEqual(flags(self.call("messages", "--to", "/a.ch", actor="a")["items"][0]),
                         {"/a.ch": ["decision"], "/b.ch": []})
        self.shell("mv /b.ch /other; echo b >/b.ch")
        self.call("flag", "/b.ch", "wrong", "--message", msg["id"], actor="a", error="posted to")
        self.call("flag", "/other", "fyi", "--message", msg["id"], "--clear", actor="a")
        script = '''from ting import process, message
@process("/*.ch", source="messages", flag="done", batch=2, max_wait="1h")
def cover(batch):
    for post in batch.items:
        print(post.reference, post.path)
'''
        self.install(script, allow=["resource.write"])
        row = self.wait_runs(1)[0]
        self.assertEqual(row["status"], "succeeded", self.automation("show", name=row["id"]))
        self.assertEqual(row["input"]["reason"], "full")
        self.assertEqual(row["input"]["size"], 10)
        self.assertEqual({i["path"] for i in row["input"]["items"]}, {"/a.ch", "/b.ch"})
        self.assertEqual(flags(self.call("read", msg["reference"], actor="a")),
                         {"/a.ch": ["decision", "done"], "/b.ch": ["done"]})
        self.assertEqual(flags(self.call("read", msg["reference"], actor="b")),
                         {"/a.ch": ["decision", "done"], "/b.ch": ["done"]})
        self.install(script.replace("batch=2", 'group_by="resource", batch=2'), allow=["resource.write"])
        self.call("flag", "/a.ch", "done", "--message", msg["id"], "--clear", actor="a")
        key = self.call("meta", "/a.ch", actor="a")["id"]
        flush = self.call("automation", "flush", "check", "--group", key, actor="a")
        self.assertEqual(flush["queued"], 1)
        row = self.wait_runs(2)[0]
        self.assertEqual(row["input"]["reason"], "flush")
        self.assertEqual(row["input"]["count"], 1)
        self.assertEqual(row["group"], key)
        self.assertEqual(row["status"], "succeeded")

    def test_collection_byte_prefix_alarm_and_flush(self):
        self.automation_setup()
        self.shell("mkdir /files; printf abc >/files/a; printf def >/files/b; printf abcdefgh >/files/c; printf x >/files/d")
        self.install('''from pathlib import Path
@process("/files/*", flag="roll", group_by="folder", batch="5B", max_wait="1h")
def roll(batch):
    p = Path("/status")
    prior = p.read_text() if p.exists() else ""
    p.write_text(prior + str(batch.size))
''', allow=["resource.write"])
        rows = self.wait_runs(3)
        self.assertEqual([r["input"]["size"] for r in reversed(rows)], [3, 3, 8])
        self.assertEqual([r["status"] for r in rows], ["succeeded"]*3)
        self.restart_automation()
        group = self.call("automation", "show", "check", "--group", "/files", actor="a")["groups"][0]
        self.assertEqual((group["bytes"], group["pending"]), (1, 1))
        self.assertEqual(group["deadline_ms"] - group["oldest_ms"], 3600000)
        self.automation("flush", name="check", group="/files")
        self.assertEqual(self.wait_runs(4)[0]["input"]["reason"], "flush")
        self.assertEqual(self.shell("cat /status")["stdout"], "3381")
        self.install('''@process("/later*", flag="timed", batch=10, max_wait="2s")
def roll(batch):
    print(batch.count)''', allow=["resource.write"])
        self.shell("echo x >/later1")
        self.restart_automation()
        self.shell("echo x >/later2")
        row = self.wait_runs(5)[0]
        self.assertEqual(row["input"]["reason"], "timeout")
        self.assertEqual(row["input"]["count"], 2)
        self.assertGreaterEqual(row["started"], row["input"]["oldest_ms"] + 2000)

    def test_collection_subscription_groups(self):
        self.automation_setup()
        self.shell("echo a >/a.ch; echo b >/b.ch")
        self.install('''@subscribe("/*.ch", events="message", group_by="resource")
@subscribe("/a.ch", events="message", group_by="resource")
def each(event):
    assert len(event.matches) == 1
    assert event.matches[0].id == event.group

@subscribe("/*.ch", events="message", group_by="thread")
def once(event):
    assert len(event.matches) == 2
    assert event.group == event.thread_id
''')
        msg = self.call("send", "--to", "/a.ch", "--to", "/b.ch", "--tldr", "hello", actor="a")
        rows = self.wait_runs(3)
        self.assertEqual([r["status"] for r in rows], ["succeeded"]*3, rows)
        self.assertEqual(len({r["group"] for r in rows}), 3)
        for row in rows:
            preview = self.automation("test", name="check", event=msg["id"], handler=row["handler"], group=row["group"])
            self.assertFalse(preview.get("error"), preview)
        self.assertEqual([r["group"] for r in rows if r["handler"] == "once"], [msg["id"]])

    def test_rolling_memory_skill(self):
        from e2e import local

        guide = local("ting", "skill", "rolling-memory")
        prompt = guide.split("```text\n")[1].split("```")[0]
        script = guide.split("```python\n")[1].split("```")[0]
        requests, ready, resume = self.model_fixture(scripts=["echo evidence"])
        channel = "/projects/ting/changes.ch"
        self.shell(f"mkdir -p /memory /projects/ting; echo changes >{channel}")
        self.call("cp", "-p", "-", f":{DIR}/prompts/synthesis.md", data=prompt, actor="a")
        self.install(script, name="memory", allow=["resource.write"])
        self.call("join", self.ting_id, actor="b")
        self.call("feed", "subscribe", f"{DIR}/memory.py", "--events",
                  "automation.failed,automation.recovered", actor="b")
        key = self.call("meta", channel, actor="a")["id"]
        path = f"/memory/{key}.md"
        posts = [self.call("send", "--to", channel, "--tldr", text, actor="a")
                 for text in ("first", "second")]
        self.automation("flush", name="memory", group=key)
        self.assertTrue(ready.wait(timeout=8))
        self.shell(f"echo correction >{path}")
        resume.set()
        failed = self.wait_runs(1)[0]
        self.assertEqual(failed["status"], "failed")
        self.assertIn("Summary changed", self.automation("show", name=failed["id"])["details"]["stderr"])
        self.assertEqual(self.shell(f"cat {path}")["stdout"], "correction\n")
        for post in posts:
            self.assertFalse(self.call("read", post["reference"], actor="a")["resources"][0].get("flags"))
        self.automation("reconcile", name="memory", group=key, apply=True)
        self.assertEqual(self.wait_runs(2)[0]["status"], "succeeded")
        self.assertEqual(self.shell(f"cat {path}")["stdout"], "Completed article")
        for post in posts:
            self.assertIn(post["reference"], str(requests[-1]))
            target = self.call("read", post["reference"], actor="a")["resources"][0]
            self.assertEqual([f["name"] for f in target["flags"]], ["processed:memory"])
        events = self.call("feed", "poll", "--wait", "0", actor="b")["events"]
        self.assertEqual([e["type"] for e in events], ["automation.failed", "automation.recovered"])

    def test_collection_read_only_synthesis(self):
        scripts = ["echo early >/status", "ting send --to /input.ch --tldr early",
                   "cat /status >/tmp/check; cat /tmp/check"]
        requests, _, resume = self.model_fixture(batches=len(scripts), scripts=scripts)
        resume.set()
        self.shell("echo prior >/status; echo changes >/input.ch")
        self.install('''from pathlib import Path
from ting import custodian, process
@process("/input.ch", source="messages", flag="done", batch=2, max_wait="1h")
def summarize(batch):
    status = Path("/status")
    prior = status.read_text()
    result = custodian(role="review", prompt="prompts/editor.md",
                       mission="Draft a replacement", read_only=True)
    if prior != status.read_text() or result.status != "completed":
        raise ValueError("Cannot publish")
    status.write_text(result.report)
''', allow=["resource.write", "message.send"])
        for text in ("first", "second"):
            self.call("send", "--to", "/input.ch", "--tldr", text, actor="a")
        run = self.automation("show", name=self.wait_runs(1)[0]["id"])
        self.assertEqual(run["status"], "succeeded", run["details"])
        tools = [op["detail"] for op in run["operations"]["items"] if op["kind"] == "tool"]
        self.assertTrue(all(not item["committed"] for item in tools))
        self.assertEqual([item["output"]["is_error"] for item in tools], [True, True, False])
        feedback = [m["content"] for m in requests[-1][1]["messages"] if m["role"] == "tool"]
        self.assertIn("Read-only", feedback[0])
        self.assertIn("writable execution", feedback[1])
        self.assertIn("prior", feedback[2])
        self.assertEqual(self.shell("cat /status")["stdout"], "Completed article")
        posts = self.call("messages", "--to", "/input.ch", actor="a")["items"]
        self.assertEqual(len(posts), 2)
        for post in posts:
            self.assertEqual([f["name"] for f in post["resources"][0]["flags"]], ["done"])

    def test_collection_conflicting_clear_rolls_back_batch(self):
        _, ready, resume = self.model_fixture(scripts=["echo evidence"])
        self.shell("echo a >/a.ch; echo b >/b.ch")
        script = '''from pathlib import Path
from ting import custodian, process
@process("/*.ch", source="messages", flag="done", batch=2, group_by="resource",
         on_failure="pause", max_wait="1h", concurrency="one")
def integrate(batch):
    if batch.items[0].path == "/a.ch":
        custodian(role="review", prompt="prompts/editor.md", mission="Check")
    Path(batch.items[0].path + ".status").write_text("complete")
'''
        self.install(script, allow=["resource.write"])
        def send(target, text):
            return self.call("send", "--to", target, "--tldr", text, actor="a")
        a = send("/a.ch", "a")
        b = send("/a.ch", "b")
        self.assertTrue(ready.wait(5))
        send("/b.ch", "independent")
        send("/b.ch", "also ready")
        for options in [[], ["--clear"]]:
            self.call("flag", "/a.ch", "done", "--message", b["id"], *options, actor="a")
        key = self.call("meta", "/a.ch", actor="a")["id"]
        self.assertEqual(len(self.automation("runs")["items"]), 1)
        resume.set()
        rows = self.wait_runs(2)
        self.assertEqual([r["status"] for r in rows], ["succeeded", "failed"])
        self.assertIn("flag conflict", self.automation("show", name=rows[1]["id"])["details"]["error"])
        self.assertNotEqual(self.shell("cat /a.ch.status")["exit_code"], 0)
        self.assertEqual(self.shell("cat /b.ch.status")["stdout"], "complete")
        for post in (a, b):
            self.assertFalse(self.call("read", post["reference"], actor="a")["resources"][0].get("flags"))
        self.assertTrue(self.automation("show", name="check", group=key)["groups"][0]["paused"])
        self.assertEqual(self.automation("reconcile", name="check", group="unused")["eligible"], 0)
        self.assertEqual(self.automation("reconcile", name="check", group=key, apply=True)["submitted"], 1)
        retry = self.wait_runs(3)[0]
        self.assertEqual(retry["status"], "succeeded")
        self.assertEqual([i["retry_of"] for i in retry["input"]["items"]], [rows[1]["id"]]*2)

    def test_collection_migration_fences_and_preserves(self):
        self.automation_setup()
        self.shell("echo x >/a.ch; echo b >/b.ch; echo old >/old")
        post = self.call("send", "--to", "/a.ch", "--to", "/b.ch", "--tldr", "old msg", actor="a")
        self.call("flag", "/old", "approved", actor="a")
        self.shell("echo new >/old; mv /old /moved")
        self.call("flag", "/moved", "current", actor="a")
        meta = self.call("meta", "/moved", actor="a")
        script = '''@process("/in*",flag="done",on_failure="pause")
def check(item):
    raise ValueError("hold")'''
        old = self.install(script, allow=["resource.write"])
        self.shell("echo one >/in1; echo two >/in2")
        row = self.wait_runs(1)[0]
        self.assertEqual(row["status"], "failed")
        self.server.terminate()
        self.server.wait(timeout=4)
        file = Path(self.tmp) / "tings" / (self.ting_id + ".sqlite")
        with closing(sqlite3.connect(file)) as db:
            self.schema18(db)
            db.execute("CREATE TRIGGER inject BEFORE UPDATE OF end_seq ON definitions BEGIN SELECT RAISE(ABORT,'inject'); END")
            db.commit()
        p = subprocess.run([self.server.args[0], "--listen", "127.0.0.1:0", "--data-dir", self.tmp],
                           env=self.env, capture_output=True, timeout=8)
        self.assertNotEqual(p.returncode, 0)
        with closing(sqlite3.connect(file)) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (18,))
            self.assertFalse(db.execute("SELECT 1 FROM sqlite_master WHERE name='members'").fetchone())
            db.execute("DROP TRIGGER inject")
            db.commit()
        self.start_server()
        self.restart_automation()
        self.assertFalse(self.automation("show", name="check")["enabled"])
        self.assertEqual(self.call("meta", "/moved", actor="a")["flags"], meta["flags"])
        self.assertEqual(len(self.call("read", post["reference"], actor="a")["resources"]), 2)
        after = self.automation("enable", name="check", allow=["resource.write"])
        self.assertEqual(after["iam"], old["iam"])
        self.assertEqual(after["processors"][0]["outstanding"], 2)
        self.assertEqual(after["processors"][0]["failed"], 1)
        self.assertEqual(self.automation("runs")["items"][0]["id"], row["id"])
        with closing(sqlite3.connect(file)) as db:
            self.assertEqual(db.execute("PRAGMA foreign_key_check").fetchall(), [])
            self.assertEqual(db.execute("SELECT run FROM members").fetchall(), [(row["id"],)])

SLOW = """from pathlib import Path
@subscribe("/src")
def slow(event):
    present = Path("/observed").is_file()
    total = 0
    for i in range(2500000):
        total += i
    Path("/out").write_text("present" if present else "absent")"""

if "release" in os.environ.get("TING_BIN", ""):
    SLOW = SLOW.replace("2500000", "30000000")

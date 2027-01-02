"""Federation through the public CLI with independent loopback daemons."""

from contextlib import closing
from pathlib import Path
import json
import sqlite3
import time


class FederationTests:
    def other_installation(self):
        # Reuse the normal isolated harness, never the calling user's configuration.
        other = type(self)()
        self.addCleanup(other.doCleanups)
        other.setUp()
        return other

    def mount(self, slug="acme"):
        home = self.other_installation()
        invitation = self.call("invite", self.ting_id)["invite"]
        link = home.call("link", self.env["TING_URL"], "--invite", "-", "--as", slug,
                         data=invitation + "\n")
        self.assertEqual((link["id"], link["slug"]), (self.ting_id, slug))
        self.assertNotIn(invitation, json.dumps(link))
        return home, link

    def test_federated_delivery(self):
        home, link = self.mount()
        u = self.ting_id
        self.call("join", u, actor="owner")
        self.call("exec", "echo hello >/notes", actor="owner")
        iam = home.call("join", "acme", actor="guest")["actor_id"]
        self.assertIn(iam, [a["id"] for a in self.call("list", "actors", "--in", u)["items"]])
        self.assertEqual(home.call("exec", "cat /notes", actor="guest")["stdout"], "hello\n")
        home.call("exec", "echo changed >/notes", actor="guest")
        self.assertEqual(self.call("exec", "cat /notes", actor="owner")["stdout"], "changed\n")
        sub = home.call("feed", "subscribe", "/notes", "--because", "review", actor="guest")
        msg = self.call("send", "--to", "/notes", "--to", iam, "--tldr", "new",
                        "--body", "saved body", actor="owner")
        self.assertEqual(home.call("feed", actor="guest")["items"], [])
        page = home.call("feed", "poll", "--wait", "0", actor="guest")
        self.assertEqual([e["id"] for e in page["events"]], [msg["id"]])
        self.assertEqual(page, home.call("feed", "poll", "--wait", "0", actor="guest"))
        self.assertNotIn("saved body", json.dumps(page))
        self.assertFalse((Path(home.tmp) / "tings" / (u + ".sqlite")).exists())
        self.assertFalse((Path(self.tmp) / "actors" / (iam + ".sqlite")).exists())
        home.call("leave", "acme", actor="guest")
        home.call("unlink", "acme")
        show = home.call("feed", "show", str(page["events"][0]["ordinal"]), actor="guest")
        self.assertEqual(show["body"], "saved body")
        self.assertEqual(show["subscriptions"][0]["id"], sub["id"])
        self.assertEqual(show["subscriptions"][0]["because"], "review")
        self.assertEqual(home.call("read", u + "." + msg["id"], actor="guest")["body"], "saved body")

    def test_federated_grant(self):
        home, link = self.mount()
        home.call("join", "acme", actor="guest")
        env = {"TING_TOKEN": home.restrict(identity="codex:guest", tings="subscribed",
                                            actions=["resource.read"], users="*")}
        home.call("exec", "ls /", env=env)
        home.call("send", "--to", "/", "--tldr", "forbidden", env=env, error="403")
        home.call("invite", "acme", error="4")
        links = self.call("links", "--in", self.ting_id)["items"]
        self.assertEqual([r["id"] for r in links], [link["link"]])
        self.call("revoke-link", link["link"])
        home.call("exec", "ls /", actor="guest", error="4")

    def test_federated_invitation(self):
        home = self.other_installation()
        foreign = self.other_installation()
        u = self.ting_id
        self.call("update", u, "--slug", "engineering")
        token = self.call("invite", "engineering")["invite"]
        origin = self.env["TING_URL"]
        self.call("update", u, "--slug", "renamed")
        home.call("update", home.ting_id, "--slug", "renamed")
        # A name collision does not grant a second home access. Retrying the
        # same request under the original installation key recovers the grant.
        home.call("link", origin, "--invite", "-", data=token, error="409")
        foreign.call("link", origin, "--invite", "-", data=token, error="401")
        receipt = home.call("link", origin, "--invite", "-", "--as", "alias", data=token)
        self.assertEqual(receipt["id"], u)
        self.assertEqual(home.call("read", "alias")["id"], u)
        self.assertNotIn(token, json.dumps(self.call("links", "--in", u)))
        self.call("revoke-link", receipt["link"])
        home.call("link", origin, "--invite", "-", "--as", "alias", data=token, error="401")
        home.call("join", "alias", actor="late", error="403")
        self.assertNotIn(u, [r["id"] for r in home.call("status", actor="late")["joined"]])

    def test_federated_mixed_connector(self):
        home, _ = self.mount()
        self.call("join", self.ting_id, actor="publisher")
        home.call("join", home.ting_id, actor="local")
        guest = home.call("join", "acme", actor="agent")["actor_id"]
        home.call("join", home.ting_id, actor="agent")
        connector, _ = home.connect("agent")
        self.call("send", "--to", guest, "--tldr", "remote", actor="publisher")
        first = json.loads(self.line(connector.stdout))
        self.assertEqual((first["ordinal"], first["tldr"]), (1, "remote"))
        home.wait_for_cursor(guest, 1)
        self.stop(self.server)
        home.call("send", "--to", guest, "--tldr", "local", actor="local")
        second = json.loads(self.line(connector.stdout))
        self.assertEqual((second["ordinal"], second["tldr"]), (2, "local"))
        home.wait_for_cursor(guest, 2)
        self.start_server()
        self.call("send", "--to", guest, "--tldr", "resumed", actor="publisher")
        third = json.loads(self.line(connector.stdout))
        self.assertEqual((third["ordinal"], third["tldr"]), (3, "resumed"))
        home.wait_for_cursor(guest, 3)
        self.stop(connector)
        self.stop(home.server)
        home.start_server()
        home.call("exec", "ls /", "--in", "acme", actor="agent")
        page = home.call("feed", "poll", "--wait", "0", actor="agent")
        self.assertEqual([e["ordinal"] for e in page["events"]], [1, 2, 3])

    def test_federated_workflow_and_close(self):
        home, _ = self.mount()
        self.call("join", self.ting_id, actor="owner")
        visitor = home.call("join", "acme", actor="guest")["actor_id"]
        self.call("workflow", "create", "/review", "--assign", visitor, actor="owner")
        page = home.call("feed", "poll", "--wait", "0", actor="guest")
        self.assertEqual([e["type"] for e in page["events"]], ["workflow.started"])
        home.call("leave", "acme", actor="guest")
        home.call("iam", "close", actor="guest")
        self.call("send", "--to", visitor, "--tldr", "closed", actor="owner", error="closed")

    def test_federated_trust_boundary(self):
        home = self.other_installation()
        u = self.ting_id
        self.call("join", u, actor="alice")
        token = self.restrict(identity="codex:alice", tings=[u], actions=["resource.read"])
        self.http("POST", f"tings/{u}/invitations", {}, token=token, code=403)
        invitation = self.call("invite", u)["invite"]
        url = self.env["TING_URL"]
        for unsafe, refusal in (("http://origin.invalid", "422"), (url + "?q=foo", "Expected an http"),
                                (url + "#fragment", "Expected an http")):
            err = home.call("link", unsafe, "--invite", "-", data=invitation, error=refusal)
            self.assertNotIn(invitation, err)
        self.call("link", url, "--invite", "-", data=invitation, error="4")
        with closing(sqlite3.connect(Path(self.tmp) / "registry.sqlite")) as db:
            db.execute("UPDATE invitations SET expires_ms=0")
            db.commit()
        home.call("link", url, "--invite", "-", data=invitation, error="401")
        self.assertEqual(self.call("links", "--in", u)["items"], [])

    def test_federated_bulk_membership(self):
        home, _ = self.mount()
        u = self.ting_id
        joined = home.call("join", "--all", actor="agent")
        self.assertEqual({v["id"] for v in joined["joined"]}, {u, home.ting_id})
        connector, _ = home.connect("agent", home.ting_id)
        self.assertEqual([v["id"] for v in home.call("status", actor="agent")["joined"]],
                         [home.ting_id])
        self.stop(connector)
        home.call("join", "acme", actor="agent")
        home.call("exec", "ls /", "--in", "acme", actor="agent")
        home.call("unlink", "acme")
        self.assertEqual([v["id"] for v in home.call("status", actor="agent")["joined"]],
                         [home.ting_id])

    def test_federated_default_alias_and_relink(self):
        home = self.other_installation()
        u = self.ting_id
        self.call("update", u, "--slug", "main")
        home.call("join", "--all", actor="existing")

        def install():
            invitation = self.call("invite", u)["invite"]
            return home.call("link", self.env["TING_URL"], "--invite", "-", data=invitation)

        first = install()
        self.assertEqual(first["slug"], "main")
        # Neither a saved join-all preference nor automatic welcome enrollment
        # should export an actor just because an operator installed a link.
        home.call("join", home.ting_id, actor="new")
        for who in ("existing", "new"):
            saved = home.call("status", actor=who)["joined"]
            self.assertEqual([v["id"] for v in saved], [home.ting_id])
        home.call("leave", "main", actor="new")
        with closing(sqlite3.connect(Path(self.tmp) / "registry.sqlite")) as db:
            self.assertEqual(db.execute("SELECT count(*) FROM peer_members").fetchone(), (0,))
        guest = home.call("join", "main", actor="existing")["actor_id"]
        home.call("unlink", "main")
        second = install()
        self.assertNotEqual(first["link"], second["link"])
        self.assertEqual(home.call("join", "main", actor="existing")["actor_id"], guest)
        self.call("revoke-link", first["link"])
        home.call("exec", "ls /", "--in", "main", actor="existing")

    def test_federated_close_recovers_after_outage(self):
        home, _ = self.mount()
        self.call("join", self.ting_id, actor="owner")
        guest = home.call("join", "acme", actor="guest")["actor_id"]
        self.stop(self.server)
        home.call("leave", "acme", actor="guest", error="50")
        self.assertEqual(home.call("status", actor="guest")["joined"], [])
        home.call("iam", "close", actor="guest", error="cleanup_pending")
        self.stop(home.server)
        self.start_server()
        home.start_server()
        # Failure to reach the origin must survive a restart. Do not require
        # the user's original session to run again to finish the cleanup.
        with closing(sqlite3.connect(Path(home.tmp) / "registry.sqlite")) as db:
            for _ in range(100):
                if not db.execute("SELECT 1 FROM identity_tings WHERE agent_id=?", (guest,)).fetchone():
                    break
                time.sleep(.025)
            else:
                self.fail("Home did not finish the pending closure after restart")
        self.call("send", "--to", guest, "--tldr", "late", actor="owner", error="identity_closed")

    def test_federated_replies_obey_the_home_user_selector(self):
        home, _ = self.mount()
        owner = self.call("join", self.ting_id, actor="owner")["actor_id"]
        guest = home.call("join", "acme", actor="guest")["actor_id"]
        msg = self.call("send", "--to", guest, "--tldr", "reply here", actor="owner")
        home.call("feed", "poll", "--wait", "0", actor="guest")
        env = {"TING_TOKEN": home.restrict(identity="codex:guest", tings="*", actions="*")}
        home.call("send", "--reply", "1", "--tldr", "denied", env=env, error="403")
        home.call("send", "--to", owner, "--tldr", "denied", env=env, error="403")
        reply = home.call("send", "--reply", msg["reference"], "--tldr", "ok", actor="guest")
        saved = self.call("feed", "poll", "--wait", "0", actor="owner")["events"]
        self.assertIn(reply["id"], [row["id"] for row in saved])

    def test_federated_cleanup_after_unlink_and_replacement(self):
        home, old = self.mount()
        self.call("join", self.ting_id, actor="owner")
        visitor = home.call("join", "acme", actor="visitor")["actor_id"]
        task = self.call("workflow", "create", "/review", "--assign", visitor, actor="owner")
        self.call("revoke-link", old["link"])
        home.call("unlink", "acme")
        invite = self.call("invite", self.ting_id)["invite"]
        replacement = home.call("link", self.env["TING_URL"], "--invite", "-", "--as", "acme",
                                data=invite)
        self.assertNotEqual(old["link"], replacement["link"])
        # No join under the replacement: only the historical grant can retire
        # this visitor, despite it authorizing no further origin operations.
        self.stop(home.server)
        home.start_server()
        home.call("iam", "close", actor="visitor")
        self.assertIsNone(self.call("workflow", "show", task["id"], actor="owner")["assignee"])
        self.call("send", "--to", visitor, "--tldr", "closed", actor="owner", error="identity_closed")

    def test_federated_interrupted_replacement_and_subscribed_leave(self):
        home, _ = self.mount()
        self.call("join", self.ting_id, actor="owner")
        guest = home.call("join", "acme", actor="visitor")["actor_id"]
        agent = home.call("join", "acme", actor="other")["actor_id"]
        restricted = home.restrict(identity="codex:other", tings="subscribed", actions="*",
                                   manage={"subscriptions": True})
        route = f"tings/{self.ting_id}/join"
        replacement = {"instance": "restore", "tings": [home.ting_id]}
        self.stop(self.server)
        home.http("POST", "connect", replacement, identity="codex:visitor", code=502)
        home.http("DELETE", route, token=restricted, code=502)
        self.start_server()
        self.call("send", "--to", agent, "--to", guest, "--tldr", "still here", actor="owner")
        home.http("POST", "connect", replacement, identity="codex:visitor")
        home.http("DELETE", route, token=restricted)
        home.http("PUT", route, {}, token=restricted, code=403)
        with closing(sqlite3.connect(Path(self.tmp) / "registry.sqlite")) as db:
            self.assertEqual(db.execute("SELECT count(*) FROM peer_members WHERE joined").fetchone(), (0,))

    def test_federated_native_brief_keeps_workflow_when_offline(self):
        home, _ = self.mount()
        self.call("join", self.ting_id, actor="owner")
        guest = home.call("join", "acme", actor="guest")["actor_id"]
        self.call("workflow", "create", "/investigate", "--assign", guest, actor="owner")
        home.call("feed", "poll", "--wait", "0", actor="guest")
        self.stop(self.server)
        lease = home.http("POST", "connect", {"instance": "brief"}, identity="codex:guest")["lease"]
        offer = home.http("GET", "connection/events?view=brief", identity="codex:guest",
                          **{"X-Ting-Lease": lease})
        self.assertEqual(offer["through"], 1)
        self.assertIn("/investigate", offer["text"])

    def test_federated_dismissal_and_recall(self):
        home, _ = self.mount()
        self.call("join", self.ting_id, actor="owner")
        guest = home.call("join", home.ting_id, actor="guest")["actor_id"]
        action = "actors/" + guest + "/dismissed"
        home.http("PUT", action, {})
        home.call("join", "acme", actor="guest")
        self.call("send", "--to", guest, "--tldr", "first", actor="owner", error="actor_dismissed")
        home.http("DELETE", action)
        self.call("send", "--to", guest, "--tldr", "recalled", actor="owner")
        home.http("PUT", action, {})
        self.call("send", "--to", guest, "--tldr", "later", actor="owner", error="actor_dismissed")
        self.http("PUT", action, {})
        home.http("DELETE", action)
        self.call("send", "--to", guest, "--tldr", "still", actor="owner", error="actor_dismissed")
        self.http("DELETE", action)
        self.call("send", "--to", guest, "--tldr", "ok", actor="owner")

    def test_federated_large_escaped_copy_does_not_stall_source(self):
        home, _ = self.mount()
        self.call("join", self.ting_id, actor="owner")
        guest = home.call("join", "acme", actor="guest")["actor_id"]
        # Legal in the local ledger, larger than the ordinary 8 MiB signed
        # frame when JSON-escaped. The next message must remain reachable.
        body = '"' * ((4 << 20) + 1024)
        large = self.call("send", "--to", guest, "--tldr", "large", actor="owner", data=body)
        after = self.call("send", "--to", guest, "--tldr", "next", actor="owner")
        events = []
        for _ in range(3):
            events = home.call("feed", "poll", "--in", "acme", "--wait", "0", actor="guest")["events"]
            if len(events) == 2:
                break
        self.assertEqual([e["id"] for e in events], [large["id"], after["id"]])
        self.stop(self.server)
        self.assertTrue(home.call("feed", "show", "1", actor="guest")["body"] == body)
        route = f"feed/poll?ting={self.ting_id}&wait=0"
        self.assertEqual(home.http("GET", route, identity="codex:guest")["next"], 2)
        home.http("GET", route + "&after=2", identity="codex:guest", code=502)

    def test_federated_profile_recovery_and_leave(self):
        home, _ = self.mount()
        guest = home.call("join", "acme", actor="guest")["actor_id"]
        path = "actors/" + guest
        home.call("iam", "--name", "Kari", actor="guest")
        home.call("commands", "declare", actor="guest", data=json.dumps(
            {"commands": [{"name": "run", "doc": "Run"}]}))
        projected = self.http("GET", path)
        self.assertEqual(projected["name"], "Kari")
        self.assertEqual(projected["commands"][0]["name"], "run")
        self.stop(self.server)
        self.assertTrue(home.http("PUT", path + "/dismissed", {})["remote_pending"])
        self.stop(home.server)
        self.start_server()
        home.start_server()
        for _ in range(20):
            if self.http("GET", path)["dismissed"]:
                break
            time.sleep(.05)
        else:
            self.fail("Pending dismissal did not survive restart")
        home.http("DELETE", path + "/dismissed")
        home.call("leave", "acme", actor="guest")
        home.call("iam", "--name", "New role", actor="guest")
        self.assertEqual(self.http("GET", path)["name"], "Kari")

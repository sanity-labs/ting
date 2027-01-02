"""Federation over OpenSSH, exercised with a disposable `ssh` shim.

The shim is the only "SSH" in these tests. It lives in a private temporary
directory that is put first on the *home daemon's* PATH. It parses just enough
of an OpenSSH command line to find the destination and the remote command, then
replaces itself with the real `tingd peer-stdio --connect 127.0.0.1:PORT`,
where PORT belongs to an origin daemon started by the harness. No network
besides numeric loopback, no credentials, no system ssh and no user SSH
configuration are involved. Every path the shim uses is baked in when it is
written, so it does not depend on the caller's environment.
"""

from pathlib import Path
import json
import os
import select
import signal
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("TING_BIN", ROOT / "target/debug"))
HOST = "Origin-West.test"  # mixed case on purpose: spelling must be preserved
OTHER_HOST = "alt-origin"
SHIM = r'''#!{python}
import json, os, select, sys
ROOT = {root!r}
TINGD = {tingd!r}
args = sys.argv[1:]
# Skip ssh options. Only -p and -l matter here; the rest is incidental.
port = user = None
i = 0
while i < len(args) and args[i].startswith("-") and args[i] != "--":
    flag, attached = args[i][1], args[i][2:]
    if flag in "bcDEeFIiJLlmOopQRSWw":
        value = attached or (args[i + 1] if i + 1 < len(args) else "")
        i += 1 if attached else 2
        port = value if flag == "p" else port
        user = value if flag == "l" else user
    else:
        i += 1
if i < len(args) and args[i] == "--":
    i += 1
destination = args[i] if i < len(args) else ""
remote = " ".join(args[i + 1:])
host = destination.rpartition("@")[2]
aliases = json.load(open(ROOT + "/aliases.json"))
if remote != "tingd peer-stdio":
    sys.stderr.write("shim: unexpected remote command\n")
    sys.exit(64)
if host not in aliases or os.path.exists(ROOT + "/refuse"):
    sys.stderr.write("ssh: Could not resolve hostname or connection refused\n")
    sys.exit(255)
with open(ROOT + "/calls.jsonl", "a") as log:
    log.write(json.dumps(dict(
        pid=os.getpid(), ppid=os.getppid(), argv=args, destination=destination,
        host=host, env=dict(os.environ), cwd=os.getcwd())) + "\n")
if os.path.exists(ROOT + "/bad_reply"):
    # Valid lengths but no signature. Keep reading to detect accidental reuse.
    os.write(1, b"TINGSSH1")
    while prefix := sys.stdin.buffer.read(4):
        sys.stdin.buffer.read(int.from_bytes(prefix, "big"))
        os.write(1, bytes(4) + (3).to_bytes(4, "big") + b"bad")
    sys.exit(0)
if os.path.exists(ROOT + "/banner"):
    # A login banner is not the TINGSSH1 greeting. Record whatever the daemon
    # sent before seeing a valid greeting: it must be nothing.
    got = os.read(0, 1 << 16) if select.select([0], [], [], .1)[0] else b""
    open(ROOT + "/banner_stdin", "wb").write(got)
    sys.stdout.write("Welcome to the bastion, authorised use only\n")
    sys.stdout.flush()
    sys.exit(0)
# What sshd would give an ordinary account: a small environment, no daemon
# state, and a hostile SSH_ORIGINAL_COMMAND that must never be evaluated.
env = dict(PATH="/usr/bin:/bin",
           SSH_ORIGINAL_COMMAND="touch " + ROOT + "/pwned")
os.chdir(ROOT + "/remote")
os.execve(TINGD, [TINGD, "peer-stdio", "--connect", aliases[host]], env)
'''


def alive(pid):
    """True while `pid` is a running (not zombie) process."""
    stat = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)],
                          capture_output=True, text=True).stdout.strip()
    return bool(stat) and not stat.startswith("Z")


def wait_dead(pid, seconds=5):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if not alive(pid):
            return True
        time.sleep(.05)
    return False


class Shim:
    """A private `ssh` executable and its recorded invocations."""

    def __init__(self, root, aliases):
        self.root = Path(root)
        (self.root / "bin").mkdir()
        (self.root / "remote").mkdir()
        self.set_aliases(aliases)
        ssh = self.root / "bin" / "ssh"
        ssh.write_text(SHIM.format(python=sys.executable, root=str(self.root),
                                   tingd=str(BIN / "tingd")))
        ssh.chmod(0o755)

    @property
    def bin(self):
        return str(self.root / "bin")

    @property
    def mark(self):
        """Created only if some shell evaluated attacker-chosen text."""
        return self.root / "pwned"

    def set_aliases(self, aliases):
        (self.root / "aliases.json").write_text(json.dumps(aliases))

    def calls(self, host=None):
        path = self.root / "calls.jsonl"
        if not path.exists():
            return []
        rows = [json.loads(x) for x in path.read_text().splitlines() if x.endswith("}")]
        return [r for r in rows if host in (None, r["host"])]

    def flag(self, name, on=True):
        path = self.root / name
        path.touch() if on else path.unlink(missing_ok=True)


class SshFederationTests:
    """Mixed into the e2e `Ting` class; run with `-k ssh_`."""

    def ssh_lab(self, *server_args):
        """A home installation whose daemon logs in through the shim.

        `self` is the origin, which has no SSH configuration at all. Home
        CLI calls use `ssh_cli` so that only the daemon can ever reach ssh.
        """
        home = self.other_installation()
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        origin = self.env["TING_URL"].split("//")[1]
        shim = Shim(directory.name, {HOST: origin, OTHER_HOST: origin})
        home.server_args = list(server_args)
        home.env["PATH"] = shim.bin + os.pathsep + os.environ["PATH"]
        home.env["TING_SSH_TEST_CANARY"] = "canary-" + os.urandom(8).hex()
        self.restart_ssh_home(home)
        return home, shim

    def restart_ssh_home(self, home, *server_args):
        self.stop(home.server)
        if server_args:
            home.server_args = list(server_args)
        home.start_server()
        home.ssh_daemon_pids = getattr(home, "ssh_daemon_pids", set()) | {home.server.pid}

    def ssh_cli(self, home, *args, **kw):
        """A home CLI call without the shim on PATH."""
        kw["env"] = dict(kw.get("env") or {}, PATH=os.environ["PATH"])
        return home.call(*args, **kw)

    def ssh_link(self, home, url, slug, ting=None):
        invite = self.call("invite", ting or self.ting_id)["invite"]
        link = self.ssh_cli(home, "link", url, "--invite", "-", "--as", slug,
                            data=invite + "\n")
        self.assertEqual((link["id"], link["slug"]), (ting or self.ting_id, slug))
        self.assertNotIn(invite, json.dumps(link))
        self.invitations = getattr(self, "invitations", []) + [invite]
        return link

    def ssh_refused(self, home, shim, *args, **kw):
        """The call fails and the daemon never started an ssh process."""
        before = len(shim.calls())
        self.ssh_cli(home, *args, error="", **kw)
        self.assertEqual(len(shim.calls()), before, args)
        self.assertFalse(shim.mark.exists())

    def assert_ssh_clean(self, home, shim):
        """Children are plain delegates of the daemon with no secrets and no shell."""
        secrets = [home.env["TING_TOKEN"], home.env["TING_ADMIN_TOKEN"],
                   home.env["TING_SSH_TEST_CANARY"], *getattr(self, "invitations", [])]
        for call in shim.calls():
            self.assertIn(call["ppid"], home.ssh_daemon_pids)
            text = json.dumps(call["argv"]) + json.dumps(call["env"])
            for secret in secrets:
                self.assertNotIn(secret, text)
            self.assertFalse([k for k in call["env"] if k.startswith("TING_")], call["env"])
            self.assertIn("PATH", call["env"])
            joined = " ".join(call["argv"]).lower()
            self.assertIn("batchmode=yes", joined)
            self.assertIn("stricthostkeychecking=yes", joined)
            self.assertTrue(joined.endswith("tingd peer-stdio"), joined)
        self.assertFalse(shim.mark.exists())

    def test_ssh_link_delivery_reuse_and_revoke(self):
        home, shim = self.ssh_lab()
        u = self.ting_id
        url = f"ssh://ops@{HOST}:2222"
        link = self.ssh_link(home, url, "acme")
        first = shim.calls()
        self.assertEqual(len(first), 1)
        # Alias spelling, user and port are delegated to OpenSSH unchanged.
        joined = " ".join(first[0]["argv"])
        self.assertIn(HOST, joined)
        self.assertIn("ops", joined)
        self.assertIn("2222", joined)
        self.assertEqual(first[0]["host"], HOST)

        self.call("join", u, actor="owner")
        self.call("exec", "echo hello >/notes", actor="owner")
        guest = self.ssh_cli(home, "join", "acme", actor="guest")["actor_id"]
        self.assertIn(guest, [a["id"] for a in self.call("list", "actors", "--in", u)["items"]])
        self.assertEqual(self.ssh_cli(home, "exec", "cat /notes", actor="guest")["stdout"], "hello\n")
        self.ssh_cli(home, "exec", "echo changed >/notes", actor="guest")
        self.assertEqual(self.call("exec", "cat /notes", actor="owner")["stdout"], "changed\n")

        # Delivery from the origin appears at home through the lazy feed scan.
        msg = self.call("send", "--to", "/notes", "--to", guest, "--tldr", "new",
                        "--body", "saved body", actor="owner")
        page = self.ssh_cli(home, "feed", "poll", "--wait", "0", actor="guest")
        self.assertEqual([e["id"] for e in page["events"]], [msg["id"]])
        self.assertNotIn("saved body", json.dumps(page))
        show = self.ssh_cli(home, "feed", "show", str(page["events"][0]["ordinal"]), actor="guest")
        self.assertEqual(show["body"], "saved body")

        # One session carries all of that, and a second ting at the same exact
        # destination, but a different destination gets its own session.
        second = self.call("create", "--title", "Second")["id"]
        self.ssh_link(home, url, "beta", ting=second)
        self.ssh_cli(home, "join", "beta", actor="guest")
        self.assertEqual(len(shim.calls()), 1)
        third = self.call("create", "--title", "Third")["id"]
        self.ssh_link(home, f"ssh://{OTHER_HOST}", "gamma", ting=third)
        calls = shim.calls()
        self.assertEqual([c["host"] for c in calls], [HOST, OTHER_HOST])
        self.assertTrue(alive(calls[0]["pid"]))

        # Revocation bites inside the already authenticated session.
        self.call("revoke-link", link["link"])
        self.ssh_cli(home, "exec", "cat /notes", actor="guest", error="4")
        self.assertEqual(len(shim.calls()), 2)
        self.ssh_cli(home, "link", url, "--invite", "-", "--as", "again",
                     data=self.invitations[0], error="4")
        self.assert_ssh_clean(home, shim)

    def test_ssh_urls_are_validated_before_any_login(self):
        home, shim = self.ssh_lab()
        invite = self.call("invite", self.ting_id)["invite"]
        mark = str(shim.mark)
        bad = [
            "ssh://", "ssh://@" + HOST, "ssh://-oProxyCommand=touch" + mark,
            "ssh://-" + HOST, "ssh://ops@-" + HOST, "ssh://ops:secret@" + HOST,
            f"ssh://{HOST}/path", f"ssh://{HOST}?x=1", f"ssh://{HOST}#frag",
            f"ssh://{HOST}:", f"ssh://{HOST}:70000", f"ssh://{HOST}:22:23",
            f"ssh://a@b@{HOST}", f"ssh://{HOST};touch {mark}", f"ssh://$(touch {mark})",
            f"ssh://`touch {mark}`", f"ssh://{HOST}\ntouch {mark}", f"ssh://{HOST}%2Fx",
            f"ssh://{HOST} -oProxyCommand=touch{mark}", "ssh://[::1",
        ]
        for url in bad:
            self.ssh_cli(home, "link", url, "--invite", "-", "--as", "x",
                         data=invite, error="")
            self.assertEqual(shim.calls(), [], url)
            self.assertFalse(shim.mark.exists(), url)
        # None of that consumed the invitation, and the trailing slash is fine.
        receipt = self.ssh_cli(home, "link", f"ssh://{HOST}/", "--invite", "-",
                               "--as", "acme", data=invite)
        self.assertEqual(receipt["id"], self.ting_id)
        self.invitations = [invite]
        self.assert_ssh_clean(home, shim)

    def test_ssh_peer_allowlist_none_and_recovery(self):
        off, off_shim = self.ssh_lab("--ssh-peer", "none")
        invite = self.call("invite", self.ting_id)["invite"]
        self.ssh_refused(off, off_shim, "link", f"ssh://{HOST}", "--invite", "-",
                         "--as", "acme", data=invite)

        allowed = f"ssh://{HOST}"
        home, shim = self.ssh_lab("--ssh-peer", allowed, "--ssh-peer", "ssh://unused")
        # Only exact URLs qualify: not another alias, user or port.
        for url in (f"ssh://{OTHER_HOST}", f"ssh://ops@{HOST}", f"ssh://{HOST}:2222"):
            self.ssh_refused(home, shim, "link", url, "--invite", "-", "--as", "acme",
                             data=invite)
        self.ssh_link(home, allowed, "acme")
        self.call("join", self.ting_id, actor="owner")
        self.ssh_cli(home, "join", "acme", actor="guest")
        self.assertEqual(len(shim.calls()), 1)

        # The policy is re-checked on reuse and after a restart, not just at link time.
        for servers, ok in ((("--ssh-peer", "none"), False),
                            (("--ssh-peer", "ssh://somewhere-else"), False),
                            (("--ssh-peer", allowed), True)):
            self.restart_ssh_home(home, *servers)
            before = len(shim.calls())
            if ok:
                self.ssh_cli(home, "exec", "ls /", "--in", "acme", actor="guest")
                self.assertEqual(len(shim.calls()), before + 1)
            else:
                self.ssh_refused(home, shim, "exec", "ls /", "--in", "acme", actor="guest")
        self.assert_ssh_clean(home, shim)

    def test_ssh_reconnects_after_session_death_without_replay(self):
        home, shim = self.ssh_lab()
        self.ssh_link(home, f"ssh://{HOST}", "acme")
        self.call("join", self.ting_id, actor="owner")
        self.ssh_cli(home, "join", "acme", actor="guest")
        self.ssh_cli(home, "exec", "echo a >>/log", actor="guest")
        self.assertEqual(len(shim.calls()), 1)
        old = shim.calls()[0]["pid"]

        # Use link to probe outages: unlike exec it never retries a possibly
        # committed operation, so there is no CLI retry budget or race here.
        second = self.call("create", "--title", "Second")["id"]
        invite = self.call("invite", second)["invite"]
        link = ("link", f"ssh://{HOST}", "--invite", "-", "--as", "beta")
        os.kill(old, signal.SIGKILL)
        self.assertTrue(wait_dead(old))
        shim.flag("refuse")
        self.ssh_cli(home, *link, data=invite, error="502")
        shim.flag("refuse", False)
        self.ssh_cli(home, "exec", "echo b >>/log", actor="guest")
        calls = shim.calls()
        self.assertEqual(len(calls), 2)
        self.assertNotEqual(calls[1]["pid"], old)
        self.assertTrue(alive(calls[1]["pid"]))
        self.assertEqual(self.call("exec", "cat /log", actor="owner")["stdout"], "a\nb\n")
        self.assertEqual(self.call("links", "--in", second)["items"], [])

        # A live delegate loses the loopback daemon; the next call reconnects.
        self.stop(self.server)
        self.ssh_cli(home, *link, data=invite, error="502")
        self.start_server()
        self.assertEqual(self.ssh_cli(home, *link, data=invite)["id"], second)
        self.assertEqual(len(shim.calls()), 3)
        self.assert_ssh_clean(home, shim)

    def test_ssh_shutdown_and_idle_start_leave_no_process(self):
        home, shim = self.ssh_lab()
        self.ssh_link(home, f"ssh://{HOST}", "acme")
        pid = shim.calls()[0]["pid"]
        self.assertTrue(alive(pid))
        # Restarting the daemon does not log in on its own.
        self.restart_ssh_home(home)
        self.assertTrue(wait_dead(pid))
        time.sleep(.5)
        self.assertEqual(len(shim.calls()), 1)
        self.ssh_cli(home, "join", "acme", actor="guest")
        pid = shim.calls()[-1]["pid"]
        started = time.monotonic()
        home.server.send_signal(signal.SIGTERM)
        self.assertEqual(home.server.wait(timeout=5), 0)
        self.assertLess(time.monotonic() - started, 4)
        self.assertTrue(wait_dead(pid), "An idle ssh session survived shutdown")

    def test_ssh_login_banner_is_rejected_before_secrets_are_sent(self):
        home, shim = self.ssh_lab()
        invite = self.call("invite", self.ting_id)["invite"]
        shim.flag("banner")
        self.ssh_cli(home, "link", f"ssh://{HOST}", "--invite", "-", "--as", "acme",
                     data=invite, error="")
        sent = shim.root / "banner_stdin"
        self.assertEqual(sent.read_bytes(), b"")
        # Nothing was consumed, so the same invitation works on a clean channel.
        shim.flag("banner", False)
        self.invitations = [invite]
        self.assertEqual(self.ssh_cli(home, "link", f"ssh://{HOST}", "--invite", "-",
                                      "--as", "acme", data=invite)["id"], self.ting_id)
        self.assert_ssh_clean(home, shim)

    def test_ssh_discards_unauthenticated_reply_before_reuse(self):
        home, shim = self.ssh_lab()
        invite = self.call("invite", self.ting_id)["invite"]
        link = ("link", f"ssh://{HOST}", "--invite", "-", "--as", "acme")
        shim.flag("bad_reply")
        self.ssh_cli(home, *link, data=invite, error="502")
        self.assertTrue(wait_dead(shim.calls()[0]["pid"]))
        shim.flag("bad_reply", False)
        self.assertEqual(self.ssh_cli(home, *link, data=invite)["id"], self.ting_id)
        self.assertEqual(len(shim.calls()), 2)

    def test_ssh_delegate_accepts_only_framed_peer_requests(self):
        cwd = tempfile.TemporaryDirectory()
        self.addCleanup(cwd.cleanup)
        mark = Path(cwd.name) / "pwned"
        env = {"PATH": "/usr/bin:/bin", "SSH_ORIGINAL_COMMAND": f"touch {mark}"}
        addr = self.env["TING_URL"].split("//")[1]

        def delegate(*args):
            return subprocess.Popen([BIN / "tingd", "peer-stdio", *args], env=env,
                                    cwd=cwd.name, stdin=subprocess.PIPE,
                                    stdout=subprocess.PIPE, stderr=subprocess.PIPE)

        def finish(proc, data):
            try:
                out, _ = proc.communicate(data, timeout=6)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
            return out

        for frame in (b"\0\0\0\0",                              # empty request
                      (2 * 1024 * 1024 + 1).to_bytes(4, "big"),  # over the limit
                      (100).to_bytes(4, "big") + b"x" * 100):    # not a signed request
            proc = delegate("--connect", addr)
            self.addCleanup(proc.stderr.close)
            self.assertTrue(select.select([proc.stdout], [], [], 5)[0])
            self.assertEqual(os.read(proc.stdout.fileno(), 8), b"TINGSSH1")
            # The channel closes without echoing anything, diagnostics included.
            self.assertEqual(finish(proc, frame), b"")
        # Only a numeric socket address is a valid target, never a URL or name.
        for bad in ("http://127.0.0.1:7744/v1/peer", "example.invalid:7744", "localhost"):
            proc = delegate("--connect", bad)
            self.addCleanup(proc.stderr.close)
            self.assertEqual(finish(proc, b""), b"", bad)
            self.assertNotEqual(proc.returncode, 0, bad)
        self.assertFalse(mark.exists())
        self.assertEqual(list(Path(cwd.name).iterdir()), [])  # no state of its own

    def test_ssh_connector_receives_origin_delivery(self):
        home, shim = self.ssh_lab()
        self.ssh_link(home, f"ssh://{HOST}", "acme")
        self.call("join", self.ting_id, actor="publisher")
        home.call("join", home.ting_id, actor="agent")
        guest = self.ssh_cli(home, "join", "acme", actor="agent")["actor_id"]
        connector, _ = home.connect("agent", env={"PATH": os.environ["PATH"]})
        self.call("send", "--to", guest, "--tldr", "remote", actor="publisher")
        event = json.loads(self.line(connector.stdout))
        self.assertEqual((event["ordinal"], event["tldr"]), (1, "remote"))
        home.wait_for_cursor(guest, 1)
        self.assertEqual(len(shim.calls()), 1)
        self.assert_ssh_clean(home, shim)

    def test_ssh_large_copy(self):
        home, shim = self.ssh_lab()
        self.ssh_link(home, f"ssh://{HOST}", "acme")
        self.call("join", self.ting_id, actor="owner")
        guest = self.ssh_cli(home, "join", "acme", actor="guest")["actor_id"]
        # Escaped JSON is larger than the ordinary 8 MiB signed reply.
        body = '"' * ((4 << 20) + 1024)
        large = self.call("send", "--to", guest, "--tldr", "large", actor="owner", data=body)
        events = []
        for _ in range(3):
            events = self.ssh_cli(home, "feed", "poll", "--in", "acme", "--wait", "0",
                                  actor="guest")["events"]
            if events:
                break
        self.assertEqual([e["id"] for e in events], [large["id"]])
        self.assertEqual(self.ssh_cli(home, "feed", "show", "1", actor="guest")["body"], body)
        self.assertEqual(len(shim.calls()), 1)
        self.assert_ssh_clean(home, shim)

    def test_ssh_guides_are_discoverable(self):
        def local(binary, *args):
            return subprocess.run([BIN / binary, *args], env={"PATH": os.environ["PATH"]},
                                  capture_output=True, text=True, check=True,
                                  timeout=10).stdout

        root = local("tingd", "skill")
        self.assertIn("tingd skill federation", root)
        guide = local("tingd", "skill", "federation")
        for text in ("ssh://", "peer-stdio", "--ssh-peer", "ForceCommand"):
            self.assertIn(text, guide)
        for query in ("SSH", "federation", "ssh-peer peer-stdio ForceCommand"):
            found = json.loads(local("tingd", "skill", "--find", query, "--json"))
            self.assertEqual(found["items"][0]["topic"], "federation")
        self.assertIn("--ssh-peer", local("tingd", "--help"))
        tings = local("ting", "skill", "tings")
        self.assertIn("ssh://", tings)
        topics = [i["topic"] for i in json.loads(local(
            "ting", "skill", "--find", "link a ting over ssh", "--json"))["items"][:3]]
        self.assertIn("tings", topics)
        self.assertIn("ssh://", local("ting", "link", "--help"))

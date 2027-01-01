"""Isolated restart, fault-proxy, and continuation regression tests for `ting connect` (PR 1).

All tests run against disposable loopback `tingd` instances, private config/data
directories, fake local Spinor/OpenCode harnesses, and a Host-preserving TCP/HTTP
fault proxy. No live server or real harness is ever touched.
"""

import base64
import contextlib
import http.client
import http.server
import json
import os
import secrets
import select
import signal
import socket
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("TING_BIN", ROOT / "target/debug"))
ENV = {"PATH": os.environ["PATH"]}


def _stop(proc):
    if proc is None:
        return
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=4)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    for pipe in (proc.stdin, proc.stdout, proc.stderr):
        if pipe is not None:
            try:
                pipe.close()
            except OSError:
                pass


def _read_line(pipe, timeout=10.0):
    end = time.monotonic() + timeout
    buf = bytearray()
    while time.monotonic() < end:
        r, _, _ = select.select([pipe], [], [], max(0.05, end - time.monotonic()))
        if not r:
            continue
        ch = pipe.read(1)
        if not ch:
            break
        buf.extend(ch)
        if ch == b"\n":
            break
    return buf.decode("utf-8", errors="replace")


def _wait_until(predicate, timeout=10.0, step=0.05, msg="condition timed out"):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        val = predicate()
        if val:
            return val
        time.sleep(step)
    raise AssertionError(msg)


class FakeSpinorSocket:
    """Minimal local Unix socket implementing Spinor's JSON-RPC message.send receipt."""

    def __init__(self, path):
        self.path = str(path)
        self.token = "spinor-test-tok"
        self.messages = []
        self.connections = 0
        self.fail_next = 0
        self.fail_always = False
        self.trickle_substring = None
        self.trickle_interval = 0.15
        self.trickle_on_accept = None
        self.trickle_started = threading.Event()
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.bind(self.path)
        self._sock.listen(16)
        self._sock.settimeout(0.1)
        self._thread = threading.Thread(target=self._serve, daemon=True)
        self._thread.start()

    def _serve(self):
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with self._lock:
                self.connections += 1
            t = threading.Thread(target=self._handle_and_close, args=(conn,), daemon=True)
            t.start()

    def _handle_and_close(self, conn):
        try:
            self._handle(conn)
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def _handle(self, conn):
        conn.settimeout(2.0)
        fp = conn.makefile("rwb", buffering=0)
        raw_auth = fp.readline()
        if not raw_auth:
            return
        auth = json.loads(raw_auth.decode())
        if auth.get("type") != "auth" or auth.get("token") != self.token:
            return
        raw_req = fp.readline()
        if not raw_req:
            return
        req = json.loads(raw_req.decode())
        with self._lock:
            should_fail = self.fail_always or self.fail_next > 0
            if self.fail_next > 0:
                self.fail_next -= 1
            if should_fail:
                reply = {
                    "jsonrpc": "2.0",
                    "id": req.get("id", 1),
                    "error": {"code": -32000, "message": "injected adapter failure"},
                }
                fp.write((json.dumps(reply) + "\n").encode())
                return
            params = req.get("params", {})
            body = params.get("body", "")
            trickle = (
                self.trickle_substring is not None and self.trickle_substring in body
            )
            trickle_interval = self.trickle_interval
            trickle_cb = self.trickle_on_accept if trickle else None
            if trickle:
                # One-shot trickle per arming unless caller re-arms it.
                self.trickle_substring = None
            self.messages.append(
                {
                    "request_id": params.get("request_id"),
                    "body": body,
                    "at": time.monotonic(),
                }
            )
            msg_id = f"m-{len(self.messages)}"
        if trickle:
            self.trickle_started.set()
            if trickle_cb is not None:
                trickle_cb()
            # Trickle partial bytes without completing a JSON-RPC receipt line.
            for _ in range(40):
                if self._stop.is_set():
                    break
                try:
                    fp.write(b"{")
                except OSError:
                    break
                time.sleep(trickle_interval)
            return
        reply = {
            "jsonrpc": "2.0",
            "id": req.get("id", 1),
            "result": {"message_id": msg_id},
        }
        fp.write((json.dumps(reply) + "\n").encode())

    def count(self):
        with self._lock:
            return len(self.messages)

    def snapshot(self):
        with self._lock:
            return list(self.messages)

    def close(self):
        self._stop.set()
        try:
            self._sock.close()
        except OSError:
            pass
        self._thread.join(timeout=2)
        try:
            os.unlink(self.path)
        except OSError:
            pass


class FaultProxy:
    """Host-preserving HTTP/1.1 fault-injecting reverse proxy for loopback tingd.

    Preserves the incoming `Host` header verbatim so RFC 9421 `@authority`
    signatures remain valid when forwarded to `tingd`.
    """

    def __init__(self, upstream_host, upstream_port):
        self.upstream_host = upstream_host
        self.upstream_port = upstream_port
        self._lock = threading.RLock()
        self.rules = []  # list of callables(method, path, body) -> action or None
        self.log = []  # list of (method, path, status_or_action)
        self.sig_inputs = []  # list of (method, path, signature_input)
        self.captured_requests = []  # list of dicts with method, path, body, headers
        self.strip_brief_resume = False
        self.keep_alive = False
        self._hang_events = []

        proxy = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt, *args):
                pass

            def _read_chunked(self):
                out = bytearray()
                while True:
                    line = self.rfile.readline()
                    if not line:
                        break
                    size_str = line.split(b";", 1)[0].strip()
                    if not size_str:
                        break
                    size = int(size_str, 16)
                    if size == 0:
                        while True:
                            trailer = self.rfile.readline()
                            if not trailer or trailer in (b"\r\n", b"\n"):
                                break
                        break
                    out.extend(self.rfile.read(size))
                    self.rfile.read(2)  # CRLF
                return bytes(out)

            def _dispatch(self):
                if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
                    body = self._read_chunked()
                else:
                    length = int(self.headers.get("Content-Length", "0") or "0")
                    body = self.rfile.read(length) if length > 0 else b""
                with proxy._lock:
                    proxy.sig_inputs.append(
                        (self.command, self.path, self.headers.get("Signature-Input", ""))
                    )
                    proxy.captured_requests.append(
                        {
                            "method": self.command,
                            "path": self.path,
                            "body": body,
                            "headers": {k.lower(): v for k, v in self.headers.items()},
                        }
                    )
                action = proxy._match_rule(self.command, self.path, body)
                if action is not None:
                    kind = action["kind"]
                    proxy._record(self.command, self.path, kind)
                    if kind == "status":
                        delay = action.get("delay", 0)
                        if delay > 0:
                            time.sleep(delay)
                        payload = action.get("body", b"")
                        if isinstance(payload, str):
                            payload = payload.encode()
                        self.send_response(action["code"])
                        for k, v in action.get("headers", {}).items():
                            self.send_header(k, v)
                        self.send_header("Content-Length", str(len(payload)))
                        self.send_header("Connection", "close")
                        self.end_headers()
                        if payload:
                            self.wfile.write(payload)
                        self.close_connection = True
                        return
                    if kind == "drop_before":
                        self.close_connection = True
                        return
                    if kind == "truncated_json":
                        chunk = b'{"events":[{"ordinal":1'
                        self.send_response(200)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(chunk) + 200))
                        self.send_header("Connection", "close")
                        self.end_headers()
                        self.wfile.write(chunk)
                        self.wfile.flush()
                        self.close_connection = True
                        return
                    if kind == "hang":
                        ev = threading.Event()
                        proxy._register_hang(ev)
                        ev.wait(timeout=action.get("seconds", 30.0))
                        self.close_connection = True
                        return
                    if kind == "forward_then_drop":
                        self._forward(body, drop_reply=True, on_forwarded=action.get("on_forwarded"))
                        return
                    if kind == "forward_then_status":
                        self._forward(
                            body,
                            override_status=action["code"],
                            override_body=action.get("body", b""),
                            on_forwarded=action.get("on_forwarded"),
                        )
                        return

                self._forward(body)

            def _forward(
                self,
                body,
                drop_reply=False,
                override_status=None,
                override_body=b"",
                on_forwarded=None,
            ):
                host, port = proxy.upstream()
                conn = http.client.HTTPConnection(host, port, timeout=25)
                try:
                    # Preserve every incoming header verbatim (including Host) for RFC 9421.
                    hdrs = {}
                    for k, v in self.headers.items():
                        if k.lower() in (
                            "connection",
                            "keep-alive",
                            "proxy-connection",
                            "transfer-encoding",
                            "content-length",
                        ):
                            continue
                        hdrs[k] = v
                    if body:
                        hdrs["Content-Length"] = str(len(body))
                    hdrs["Connection"] = "close"
                    conn.putrequest(
                        self.command,
                        self.path,
                        skip_host=True,
                        skip_accept_encoding=True,
                    )
                    for k, v in hdrs.items():
                        conn.putheader(k, v)
                    conn.endheaders(body if body else None)
                    resp = conn.getresponse()
                    raw = resp.read()
                    status = resp.status
                    resp_headers = resp.getheaders()
                except OSError:
                    self.send_response(502)
                    msg = b"Bad Gateway"
                    self.send_header("Content-Length", str(len(msg)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    self.wfile.write(msg)
                    self.close_connection = True
                    proxy._record(self.command, self.path, "upstream_502")
                    return
                finally:
                    conn.close()

                if on_forwarded is not None:
                    on_forwarded(status, raw)

                if drop_reply:
                    self.close_connection = True
                    return
                if override_status is not None:
                    payload = (
                        override_body.encode()
                        if isinstance(override_body, str)
                        else override_body
                    )
                    self.send_response(override_status)
                    self.send_header("Content-Length", str(len(payload)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    if payload:
                        self.wfile.write(payload)
                    self.close_connection = True
                    return

                if proxy.strip_brief_resume and status == 200 and raw:
                    try:
                        parsed = json.loads(raw.decode())
                        if isinstance(parsed, dict) and "brief_resume" in parsed:
                            del parsed["brief_resume"]
                            raw = json.dumps(parsed).encode()
                    except Exception:
                        pass

                proxy._record(self.command, self.path, status)
                self.send_response(status)
                for k, v in resp_headers:
                    if k.lower() in (
                        "content-length",
                        "transfer-encoding",
                        "connection",
                    ):
                        continue
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(raw)))
                if proxy.keep_alive:
                    self.send_header("Connection", "keep-alive")
                    self.close_connection = False
                else:
                    self.send_header("Connection", "close")
                    self.close_connection = True
                self.end_headers()
                if raw:
                    self.wfile.write(raw)

            do_GET = _dispatch
            do_POST = _dispatch
            do_PUT = _dispatch
            do_PATCH = _dispatch
            do_DELETE = _dispatch
            do_HEAD = _dispatch

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._server.daemon_threads = True
        self.port = self._server.server_address[1]
        self.url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def upstream(self):
        with self._lock:
            return self.upstream_host, self.upstream_port

    def set_upstream(self, host, port):
        with self._lock:
            self.upstream_host = host
            self.upstream_port = port

    def add_rule(self, fn):
        with self._lock:
            self.rules.append(fn)

    def clear_rules(self):
        with self._lock:
            self.rules.clear()

    def _match_rule(self, method, path, body):
        with self._lock:
            for fn in list(self.rules):
                res = fn(method, path, body)
                if res is not None:
                    return res
            return None

    def _record(self, method, path, outcome):
        with self._lock:
            self.log.append((method, path, outcome))

    def _register_hang(self, ev):
        with self._lock:
            self._hang_events.append(ev)

    def release_hangs(self):
        with self._lock:
            for ev in self._hang_events:
                ev.set()
            self._hang_events.clear()

    def close(self):
        self.release_hangs()
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=2)


class StderrCollector:
    """Continuously drain a subprocess stderr pipe so it never blocks."""

    def __init__(self, pipe):
        self._pipe = pipe
        self._lock = threading.Lock()
        self._buf = bytearray()
        self._thread = threading.Thread(target=self._drain, daemon=True)
        self._thread.start()

    def _drain(self):
        while True:
            chunk = self._pipe.read(4096)
            if not chunk:
                break
            with self._lock:
                self._buf.extend(chunk)

    def text(self):
        with self._lock:
            return self._buf.decode("utf-8", errors="replace")

    def length(self):
        with self._lock:
            return len(self._buf)

    def join(self, timeout=2.0):
        self._thread.join(timeout=timeout)
        return self.text()


class ConnectRestarts(unittest.TestCase):
    def setUp(self):
        self._dir = tempfile.TemporaryDirectory()
        self.addCleanup(self._dir.cleanup)
        self.tmp = Path(self._dir.name)
        self.data_dir = self.tmp / "data"
        self.data_dir.mkdir()
        self.admin_token = secrets.token_hex(32)
        self.server = None
        self.server_addr = None
        self.start_daemon("127.0.0.1:0")
        host, port = self.server_addr.split(":")
        self.proxy = FaultProxy(host, int(port))
        self.addCleanup(self.proxy.close)

        self.direct_env = dict(
            ENV,
            TING_URL=f"http://{self.server_addr}",
            TING_CONFIG_DIR=str(self.tmp / "admin_cfg"),
            TING_ADMIN_TOKEN=self.admin_token,
        )
        minted = self.cli("token", "mint", "--label", "restart-test", env=self.direct_env)
        self.token = minted["token"]
        self.direct_env["TING_TOKEN"] = self.token

        self.ting1 = self.cli(
            "create",
            "--title",
            "Alpha",
            "--welcome",
            "Welcome to Alpha",
            env=self.direct_env,
        )["id"]
        self.ting2 = self.cli(
            "create",
            "--title",
            "Beta",
            "--welcome",
            "Welcome to Beta",
            env=self.direct_env,
        )["id"]

        # Sender actor uses direct_env so fault proxy rules on the connector never affect it.
        self.sender_env = dict(
            ENV,
            TING_URL=f"http://{self.server_addr}",
            TING_CONFIG_DIR=str(self.tmp / "sender_cfg"),
            TING_TOKEN=self.token,
            TING_IDENTITY="agent:sender",
        )
        self.sender_iam = self.cli(
            "iam", "--name", "Sender", "--kind", "agent", env=self.sender_env
        )["actor_id"]
        self.cli("join", self.ting1, env=self.sender_env)
        self.cli("join", self.ting2, env=self.sender_env)

    def start_daemon(self, addr, extra_env=None):
        env = dict(ENV, TING_ADMIN_TOKEN=self.admin_token)
        if extra_env:
            env.update({k: str(v) for k, v in extra_env.items()})
        proc = subprocess.Popen(
            [
                BIN / "tingd",
                "--data-dir",
                str(self.data_dir),
                "--listen",
                addr,
                "--idle-seconds",
                "1",
            ],
            env=env,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self.addCleanup(_stop, proc)
        ready = _read_line(proc.stderr)
        self.assertIn("listening on", ready, f"tingd failed to start: {ready}")
        url = ready.split()[-1]
        self.server_addr = url.split("//", 1)[1]
        self.server = proc
        if hasattr(self, "proxy") and self.proxy is not None:
            h, p = self.server_addr.split(":")
            self.proxy.set_upstream(h, int(p))
        if hasattr(self, "direct_env"):
            self.direct_env["TING_URL"] = f"http://{self.server_addr}"
        if hasattr(self, "sender_env"):
            self.sender_env["TING_URL"] = f"http://{self.server_addr}"

    def restart_daemon(self, downtime=0.25, extra_env=None):
        addr = self.server_addr
        _stop(self.server)
        self.server = None
        if downtime > 0:
            time.sleep(downtime)
        self.start_daemon(addr, extra_env=extra_env)

    def actor_delivered(self, iam):
        path = self.data_dir / "actors" / f"{iam}.sqlite"
        with contextlib.closing(sqlite3.connect(path)) as db:
            return db.execute("SELECT delivered FROM identity").fetchone()[0]

    def cli(self, *args, env, expect_error=None, data=None):
        p = subprocess.run(
            [BIN / "ting", "--json", *args],
            env=env,
            input=data,
            capture_output=True,
            text=True,
            timeout=20,
        )
        if expect_error is not None:
            self.assertNotEqual(p.returncode, 0, f"expected error, got stdout={p.stdout}")
            if isinstance(expect_error, str):
                self.assertIn(expect_error, p.stderr)
            return p
        self.assertEqual(p.returncode, 0, f"cmd={args} stderr={p.stderr}")
        return json.loads(p.stdout) if p.stdout.strip() else None

    def make_actor(self, name, tings=None, spinor=None, extra_env=None):
        cfg = self.tmp / f"cfg_{name}_{secrets.token_hex(3)}"
        env = dict(
            ENV,
            TING_URL=self.proxy.url,
            TING_CONFIG_DIR=str(cfg),
            TING_TOKEN=self.token,
        )
        if spinor is not None:
            env["SPINOR_SESSION_ID"] = f"s-{secrets.token_hex(6)}"
            env["SPINOR_MESSAGING_SOCKET"] = spinor.path
            env["SPINOR_MESSAGING_TOKEN"] = spinor.token
        elif not (extra_env and any(k.endswith("_SESSION_ID") for k in extra_env)):
            env["TING_IDENTITY"] = f"agent:{name}"
        if extra_env:
            env.update(extra_env)
        iam = self.cli("iam", "--name", name, "--kind", "agent", env=env)["actor_id"]
        for t in tings or []:
            self.cli("join", t, env=env)
        return iam, env

    def make_spinor(self, name="spinor"):
        sock = FakeSpinorSocket(self.tmp / f"{name}_{secrets.token_hex(3)}.sock")
        self.addCleanup(sock.close)
        return sock

    def start_connector(self, env, *extra_args, test_timings=None):
        cenv = dict(env)
        if test_timings:
            for k, v in test_timings.items():
                cenv[k] = str(v)
        proc = subprocess.Popen(
            [BIN / "ting", "connect", *extra_args],
            env=cenv,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self.addCleanup(_stop, proc)
        err = StderrCollector(proc.stderr)
        return proc, err

    def send_dm(self, ting_id, to_iam, tldr, body=None):
        args = ["send", "--in", ting_id, "--to", to_iam, "--tldr", tldr]
        if body is not None:
            args += ["--body", body]
        return self.cli(*args, env=self.sender_env)

    # --- Tests ---

    def test_error_formatting_no_empty_404_and_send_outcome_unknown(self):
        iam, env = self.make_actor("fmt", tings=[self.ting1])
        fast_env = dict(
            env,
            TING_TEST_ONE_SHOT_BUDGET_MS="400",
            TING_TEST_ONE_SHOT_BACKOFF_MS="50",
        )

        # Bare empty 404 on GET /v1/tings
        self.proxy.add_rule(lambda m, p, b: {"kind": "status", "code": 404, "body": b""})
        p = self.cli("list", env=fast_env, expect_error="HTTP 404 on GET /v1/tings (unrecognized response)")
        self.assertNotIn("HTTP 404  ", p.stderr)
        self.assertIn("TING_URL", p.stderr)

        # Bare plain-text 404 on `ting send` -> Outcome unknown, NOT `Not sent (HTTP 404 ): .`
        self.proxy.clear_rules()
        self.proxy.add_rule(
            lambda m, p, b: {"kind": "status", "code": 404, "body": b"404 page not found"}
        )
        p = self.cli(
            "send",
            "--in",
            self.ting1,
            "--to",
            self.sender_iam,
            "--tldr",
            "hello",
            env=fast_env,
            expect_error="Outcome unknown:",
        )
        self.assertIn(f"HTTP 404 on POST /v1/tings/{self.ting1}/messages (unrecognized response)", p.stderr)
        self.assertNotIn("Not sent (HTTP 404", p.stderr)
        self.assertNotIn("404 page not found", p.stderr)

        # Bare 404 on `ting status` AFTER a successful probe must propagate an error,
        # never print healthy identity-unavailable status.
        self.proxy.clear_rules()
        self.proxy.add_rule(
            lambda m, p, b: {"kind": "status", "code": 404, "body": b"404 page not found"}
            if p.startswith("/v1/status")
            else None
        )
        p = self.cli("status", env=fast_env, expect_error="HTTP 404 on GET /v1/status (unrecognized response)")
        self.assertEqual(p.stdout, "")

    def test_silent_restart_and_transient_faults(self):
        spinor = self.make_spinor("silent")
        iam, env = self.make_actor("silent", tings=[self.ting1], spinor=spinor)
        proc, err = self.start_connector(
            env,
            test_timings={"TING_TEST_BACKOFF_MS": 50},
        )
        _wait_until(lambda: spinor.count() == 1, msg="initial brief not delivered")
        self.assertIn("Ting connected", spinor.snapshot()[0]["body"])
        self.assertIn("Welcome to Alpha", spinor.snapshot()[0]["body"])

        # Let startup stderr settle, then record baseline.
        time.sleep(0.15)
        baseline_err = err.text()
        self.assertIn("Delivery     spinor", baseline_err)

        # 1. Inject bare plain-text 404, empty 404, 502, and truncated 200 JSON on events.
        faults = iter(
            [
                {"kind": "status", "code": 404, "body": b"not found"},
                {"kind": "status", "code": 404, "body": b""},
                {"kind": "status", "code": 502, "body": b"bad gateway"},
                {"kind": "truncated_json"},
            ]
        )

        def fault_rule(m, p, b):
            if p.startswith("/v1/connection/events"):
                return next(faults, None)
            return None

        self.proxy.add_rule(fault_rule)
        _wait_until(
            lambda: any(x[2] == "truncated_json" for x in self.proxy.log),
            msg="proxy faults were not exercised",
        )
        time.sleep(0.3)
        self.proxy.clear_rules()

        # 2. SIGTERM and restart tingd on the same data directory and port.
        self.restart_daemon(downtime=0.25)

        # Wait for at least two healthy polls on the restarted daemon.
        before_polls = len(self.proxy.log)
        _wait_until(
            lambda: sum(
                1
                for m, p, st in self.proxy.log[before_polls:]
                if p.startswith("/v1/connection/events") and st == 200
            )
            >= 2,
            msg="connector did not resume healthy polling after restart",
        )

        # 3. Force a stale-lease replacement on the SAME live tingd (no daemon restart),
        #    exercising same-instance continuation without a restart.
        stale_injected = {"done": False}

        def inject_stale_once(m, p, b):
            if p.startswith("/v1/connection/events") and not stale_injected["done"]:
                stale_injected["done"] = True
                return {
                    "kind": "status",
                    "code": 409,
                    "headers": {"Content-Type": "application/json"},
                    "body": json.dumps(
                        {"error": "stale_lease", "message": "Connection lease expired"}
                    ),
                }
            return None

        before_expire = len(self.proxy.log)
        self.proxy.add_rule(inject_stale_once)
        _wait_until(
            lambda: stale_injected["done"]
            and any(
                p == "/v1/connect" and st == 200
                for _, p, st in self.proxy.log[before_expire:]
            )
            and sum(
                1
                for _, p, st in self.proxy.log[before_expire:]
                if p.startswith("/v1/connection/events") and st == 200
            )
            >= 2,
            msg="connector did not silently recover from stale_lease without restart",
        )
        self.proxy.clear_rules()

        # Assert complete silence: alive, zero new stderr, zero new harness messages!
        self.assertIsNone(proc.poll(), f"connector exited unexpectedly: {err.text()}")
        self.assertEqual(err.text(), baseline_err, f"unexpected stderr: {err.text()[len(baseline_err):]!r}")
        self.assertEqual(spinor.count(), 1, f"unexpected harness messages: {spinor.snapshot()}")

        # 4. Now send one real DM and assert exactly one new harness handoff.
        self.send_dm(self.ting1, iam, "real dm after restart")
        _wait_until(lambda: spinor.count() == 2, msg="post-restart DM not delivered")
        dm_body = spinor.snapshot()[1]["body"]
        self.assertIn("real dm after restart", dm_body)
        self.assertNotIn("Ting connected", dm_body)
        self.assertEqual(err.text(), baseline_err)

    def test_long_outage_notices_and_failed_notice_adapter(self):
        spinor = self.make_spinor("outage")
        iam, env = self.make_actor("outage", tings=[self.ting1], spinor=spinor)
        proc, err = self.start_connector(
            env,
            test_timings={
                "TING_TEST_BACKOFF_MS": 50,
                "TING_TEST_OUTAGE_MS": 500,
                "TING_TEST_PROBATION_MS": 350,
                "TING_TEST_RENEW_MS": 150,
            },
        )
        _wait_until(lambda: spinor.count() == 1, msg="initial brief missing")
        time.sleep(0.1)
        baseline_err = err.text()

        # Force bare 404 outage past 500ms threshold.
        self.proxy.add_rule(lambda m, p, b: {"kind": "status", "code": 404, "body": b""})
        _wait_until(
            lambda: "Ting unreachable for 2 minutes" in err.text() and spinor.count() == 2,
            timeout=5.0,
            msg=f"unreachable notice missing; stderr={err.text()!r}, msgs={spinor.snapshot()}",
        )
        # Keep failing for another 400ms to confirm notice is emitted ONCE, not per attempt.
        time.sleep(0.4)
        self.assertEqual(err.text().count("Ting unreachable for 2 minutes"), 1)
        self.assertIn("Check TING_URL / endpoint", err.text())
        self.assertEqual(spinor.count(), 2)
        self.assertIn("Ting unreachable for 2 minutes", spinor.snapshot()[1]["body"])
        self.assertNotEqual(
            spinor.snapshot()[0]["request_id"], spinor.snapshot()[1]["request_id"]
        )

        # Restore server and wait for probation + renewal -> exactly one recovery notice.
        self.proxy.clear_rules()
        _wait_until(
            lambda: "Ting reconnected." in err.text() and spinor.count() == 3,
            timeout=5.0,
            msg=f"recovery notice missing; stderr={err.text()!r}, msgs={spinor.snapshot()}",
        )
        time.sleep(0.3)
        self.assertEqual(err.text().count("Ting reconnected."), 1)
        self.assertEqual(spinor.count(), 3)
        self.assertEqual(spinor.snapshot()[2]["body"], "Ting reconnected.")

        # Second outage where the Spinor adapter itself rejects the notice:
        # connector must NOT wedge, must emit stderr notice, recover, and deliver a real DM.
        spinor.fail_always = True
        self.proxy.add_rule(lambda m, p, b: {"kind": "status", "code": 502, "body": b""})
        _wait_until(
            lambda: err.text().count("Ting unreachable for 2 minutes") == 2,
            timeout=5.0,
            msg=f"second unreachable notice missing; stderr={err.text()!r}",
        )
        self.proxy.clear_rules()
        _wait_until(
            lambda: err.text().count("Ting reconnected.") == 2,
            timeout=5.0,
            msg=f"second recovery notice missing; stderr={err.text()!r}",
        )
        spinor.fail_always = False
        self.send_dm(self.ting1, iam, "after failed notice adapter")
        _wait_until(
            lambda: any("after failed notice adapter" in m["body"] for m in spinor.snapshot()),
            timeout=5.0,
            msg="DM after failed notice adapter not delivered",
        )
        self.assertIsNone(proc.poll())
        self.assertNotEqual(err.text(), baseline_err)

    def test_lost_first_poll_still_delivers_orientation(self):
        # Case 1: Lost first poll while lease stays alive (reuses request=R).
        spinor1 = self.make_spinor("lostfirst1")
        _, env1 = self.make_actor("lostfirst1", tings=[self.ting1], spinor=spinor1)
        dropped = {"done": False}

        def drop_first(m, p, b):
            if p.startswith("/v1/connection/events") and not dropped["done"]:
                dropped["done"] = True
                return {"kind": "forward_then_drop"}
            return None

        self.proxy.add_rule(drop_first)
        proc1, _ = self.start_connector(
            env1, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: spinor1.count() == 1, msg="initial brief lost on first poll drop")
        self.assertIn("Ting connected", spinor1.snapshot()[0]["body"])
        self.assertIn("Welcome to Alpha", spinor1.snapshot()[0]["body"])
        _stop(proc1)
        self.proxy.clear_rules()

        # Case 2: Lost first poll (confirmed upstream 200) AND tingd restarts before retry
        # (fresh lease must still deliver full initial orientation).
        spinor2 = self.make_spinor("lostfirst2")
        _, env2 = self.make_actor("lostfirst2", tings=[self.ting1], spinor=spinor2)
        first_seen = threading.Event()
        first_ok = {"status": None}
        restart_done = threading.Event()
        restart_err = []

        def do_restart():
            try:
                self.restart_daemon(downtime=0.15)
            except BaseException as exc:
                restart_err.append(exc)
            finally:
                restart_done.set()

        restart_thread = threading.Thread(target=do_restart, daemon=True)

        def on_first_forwarded(st, raw):
            first_ok["status"] = st
            restart_thread.start()

        def drop_and_restart(m, p, b):
            if p.startswith("/v1/connection/events") and not first_seen.is_set():
                first_seen.set()
                return {
                    "kind": "forward_then_drop",
                    "on_forwarded": on_first_forwarded,
                }
            if first_seen.is_set() and not restart_done.is_set():
                return {"kind": "status", "code": 502, "body": b""}
            return None

        self.proxy.add_rule(drop_and_restart)
        proc2, _ = self.start_connector(
            env2, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(restart_done.is_set, timeout=10.0, msg="restart did not finish")
        restart_thread.join(timeout=5.0)
        self.assertFalse(restart_err, f"restart thread failed: {restart_err}")
        self.assertEqual(first_ok["status"], 200, "first poll must have returned upstream 200 before restart")
        self.proxy.clear_rules()
        _wait_until(lambda: spinor2.count() == 1, msg="initial brief lost across restart")
        self.assertIn("Ting connected", spinor2.snapshot()[0]["body"])
        self.assertIn("Welcome to Alpha", spinor2.snapshot()[0]["body"])
        self.assertEqual(spinor2.count(), 1)
        _stop(proc2)

    def test_lost_ack_before_and_after_daemon_with_later_dm_and_join(self):
        # --- Subcase A: Lost ack BEFORE forwarding to daemon + restart + later DM + new join ---
        spinor = self.make_spinor("lostack_before")
        iam, env = self.make_actor("lostack_before", tings=[self.ting1], spinor=spinor)
        proc, err = self.start_connector(
            env, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: spinor.count() == 1, msg="initial brief missing")
        baseline_err = err.text()

        ack_hit = threading.Event()
        hold_reconnect = threading.Event()

        def intercept_ack_before(m, p, b):
            if p.startswith("/v1/connection/delivered") and not ack_hit.is_set():
                ack_hit.set()
                return {"kind": "drop_before"}
            if (
                ack_hit.is_set()
                and not hold_reconnect.is_set()
                and (p.startswith("/v1/connect") or p.startswith("/v1/connection"))
            ):
                return {"kind": "status", "code": 502, "body": b""}
            return None

        self.proxy.add_rule(intercept_ack_before)
        self.send_dm(self.ting1, iam, "dm-one-unacked")
        _wait_until(lambda: spinor.count() == 2 and ack_hit.is_set(), msg="dm-one not handed off")

        # While ack never reached tingd: restart tingd (with controlled 700ms cooldown
        # so we can assert cooldown holds dm-two back initially and then dispatches it),
        # join ting2, and send dm-two!
        self.restart_daemon(downtime=0.15, extra_env={"TING_TEST_BRIEF_COOLDOWN_MS": 700})
        self.cli("join", self.ting2, env=env)
        self.send_dm(self.ting1, iam, "dm-two-after-restart")

        # Release proxy: reconciliation confirms dm-one (advancing durable cursor to 1
        # and starting ordinary cooldown), and ting2's join orientation arrives
        # immediately while dm-two waits for cooldown (preserving the batching contract).
        self.proxy.clear_rules()
        hold_reconnect.set()
        _wait_until(
            lambda: any("Welcome to Beta" in m["body"] for m in spinor.snapshot()),
            timeout=10.0,
            msg="ting2 join orientation missing after lost-ack reconciliation",
        )
        _wait_until(
            lambda: self.actor_delivered(iam) == 1,
            timeout=5.0,
            msg="durable actor cursor did not advance to 1 on reconciliation",
        )
        # Ordinary cooldown holds dm-two back immediately after first acceptance of dm-one.
        self.assertFalse(
            any("dm-two-after-restart" in m["body"] for m in spinor.snapshot()),
            "dm-two bypassed ordinary cooldown after first durable confirmation",
        )
        # Once the controlled cooldown window elapses, dm-two delivers automatically.
        _wait_until(
            lambda: any("dm-two-after-restart" in m["body"] for m in spinor.snapshot()),
            timeout=10.0,
            msg="dm-two-after-restart not delivered after cooldown elapsed",
        )
        # Verify dm-one was handed off ONLY ONCE (never duplicated by re-offer!).
        dm1_hits = sum(1 for m in spinor.snapshot() if "dm-one-unacked" in m["body"])
        self.assertEqual(dm1_hits, 1, f"dm-one duplicated: {spinor.snapshot()}")
        # Verify durable SQLite cursor advanced past dm-one and dm-two.
        _wait_until(
            lambda: self.actor_delivered(iam) == 2,
            timeout=5.0,
            msg="durable actor cursor did not advance to 2 after dm-two",
        )
        status_after = self.cli("status", env=env)
        self.assertTrue(any(j["id"] == self.ting2 for j in status_after["joined"]))
        self.assertEqual(err.text(), baseline_err)
        _stop(proc)

        # --- Subcase B: Lost ack AFTER forwarding to daemon + restart + later DM ---
        spinor2 = self.make_spinor("lostack_after")
        iam2, env2 = self.make_actor("lostack_after", tings=[self.ting1], spinor=spinor2)
        proc2, err2 = self.start_connector(
            env2, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: spinor2.count() == 1, msg="initial brief missing (subcase B)")
        baseline_err2 = err2.text()

        forwarded = threading.Event()
        release2 = threading.Event()

        def intercept_ack_after(m, p, b):
            if p.startswith("/v1/connection/delivered") and not forwarded.is_set():
                return {
                    "kind": "forward_then_drop",
                    "on_forwarded": lambda st, raw: forwarded.set(),
                }
            if (
                forwarded.is_set()
                and not release2.is_set()
                and (p.startswith("/v1/connect") or p.startswith("/v1/connection"))
            ):
                return {"kind": "status", "code": 502, "body": b""}
            return None

        self.proxy.add_rule(intercept_ack_after)
        self.send_dm(self.ting1, iam2, "dm-three-committed")
        _wait_until(
            lambda: spinor2.count() == 2 and forwarded.is_set(),
            msg="dm-three ack not forwarded",
        )
        self.restart_daemon(downtime=0.15)
        self.send_dm(self.ting1, iam2, "dm-four-suffix")
        self.proxy.clear_rules()
        release2.set()

        _wait_until(
            lambda: any("dm-four-suffix" in m["body"] for m in spinor2.snapshot()),
            timeout=10.0,
            msg=f"dm-four not delivered: {spinor2.snapshot()}",
        )
        dm3_hits = sum(1 for m in spinor2.snapshot() if "dm-three-committed" in m["body"])
        self.assertEqual(dm3_hits, 1, f"dm-three duplicated: {spinor2.snapshot()}")
        _wait_until(
            lambda: self.actor_delivered(iam2) == 2,
            timeout=5.0,
            msg="durable actor cursor did not advance to 2 in subcase B",
        )
        self.assertEqual(err2.text(), baseline_err2)
        _stop(proc2)

    def test_failed_adapter_retries_and_reauthorizes_on_restart(self):
        spinor = self.make_spinor("badadapter")
        iam, env = self.make_actor("badadapter", tings=[self.ting1], spinor=spinor)
        proc, err = self.start_connector(
            env, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: spinor.count() == 1, msg="initial brief missing")

        # Make Spinor reject the next DM; restart daemon while adapter is failing.
        spinor.fail_always = True
        self.send_dm(self.ting1, iam, "must-not-be-lost")
        _wait_until(
            lambda: "spinor delivery failed" in err.text(),
            timeout=5.0,
            msg=f"expected adapter retry diagnostic, stderr={err.text()!r}",
        )
        self.restart_daemon(downtime=0.15)
        spinor.fail_always = False

        _wait_until(
            lambda: any("must-not-be-lost" in m["body"] for m in spinor.snapshot()),
            timeout=10.0,
            msg=f"DM lost after adapter failure + restart: {spinor.snapshot()}",
        )
        _stop(proc)

    def test_continuation_semantics_and_mixed_version(self):
        # 1. Empty joined set stays silent across restart.
        sp_empty = self.make_spinor("emptyjoin")
        iam_empty, env_empty = self.make_actor("emptyjoin", tings=[], spinor=sp_empty)
        p_empty, err_empty = self.start_connector(
            env_empty, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: sp_empty.count() == 1)
        self.assertIn("No tings joined", sp_empty.snapshot()[0]["body"])
        base_err = err_empty.text()
        self.restart_daemon(downtime=0.15)
        before = len(self.proxy.log)
        _wait_until(
            lambda: sum(
                1
                for _, p, st in self.proxy.log[before:]
                if p.startswith("/v1/connection/events") and st == 200
            )
            >= 2
        )
        self.assertEqual(sp_empty.count(), 1)
        self.assertEqual(err_empty.text(), base_err)
        _stop(p_empty)

        # 2. Leave + rejoin (changed epoch) triggers `Ting joined` after restart,
        #    and workflow assignment change is delivered without repeating Alpha welcome.
        sp = self.make_spinor("epochs")
        iam, env = self.make_actor("epochs", tings=[self.ting1], spinor=sp)
        p, _ = self.start_connector(env, test_timings={"TING_TEST_BACKOFF_MS": 50})
        _wait_until(lambda: sp.count() == 1)

        # Restart while leaving and rejoining ting1 (epoch rotates) and starting a workflow assigned to iam.
        self.proxy.add_rule(
            lambda m, path, b: {"kind": "status", "code": 502, "body": b""}
            if path.startswith("/v1/connect") or path.startswith("/v1/connection")
            else None
        )
        self.restart_daemon(downtime=0.1)
        self.cli("leave", self.ting1, env=env)
        self.cli("join", self.ting1, env=env)
        self.cli(
            "workflow",
            "create",
            "/task.md",
            "--in",
            self.ting1,
            "--assign",
            iam,
            env=self.sender_env,
            data="Check restart",
        )
        self.proxy.clear_rules()

        _wait_until(
            lambda: any(
                "Ting joined" in m["body"] and "Welcome to Alpha" in m["body"]
                for m in sp.snapshot()[1:]
            )
            and any("/task.md" in m["body"] for m in sp.snapshot()[1:]),
            timeout=10.0,
            msg=f"expected rejoin orientation and task: {sp.snapshot()}",
        )
        _stop(p)

        # 3. Fresh process gets a fresh full `Ting connected` introduction.
        sp_fresh = self.make_spinor("fresh")
        env_fresh = dict(
            env,
            SPINOR_MESSAGING_SOCKET=sp_fresh.path,
            SPINOR_MESSAGING_TOKEN=sp_fresh.token,
        )
        p_fresh, _ = self.start_connector(env_fresh)
        _wait_until(lambda: sp_fresh.count() == 1)
        self.assertIn("Ting connected", sp_fresh.snapshot()[0]["body"])
        _stop(p_fresh)

        # 4. Mixed-version fallback: strip `brief_resume` to simulate legacy server.
        sp_leg = self.make_spinor("legacy")
        _, env_leg = self.make_actor("legacy", tings=[self.ting1], spinor=sp_leg)
        self.proxy.strip_brief_resume = True
        self.addCleanup(setattr, self.proxy, "strip_brief_resume", False)
        p_leg, err_leg = self.start_connector(
            env_leg, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: sp_leg.count() == 1)
        leg_err = err_leg.text()
        self.restart_daemon(downtime=0.15)
        # Legacy server has no continuation, so client reconnects, keeps stderr silent,
        # and does NOT suppress the legacy brief.
        _wait_until(lambda: sp_leg.count() == 2, timeout=10.0)
        self.assertIn("Ting connected", sp_leg.snapshot()[1]["body"])
        self.assertEqual(err_leg.text(), leg_err)
        _stop(p_leg)
        self.proxy.strip_brief_resume = False

        # 5. Restricted visibility token: only authorized joins appear in orientation and stay silent on restart.
        sp_res = self.make_spinor("restricted")
        iam_res, env_res = self.make_actor(
            "restricted", tings=[self.ting1, self.ting2], spinor=sp_res
        )
        manifest = json.dumps(
            {
                "identity": "*",
                "tings": [self.ting1],
                "actions": ["resource.read"],
            }
        )
        h, p = self.server_addr.split(":")
        conn = http.client.HTTPConnection(h, int(p), timeout=10)
        conn.request(
            "POST",
            "/v1/tokens/restrict",
            body=manifest.encode(),
            headers={
                "Authorization": f"Bearer {self.token}",
                "Content-Type": "application/json",
            },
        )
        r = conn.getresponse()
        raw_res = r.read()
        conn.close()
        self.assertEqual(r.status, 200, raw_res.decode())
        restricted_tok = json.loads(raw_res.decode())["token"]
        env_res_tok = dict(env_res, TING_TOKEN=restricted_tok)
        p_res, err_res = self.start_connector(
            env_res_tok, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: sp_res.count() == 1)
        self.assertIn("Welcome to Alpha", sp_res.snapshot()[0]["body"])
        self.assertNotIn("Welcome to Beta", sp_res.snapshot()[0]["body"])
        res_err = err_res.text()
        self.restart_daemon(downtime=0.15)
        before_res = len(self.proxy.log)
        _wait_until(
            lambda: sum(
                1
                for _, p, st in self.proxy.log[before_res:]
                if p.startswith("/v1/connection/events") and st == 200
            )
            >= 2
        )
        self.assertEqual(sp_res.count(), 1)
        self.assertEqual(err_res.text(), res_err)
        _stop(p_res)

        # 6. Archiving a ting stops new welcomes across restart while preserving routed copies.
        arch_ting = self.cli(
            "create",
            "--title",
            "ArchiveMe",
            "--welcome",
            "Welcome to ArchiveMe",
            env=self.direct_env,
        )["id"]
        self.cli("join", arch_ting, env=self.sender_env)
        sp_arch = self.make_spinor("archive")
        iam_arch, env_arch = self.make_actor("archive", tings=[arch_ting], spinor=sp_arch)
        p_arch, err_arch = self.start_connector(
            env_arch, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: sp_arch.count() == 1)
        self.assertIn("Welcome to ArchiveMe", sp_arch.snapshot()[0]["body"])
        arch_err = err_arch.text()
        self.proxy.add_rule(
            lambda m, path, b: {"kind": "status", "code": 502, "body": b""}
            if path.startswith("/v1/connect") or path.startswith("/v1/connection")
            else None
        )
        self.send_dm(arch_ting, iam_arch, "dm-before-archive")
        self.cli("archive", arch_ting, env=self.direct_env)
        self.restart_daemon(downtime=0.1)
        self.proxy.clear_rules()
        _wait_until(
            lambda: any("dm-before-archive" in m["body"] for m in sp_arch.snapshot()[1:]),
            timeout=10.0,
            msg=f"routed copy from archived ting missing: {sp_arch.snapshot()}",
        )
        self.assertFalse(
            any("Welcome to ArchiveMe" in m["body"] for m in sp_arch.snapshot()[1:])
        )
        self.assertEqual(err_arch.text(), arch_err)
        _stop(p_arch)

        # 7. Assignment-only workflow handoff and completion across restart with UNCHANGED joins
        #    delivers live task deltas without repeating ting welcomes.
        sp_wf = self.make_spinor("wf_delta")
        iam_wf, env_wf = self.make_actor("wf_delta", tings=[self.ting1], spinor=sp_wf)
        p_wf, err_wf = self.start_connector(
            env_wf, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: sp_wf.count() == 1)
        wf_err = err_wf.text()
        self.proxy.add_rule(
            lambda m, path, b: {"kind": "status", "code": 502, "body": b""}
            if path.startswith("/v1/connect") or path.startswith("/v1/connection")
            else None
        )
        self.restart_daemon(downtime=0.1)
        wf = self.cli(
            "workflow",
            "create",
            "/delta-task.md",
            "--in",
            self.ting1,
            "--assign",
            iam_wf,
            env=self.sender_env,
            data="Delta assignment",
        )
        self.proxy.clear_rules()
        _wait_until(
            lambda: any("/delta-task.md" in m["body"] for m in sp_wf.snapshot()[1:]),
            timeout=10.0,
            msg="assignment-only workflow delta not delivered across restart",
        )
        self.assertFalse(
            any("Welcome to Alpha" in m["body"] for m in sp_wf.snapshot()[1:]),
            "unchanged join welcome must not repeat on workflow delta",
        )
        self.assertEqual(err_wf.text(), wf_err)
        # Complete the workflow across another restart (new lease starts without prior cooldown).
        self.restart_daemon(downtime=0.1)
        self.cli(
            "workflow",
            "update",
            wf["id"],
            "--state",
            "completed",
            "--in",
            self.ting1,
            env=self.sender_env,
        )
        _wait_until(
            lambda: any("completed" in m["body"].lower() for m in sp_wf.snapshot()[2:]),
            timeout=10.0,
            msg="terminal workflow delta not delivered across restart",
        )
        self.assertEqual(err_wf.text(), wf_err)
        _stop(p_wf)

        # 8. Legacy client (no brief_resume) reconnecting against the new server works cleanly.
        sp_noclient = self.make_spinor("nohint")
        _, env_noclient = self.make_actor("nohint", tings=[self.ting1], spinor=sp_noclient)

        def strip_req_resume(m, p, b):
            return None

        # Use direct HTTP via CLI status/connect: connect twice without brief_resume across restart.
        self.proxy.strip_brief_resume = True
        p_nh1, _ = self.start_connector(env_noclient, test_timings={"TING_TEST_BACKOFF_MS": 50})
        _wait_until(lambda: sp_noclient.count() == 1)
        _stop(p_nh1)
        self.proxy.strip_brief_resume = False
        self.restart_daemon(downtime=0.1)
        p_nh2, _ = self.start_connector(env_noclient, test_timings={"TING_TEST_BACKOFF_MS": 50})
        _wait_until(lambda: sp_noclient.count() == 2)
        self.assertIn("Ting connected", sp_noclient.snapshot()[1]["body"])
        _stop(p_nh2)

    def test_raw_stdout_bodies_restart_resilience(self):
        # Part 1: short restart and inline body retries must stay silent on stderr, so keep
        # the real default outage threshold rather than racing a short TING_TEST_OUTAGE_MS.
        iam, env = self.make_actor("raw", tings=[self.ting1])
        proc, err = self.start_connector(
            env,
            "--json",
            "--deliver",
            "stdout",
            "--bodies",
            test_timings={
                "TING_TEST_BACKOFF_MS": 50,
                "TING_TEST_PROBATION_MS": 300,
                "TING_TEST_RENEW_MS": 150,
            },
        )
        _wait_until(lambda: '"connected":true' in err.text() or '"connected": true' in err.text())
        baseline_err = err.text()
        # Verify --json startup status on stderr is valid JSON without lease.
        startup_obj = json.loads(baseline_err.strip().splitlines()[0])
        self.assertNotIn("lease", startup_obj)

        # Fail the first inline body GET with 502 so client must retry instead of emitting body_error.
        body_failed = {"done": False}

        def fail_body_once(m, p, b):
            if "/events/" in p and not body_failed["done"]:
                body_failed["done"] = True
                return {"kind": "status", "code": 502, "body": b""}
            return None

        self.proxy.add_rule(fail_body_once)
        self.send_dm(self.ting1, iam, "raw-one", body="full secret body 1")
        row1 = json.loads(_read_line(proc.stdout, timeout=10.0))
        self.assertEqual(row1["tldr"], "raw-one")
        self.assertEqual(row1["body"], "full secret body 1")
        self.assertNotIn("body_error", row1)
        self.assertTrue(body_failed["done"])
        self.proxy.clear_rules()

        # Wait for row1's ack to commit before injecting ack loss on row2.
        _wait_until(
            lambda: self.actor_delivered(iam) == row1["ordinal"],
            timeout=5.0,
            msg="row1 ack did not commit before row2 fault injection",
        )

        # Force raw ack loss BEFORE daemon + restart + suffix DM: uncommitted page must
        # NOT replay row2's ordinal on stdout, and durable cursor must advance through suffix.
        raw_ack_dropped = threading.Event()
        release_raw = threading.Event()

        def drop_raw_ack(m, p, b):
            if (
                m == "POST"
                and (
                    p.startswith("/v1/connection/events")
                    or p.startswith("/v1/connection/delivered")
                )
                and not raw_ack_dropped.is_set()
            ):
                raw_ack_dropped.set()
                return {"kind": "drop_before"}
            if (
                raw_ack_dropped.is_set()
                and not release_raw.is_set()
                and (p.startswith("/v1/connect") or p.startswith("/v1/connection"))
            ):
                return {"kind": "status", "code": 502, "body": b""}
            return None

        self.proxy.add_rule(drop_raw_ack)
        self.send_dm(self.ting1, iam, "raw-two-unacked", body="body 2")
        row2 = json.loads(_read_line(proc.stdout, timeout=10.0))
        self.assertEqual(row2["tldr"], "raw-two-unacked")
        self.assertEqual(row2["body"], "body 2")
        self.assertGreater(row2["ordinal"], row1["ordinal"])
        _wait_until(raw_ack_dropped.is_set, timeout=5.0, msg="raw ack was not attempted")
        # Daemon cursor is still at row1 before restart.
        self.assertEqual(self.actor_delivered(iam), row1["ordinal"])
        self.restart_daemon(downtime=0.15)
        self.send_dm(self.ting1, iam, "raw-two-suffix", body="body 2b")
        self.proxy.clear_rules()
        release_raw.set()

        row2b = json.loads(_read_line(proc.stdout, timeout=10.0))
        self.assertEqual(row2b["tldr"], "raw-two-suffix", "raw-two must not be replayed on stdout")
        self.assertEqual(row2b["body"], "body 2b")
        self.assertGreater(row2b["ordinal"], row2["ordinal"])
        _wait_until(
            lambda: self.actor_delivered(iam) == row2b["ordinal"],
            timeout=5.0,
            msg="raw durable SQLite cursor did not advance past suffix",
        )
        self.assertEqual(err.text(), baseline_err)
        _stop(proc)

        # Part 2: long outage on a separate connector with a short outage threshold ->
        # exactly one notice on stderr ONLY, nothing injected on stdout.
        iam2, env2 = self.make_actor("raw_outage", tings=[self.ting1])
        proc2, err2 = self.start_connector(
            env2,
            "--json",
            "--deliver",
            "stdout",
            "--bodies",
            test_timings={
                "TING_TEST_BACKOFF_MS": 50,
                "TING_TEST_OUTAGE_MS": 450,
                "TING_TEST_PROBATION_MS": 300,
                "TING_TEST_RENEW_MS": 150,
            },
        )
        _wait_until(lambda: '"connected":true' in err2.text() or '"connected": true' in err2.text())
        self.proxy.add_rule(lambda m, p, b: {"kind": "status", "code": 502, "body": b""})
        _wait_until(lambda: "Ting unreachable for 2 minutes" in err2.text(), timeout=5.0)
        time.sleep(0.3)
        self.assertEqual(err2.text().count("Ting unreachable for 2 minutes"), 1)
        self.proxy.clear_rules()
        _wait_until(lambda: "Ting reconnected." in err2.text(), timeout=5.0)
        self.assertEqual(err2.text().count("Ting reconnected."), 1)
        self.send_dm(self.ting1, iam2, "raw-three", body="body 3")
        row3 = json.loads(_read_line(proc2.stdout, timeout=10.0))
        self.assertEqual(row3["tldr"], "raw-three")
        self.assertEqual(row3["body"], "body 3")
        _stop(proc2)

    def test_private_opencode_restart_and_lost_ack(self):
        fake_bin = self.tmp / "fake_bin"
        fake_bin.mkdir()
        opencode_sh = fake_bin / "opencode"
        opencode_sh.write_text("#!/bin/sh\nexit 1\n")
        opencode_sh.chmod(0o755)

        iam, env = self.make_actor(
            "privoc",
            tings=[self.ting1],
            extra_env={
                "PATH": f"{fake_bin}:{ENV['PATH']}",
                "OPENCODE_SESSION_ID": f"oc_{secrets.token_hex(6)}",
            },
        )
        proc, err = self.start_connector(
            env, "--deliver", "opencode", test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(
            lambda: "Private OpenCode." in err.text() and "Delivery     opencode" in err.text(),
            timeout=10.0,
        )
        baseline_err = err.text()

        # Restart while quiet -> private OpenCode warning is NOT repeated and process keeps waiting.
        self.restart_daemon(downtime=0.15)
        time.sleep(0.35)
        self.assertIsNone(proc.poll())
        self.assertEqual(err.text().count("Private OpenCode."), 1)
        self.assertEqual(err.text(), baseline_err)

        # Now drop POST /connection/delivered before tingd, restart tingd, and send a second DM.
        ack_dropped = threading.Event()
        release = threading.Event()

        def drop_oc_ack(m, p, b):
            if p.startswith("/v1/connection/delivered") and not ack_dropped.is_set():
                ack_dropped.set()
                return {"kind": "drop_before"}
            if ack_dropped.is_set() and not release.is_set():
                return {"kind": "status", "code": 502, "body": b""}
            return None

        self.proxy.add_rule(drop_oc_ack)
        self.send_dm(self.ting1, iam, "oc-first-dm")
        _wait_until(ack_dropped.is_set, timeout=10.0, msg="private opencode never sent ack")
        self.restart_daemon(downtime=0.15)
        self.send_dm(self.ting1, iam, "oc-second-dm")
        self.proxy.clear_rules()
        release.set()

        out, _ = proc.communicate(timeout=10.0)
        stdout_text = out.decode()
        self.assertEqual(proc.returncode, 0, f"stderr={err.text()}")
        self.assertEqual(stdout_text.count("oc-first-dm"), 1)
        self.assertNotIn("oc-second-dm", stdout_text)
        self.assertEqual(stdout_text.count("Run ting connect again"), 1)

        # Second DM must STILL be pending for a fresh run!
        proc2, _ = self.start_connector(env, "--deliver", "opencode")
        out2, _ = proc2.communicate(timeout=10.0)
        self.assertEqual(proc2.returncode, 0)
        self.assertIn("oc-second-dm", out2.decode())
        self.assertNotIn("oc-first-dm", out2.decode())

    def test_fatal_errors_and_initial_replacement_safety(self):
        # 1. Permanent startup bare 404 aborts at outage threshold with clear diagnostic.
        _, env404 = self.make_actor("start404", tings=[self.ting1])
        self.proxy.add_rule(lambda m, p, b: {"kind": "status", "code": 404, "body": b""})
        proc404, err404 = self.start_connector(
            env404,
            "--deliver",
            "stdout",
            test_timings={"TING_TEST_BACKOFF_MS": 30, "TING_TEST_OUTAGE_MS": 250},
        )
        proc404.wait(timeout=5.0)
        self.assertNotEqual(proc404.returncode, 0)
        self.assertIn("HTTP 404 on POST /v1/connect (unrecognized response)", err404.text())
        self.proxy.clear_rules()

        # 2. Ambiguous initial `ting connect T...` replacement fails closed without resubmitting!
        _, env_rep = self.make_actor("replace_ambig", tings=[self.ting1])
        connect_calls = {"count": 0}

        def drop_replace_reply(m, p, b):
            if m == "POST" and p.startswith("/v1/connect"):
                connect_calls["count"] += 1
                return {"kind": "forward_then_drop"}
            return None

        self.proxy.add_rule(drop_replace_reply)
        proc_rep, err_rep = self.start_connector(
            env_rep,
            self.ting2,
            "--deliver",
            "stdout",
            test_timings={"TING_TEST_BACKOFF_MS": 30},
        )
        proc_rep.wait(timeout=5.0)
        self.assertNotEqual(proc_rep.returncode, 0)
        self.assertEqual(connect_calls["count"], 1, "replacement POST /connect must not be replayed")
        self.assertIn("Outcome unknown", err_rep.text())
        self.assertIn("ting status", err_rep.text())
        self.proxy.clear_rules()

        # 2b. Ambiguous initial `ting connect T...` replacement with forward-then-malformed-200
        #     (missing lease) must also fail closed with Outcome unknown, single POST, and
        #     persisted replacement visible in `ting status`.
        iam_rep2, env_rep2 = self.make_actor("replace_malformed", tings=[self.ting1])
        connect_calls2 = {"count": 0}

        def forward_then_bad_200(m, p, b):
            if m == "POST" and p.startswith("/v1/connect"):
                connect_calls2["count"] += 1
                return {
                    "kind": "forward_then_status",
                    "code": 200,
                    "body": json.dumps({"actor_id": iam_rep2}),
                }
            return None

        self.proxy.add_rule(forward_then_bad_200)
        proc_rep2, err_rep2 = self.start_connector(
            env_rep2,
            self.ting2,
            "--deliver",
            "stdout",
            test_timings={"TING_TEST_BACKOFF_MS": 30},
        )
        proc_rep2.wait(timeout=5.0)
        self.assertNotEqual(proc_rep2.returncode, 0)
        self.assertEqual(connect_calls2["count"], 1, "malformed 200 replacement must not be replayed")
        self.assertIn("Outcome unknown", err_rep2.text())
        self.assertIn("ting status", err_rep2.text())
        self.assertIn("without a ting list", err_rep2.text())
        self.proxy.clear_rules()
        joined_ids = [j["id"] for j in self.cli("status", env=env_rep2)["joined"]]
        self.assertEqual(joined_ids, [self.ting2], "server committed replacement before malformed 200")

        # 2c. Post-commit typed 401 on `POST /v1/connect?view=orientation` with explicit
        #     replacement must warn `Outcome unknown` (with status + reconnect guidance)
        #     without retrying, while definitive 404/409 refusals stay definitive.
        _, env_rep401 = self.make_actor("rep401", tings=[self.ting1])
        rep401_posts = {"count": 0}
        unauth_body = json.dumps(
            {"error": "unauthorized", "message": "Token expired or revoked"}
        ).encode()

        def forward_then_401(m, p, b):
            if m == "POST" and p == "/v1/connect?view=orientation":
                rep401_posts["count"] += 1
                return {"kind": "forward_then_status", "code": 401, "body": unauth_body}
            return None

        self.proxy.add_rule(forward_then_401)
        p_rep401, err_rep401 = self.start_connector(
            env_rep401, self.ting2, "--deliver", "stdout", test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        p_rep401.wait(timeout=5.0)
        self.proxy.clear_rules()
        err_rep401_text = err_rep401.join()
        self.assertNotEqual(p_rep401.returncode, 0)
        self.assertEqual(rep401_posts["count"], 1, "post-commit 401 must not retry replacement")
        self.assertIn("Outcome unknown:", err_rep401_text)
        self.assertIn("HTTP 401", err_rep401_text)
        self.assertIn("ting status", err_rep401_text)
        self.assertIn("without a ting list", err_rep401_text)
        joined_ids = [j["id"] for j in self.cli("status", env=env_rep401)["joined"]]
        self.assertEqual(joined_ids, [self.ting2], "server committed replacement before 401")

        # Definitive invalid-ting refusal stays clear and does NOT say Outcome unknown.
        p_badslug, err_badslug = self.start_connector(
            env_rep401, "t-nonexistent-ting-id", "--deliver", "stdout"
        )
        p_badslug.wait(timeout=5.0)
        err_badslug_text = err_badslug.join()
        self.assertNotEqual(p_badslug.returncode, 0)
        self.assertNotIn("Outcome unknown", err_badslug_text)
        self.assertIn("HTTP 404", err_badslug_text)

        # 3. Fatal closed identity exits an established connector nonzero immediately.
        sp_close = self.make_spinor("closing")
        _, env_close = self.make_actor("closing", tings=[self.ting1], spinor=sp_close)
        p_close, err_close = self.start_connector(
            env_close, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: sp_close.count() == 1)
        self.cli("iam", "close", env=env_close)
        p_close.wait(timeout=5.0)
        self.assertNotEqual(p_close.returncode, 0)
        self.assertIn("HTTP 410 identity_closed", err_close.text())

        # 4. Competing live instance returns fatal 409; second connector exits without stealing.
        _, env_dup = self.make_actor("dup", tings=[self.ting1])
        p_first, err_first = self.start_connector(env_dup, "--deliver", "stdout")
        _wait_until(lambda: "Delivery     stdout" in err_first.text())
        p_second, err_second = self.start_connector(env_dup, self.ting2, "--deliver", "stdout")
        p_second.wait(timeout=5.0)
        err_second_text = err_second.join()
        self.assertNotEqual(p_second.returncode, 0)
        self.assertIn("HTTP 409 conflict on POST /v1/connect", err_second_text)
        self.assertNotIn("Outcome unknown", err_second_text)
        self.assertIsNone(p_first.poll())
        _stop(p_first)

        # 5. Revoked token (401) exits an established connector nonzero immediately.
        rev_mint = self.cli("token", "mint", "--label", "revocable", env=self.direct_env)
        sp_rev = self.make_spinor("revoked")
        _, env_rev = self.make_actor(
            "revoked",
            tings=[self.ting1],
            spinor=sp_rev,
            extra_env={"TING_TOKEN": rev_mint["token"]},
        )
        p_rev, err_rev = self.start_connector(
            env_rev, test_timings={"TING_TEST_BACKOFF_MS": 50}
        )
        _wait_until(lambda: sp_rev.count() == 1)
        self.cli("token", "revoke", rev_mint["id"], env=self.direct_env)
        p_rev.wait(timeout=5.0)
        self.assertNotEqual(p_rev.returncode, 0)
        self.assertIn("HTTP 401", err_rev.text())

        # 6. Initial `ting connect T...` replacement retries a proven pre-send refusal
        #    and succeeds once the server starts listening on that address.
        pre_data = self.tmp / "presend_data"
        pre_data.mkdir()
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        direct_addr = f"127.0.0.1:{port}"
        d1 = subprocess.Popen(
            [BIN / "tingd", "--data-dir", str(pre_data), "--listen", direct_addr, "--idle-seconds", "1"],
            env=dict(ENV, TING_ADMIN_TOKEN=self.admin_token),
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self.addCleanup(_stop, d1)
        self.assertIn("listening on", _read_line(d1.stderr))
        admin_pre = dict(
            ENV,
            TING_URL=f"http://{direct_addr}",
            TING_CONFIG_DIR=str(self.tmp / "cfg_presend_admin"),
            TING_ADMIN_TOKEN=self.admin_token,
        )
        pre_tok = self.cli("token", "mint", "--label", "pre", env=admin_pre)["token"]
        admin_pre["TING_TOKEN"] = pre_tok
        pre_ting = self.cli("create", "--title", "PreTing", env=admin_pre)["id"]
        env_pre_direct = dict(
            ENV,
            TING_URL=f"http://{direct_addr}",
            TING_CONFIG_DIR=str(self.tmp / "cfg_presend_direct"),
            TING_TOKEN=pre_tok,
            TING_IDENTITY="agent:presend_direct",
        )
        self.cli("iam", "--name", "PreSend", "--kind", "agent", env=env_pre_direct)
        _stop(d1)
        p_pre, err_pre = self.start_connector(
            env_pre_direct,
            pre_ting,
            "--deliver",
            "stdout",
            test_timings={"TING_TEST_BACKOFF_MS": 50},
        )
        time.sleep(0.25)
        self.assertIsNone(p_pre.poll(), f"pre-send refusal should retry: {err_pre.text()}")
        d2 = subprocess.Popen(
            [BIN / "tingd", "--data-dir", str(pre_data), "--listen", direct_addr, "--idle-seconds", "1"],
            env=dict(ENV, TING_ADMIN_TOKEN=self.admin_token),
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        self.addCleanup(_stop, d2)
        self.assertIn("listening on", _read_line(d2.stderr))
        _wait_until(lambda: "Delivery     stdout" in err_pre.text(), timeout=5.0)
        self.assertEqual(self.cli("status", env=env_pre_direct)["joined"][0]["id"], pre_ting)
        _stop(p_pre)
        _stop(d2)

    def test_signal_cancellation_prompt(self):
        # 1. SIGTERM while sleeping in backoff exits promptly (< 1.5s) with production backoff.
        _, env1 = self.make_actor("sig_backoff", tings=[self.ting1])
        self.proxy.add_rule(lambda m, p, b: {"kind": "status", "code": 502, "body": b""})
        before_log = len(self.proxy.log)
        p1, err1 = self.start_connector(env1, "--deliver", "stdout")
        _wait_until(lambda: len(self.proxy.log) >= before_log + 2, timeout=5.0)
        t0 = time.monotonic()
        p1.send_signal(signal.SIGTERM)
        p1.wait(timeout=2.0)
        self.assertLess(time.monotonic() - t0, 1.5)
        self.assertEqual(p1.returncode, 0)
        self.assertNotIn("Ting unreachable", err1.text())
        self.proxy.clear_rules()

        # 2. SIGTERM while blocked in a hanging in-flight HTTP response exits promptly (< 1.5s).
        _, env2 = self.make_actor("sig_inflight", tings=[self.ting1])
        hanging = threading.Event()

        def hang_events(m, p, b):
            if p.startswith("/v1/connection/events"):
                hanging.set()
                return {"kind": "hang", "seconds": 20.0}
            return None

        self.proxy.add_rule(hang_events)
        p2, err2 = self.start_connector(env2, "--deliver", "stdout")
        _wait_until(hanging.is_set, timeout=5.0)
        t0 = time.monotonic()
        p2.send_signal(signal.SIGTERM)
        p2.wait(timeout=2.0)
        self.assertLess(time.monotonic() - t0, 1.5)
        self.assertEqual(p2.returncode, 0)
        self.proxy.release_hangs()
        self.proxy.clear_rules()

        # 3. SIGTERM with blocked DELETE /v1/connection cleanup exits within bounded cleanup budget.
        _, env3 = self.make_actor("sig_blocked_term", tings=[self.ting1])
        delete_hanging = threading.Event()

        def hang_delete(m, p, b):
            if m == "DELETE" and p.startswith("/v1/connection"):
                delete_hanging.set()
                return {"kind": "hang", "seconds": 20.0}
            return None

        self.proxy.add_rule(hang_delete)
        p3, err3 = self.start_connector(
            env3,
            "--deliver",
            "stdout",
            test_timings={"TING_TEST_CLEANUP_TIMEOUT_MS": 250},
        )
        _wait_until(lambda: "Delivery     stdout" in err3.text(), timeout=5.0)
        t0 = time.monotonic()
        p3.send_signal(signal.SIGTERM)
        p3.wait(timeout=2.0)
        self.assertTrue(delete_hanging.is_set(), "cleanup DELETE was not attempted")
        self.assertLess(time.monotonic() - t0, 1.2)
        self.assertEqual(p3.returncode, 0)
        self.proxy.release_hangs()
        self.proxy.clear_rules()

        # 4. SIGINT with blocked cleanup ack skips the queued second cleanup op (DELETE) and exits promptly.
        iam4, env4 = self.make_actor("sig_blocked_int", tings=[self.ting1])
        ack_hang = threading.Event()
        delete_seen = threading.Event()
        ack_fail_once = {"done": False}

        def hang_cleanup_ack(m, p, b):
            if m == "POST" and p.startswith("/v1/connection/events"):
                ack_fail_once["done"] = True
                return {"kind": "status", "code": 502, "body": b""}
            if m == "POST" and p.startswith("/v1/connection/delivered"):
                ack_hang.set()
                return {"kind": "hang", "seconds": 20.0}
            if m == "DELETE" and p.startswith("/v1/connection"):
                delete_seen.set()
                return {"kind": "hang", "seconds": 20.0}
            return None

        self.proxy.add_rule(hang_cleanup_ack)
        p4, err4 = self.start_connector(
            env4,
            "--deliver",
            "stdout",
            test_timings={"TING_TEST_CLEANUP_TIMEOUT_MS": 250, "TING_TEST_BACKOFF_MS": 500},
        )
        _wait_until(lambda: "Delivery     stdout" in err4.text(), timeout=5.0)
        self.send_dm(self.ting1, iam4, "cleanup-pending-row")
        row4 = json.loads(_read_line(p4.stdout, timeout=5.0))
        self.assertEqual(row4["tldr"], "cleanup-pending-row")
        _wait_until(lambda: ack_fail_once["done"], timeout=5.0)
        t0 = time.monotonic()
        p4.send_signal(signal.SIGINT)
        p4.wait(timeout=2.0)
        self.assertTrue(ack_hang.is_set(), "cleanup ack was not attempted")
        self.assertFalse(delete_seen.is_set(), "must not queue DELETE after cleanup ack timed out")
        self.assertLess(time.monotonic() - t0, 1.2)
        self.assertEqual(p4.returncode, 0)
        self.proxy.release_hangs()
        self.proxy.clear_rules()

    def test_keepalive_dropped_signed_get_rotates_nonce(self):
        # B1 regression: keep-alive proxy forwards signed POST connect (200) and signed
        # GET events (200), then drops the GET reply. Connector must NOT resend the same
        # signed request (which triggers fatal 403 identity_proof); it must issue a fresh
        # signed retry with a new Signature-Input nonce and stay alive and silent.
        self.proxy.keep_alive = True
        self.addCleanup(setattr, self.proxy, "keep_alive", False)

        # Case 1: Raw stdout route (exact reviewer reproduction: connect + first events GET).
        iam_raw, env_raw = self.make_actor("ka_raw", tings=[self.ting1])
        raw_dropped = {"done": False}
        raw_sig_start = len(self.proxy.sig_inputs)

        def drop_first_raw_events(m, p, b):
            if m == "GET" and p.startswith("/v1/connection/events") and not raw_dropped["done"]:
                raw_dropped["done"] = True
                return {"kind": "forward_then_drop"}
            return None

        self.proxy.add_rule(drop_first_raw_events)
        p_raw, err_raw = self.start_connector(
            env_raw, "--deliver", "stdout", test_timings={"TING_TEST_BACKOFF_MS": 40}
        )
        _wait_until(lambda: "Delivery     stdout" in err_raw.text(), timeout=5.0)
        base_raw_err = err_raw.text()
        self.send_dm(self.ting1, iam_raw, "keepalive-raw-dm")
        row = json.loads(_read_line(p_raw.stdout, timeout=10.0))
        self.assertEqual(row["tldr"], "keepalive-raw-dm")
        self.assertTrue(raw_dropped["done"])
        self.assertIsNone(p_raw.poll())
        self.assertEqual(err_raw.text(), base_raw_err)
        raw_event_sigs = [
            sig
            for m, p, sig in self.proxy.sig_inputs[raw_sig_start:]
            if m == "GET" and p.startswith("/v1/connection/events")
        ]
        self.assertGreaterEqual(len(raw_event_sigs), 2)
        self.assertNotEqual(
            raw_event_sigs[0],
            raw_event_sigs[1],
            "retry of dropped signed GET reused Signature-Input nonce!",
        )
        _stop(p_raw)
        self.proxy.clear_rules()

        # Case 2: Native Spinor route.
        sp = self.make_spinor("ka_native")
        iam_nat, env_nat = self.make_actor("ka_native", tings=[self.ting1], spinor=sp)
        p_nat, err_nat = self.start_connector(
            env_nat, test_timings={"TING_TEST_BACKOFF_MS": 40}
        )
        _wait_until(lambda: sp.count() == 1, timeout=5.0)
        base_nat_err = err_nat.text()
        nat_dropped = {"done": False}
        nat_sig_start = len(self.proxy.sig_inputs)

        def drop_dm_events(m, p, b):
            if m == "GET" and p.startswith("/v1/connection/events") and not nat_dropped["done"]:
                nat_dropped["done"] = True
                return {"kind": "forward_then_drop"}
            return None

        self.proxy.add_rule(drop_dm_events)
        _wait_until(
            lambda: nat_dropped["done"],
            timeout=5.0,
            msg="keep-alive native GET was not intercepted",
        )
        self.send_dm(self.ting1, iam_nat, "keepalive-native-dm")
        _wait_until(
            lambda: any("keepalive-native-dm" in m["body"] for m in sp.snapshot()),
            timeout=10.0,
            msg="native DM lost after keep-alive drop",
        )
        self.assertEqual(
            sum(1 for m in sp.snapshot() if "keepalive-native-dm" in m["body"]), 1
        )
        self.assertIsNone(p_nat.poll())
        self.assertEqual(err_nat.text(), base_nat_err)
        nat_event_sigs = [
            sig
            for m, p, sig in self.proxy.sig_inputs[nat_sig_start:]
            if m == "GET" and p.startswith("/v1/connection/events")
        ]
        self.assertGreaterEqual(len(nat_event_sigs), 2)
        self.assertNotEqual(nat_event_sigs[0], nat_event_sigs[1])
        _stop(p_nat)
        self.proxy.clear_rules()

    def test_malformed_success_shapes_fail_closed_both_routes(self):
        # B2 regression: 200 responses with wrong JSON shapes must fail closed with
        # method/route diagnostics, never clear handoff proof or duplicate handoffs.

        # 1. Native false ack (`200 null` without forwarding to daemon) -> fatal error,
        #    no duplicate harness call, durable cursor stays 0.
        sp1 = self.make_spinor("badack_nat")
        iam1, env1 = self.make_actor("badack_nat", tings=[self.ting1], spinor=sp1)
        p1, err1 = self.start_connector(env1, test_timings={"TING_TEST_BACKOFF_MS": 40})
        _wait_until(lambda: sp1.count() == 1, timeout=5.0)
        self.proxy.add_rule(
            lambda m, p, b: {"kind": "status", "code": 200, "body": b"null"}
            if m == "POST" and p.startswith("/v1/connection/delivered")
            else None
        )
        self.send_dm(self.ting1, iam1, "false-ack-native-dm")
        p1.wait(timeout=5.0)
        err1_text = err1.join()
        self.assertNotEqual(p1.returncode, 0)
        self.assertIn("POST /v1/connection/delivered", err1_text)
        self.assertEqual(
            sum(1 for m in sp1.snapshot() if "false-ack-native-dm" in m["body"]), 1
        )
        self.assertEqual(self.actor_delivered(iam1), 0)
        self.proxy.clear_rules()

        # 2. Native malformed events objects (missing `text`, wrong ID prefix,
        #    disallowed ID characters) -> immediate fatal protocol error, zero
        #    adapter connections, zero acks, and no echo of untrusted IDs.
        for tag, payload, forbidden in [
            ("missing_text", b'{"id":"msg_ting_abc123"}', None),
            (
                "bad_prefix",
                b'{"id":"invalid_secret_prefix","text":"normal text"}',
                "invalid_secret_prefix",
            ),
            (
                "bad_chars",
                b'{"id":"msg_ting_bad/char!","text":"normal text"}',
                "msg_ting_bad/char!",
            ),
        ]:
            sp2 = self.make_spinor(f"badpage_{tag}")
            _, env2 = self.make_actor(f"badpage_{tag}", tings=[self.ting1], spinor=sp2)
            ack_seen = {"count": 0}

            def bad_native_rule(m, p, b, payload=payload, ack_seen=ack_seen):
                if m == "POST" and p.startswith("/v1/connection/delivered"):
                    ack_seen["count"] += 1
                if m == "GET" and p.startswith("/v1/connection/events"):
                    return {"kind": "status", "code": 200, "body": payload}
                return None

            self.proxy.add_rule(bad_native_rule)
            p2, err2 = self.start_connector(env2, test_timings={"TING_TEST_BACKOFF_MS": 40})
            p2.wait(timeout=5.0)
            err2_text = err2.join()
            self.assertNotEqual(p2.returncode, 0, f"{tag} must exit nonzero")
            self.assertIn("GET /v1/connection/events", err2_text)
            self.assertEqual(err2_text.count("GET /v1/connection/events"), 1, err2_text)
            self.assertNotIn("delivery failed", err2_text)
            if forbidden:
                self.assertNotIn(forbidden, err2_text)
            self.assertEqual(sp2.connections, 0, f"{tag} opened Spinor socket")
            self.assertEqual(sp2.count(), 0)
            self.assertEqual(ack_seen["count"], 0)
            self.proxy.clear_rules()

        # 3. Raw malformed page (`events: [], next: 5`) -> immediate fatal error,
        #    zero stdout output, zero delivered calls.
        _, env3 = self.make_actor("badpage_raw", tings=[self.ting1])
        delivered_seen = {"count": 0}

        def bad_raw_page(m, p, b):
            if m == "POST" and p.startswith("/v1/connection/delivered"):
                delivered_seen["count"] += 1
            if m == "GET" and p.startswith("/v1/connection/events"):
                return {"kind": "status", "code": 200, "body": b'{"events":[],"next":5}'}
            return None

        self.proxy.add_rule(bad_raw_page)
        p3, err3 = self.start_connector(env3, "--deliver", "stdout")
        p3.wait(timeout=5.0)
        err3_text = err3.join()
        out3 = p3.stdout.read()
        self.assertNotEqual(p3.returncode, 0)
        self.assertIn("GET /v1/connection/events", err3_text)
        self.assertEqual(out3, b"")
        self.assertEqual(delivered_seen["count"], 0)
        self.proxy.clear_rules()

        # 4. Raw false ack (`POST /v1/connection/events` returns bogus object instead of valid page/null)
        #    -> fatal error, single output, durable cursor stays 0.
        iam4, env4 = self.make_actor("badack_raw", tings=[self.ting1])
        p4, err4 = self.start_connector(env4, "--deliver", "stdout")
        _wait_until(lambda: "Delivery     stdout" in err4.text(), timeout=5.0)
        self.proxy.add_rule(
            lambda m, p, b: {"kind": "status", "code": 200, "body": b'{"delivered":0}'}
            if m == "POST" and p.startswith("/v1/connection/events")
            else None
        )
        self.send_dm(self.ting1, iam4, "false-ack-raw-dm")
        row4 = json.loads(_read_line(p4.stdout, timeout=5.0))
        self.assertEqual(row4["tldr"], "false-ack-raw-dm")
        p4.wait(timeout=5.0)
        err4_text = err4.join()
        self.assertNotEqual(p4.returncode, 0)
        self.assertIn("POST /v1/connection/events", err4_text)
        self.assertEqual(self.actor_delivered(iam4), 0)
        self.proxy.clear_rules()

    def test_delayed_pre_boundary_failure_probes_before_notice(self):
        # B3 regression: a single pre-boundary request delayed past the outage threshold
        # must NOT announce unreachable; it must execute a fresh probe first and stay
        # silent if healthy. A fresh post-boundary failure then announces unreachable.
        sp = self.make_spinor("straddle")
        iam, env = self.make_actor("straddle", tings=[self.ting1], spinor=sp)
        p, err = self.start_connector(
            env,
            test_timings={
                "TING_TEST_OUTAGE_MS": 220,
                "TING_TEST_BACKOFF_MS": 40,
                "TING_TEST_PROBATION_MS": 150,
                "TING_TEST_RENEW_MS": 100,
            },
        )
        _wait_until(lambda: sp.count() == 1, timeout=5.0)
        base_err = err.text()

        delayed_once = threading.Event()

        def single_delayed_502(m, p, b):
            if m == "GET" and p.startswith("/v1/connection/events") and not delayed_once.is_set():
                delayed_once.set()
                return {"kind": "status", "code": 502, "body": b"", "delay": 0.35}
            return None

        self.proxy.add_rule(single_delayed_502)
        _wait_until(delayed_once.is_set, timeout=5.0)
        time.sleep(0.75)
        # Fresh post-boundary probe succeeded -> silent recovery, zero unreachable notices!
        self.assertEqual(err.text(), base_err)
        self.assertFalse(any("Ting unreachable" in m["body"] for m in sp.snapshot()))
        self.proxy.clear_rules()

        # Verify connector is still healthy by delivering a DM.
        self.send_dm(self.ting1, iam, "post-straddle-dm")
        _wait_until(
            lambda: any("post-straddle-dm" in m["body"] for m in sp.snapshot()),
            timeout=5.0,
        )

        # Now inject a genuine sustained outage -> fresh post-boundary failure DOES announce.
        self.proxy.add_rule(lambda m, p, b: {"kind": "status", "code": 502, "body": b""})
        _wait_until(lambda: "Ting unreachable for 2 minutes" in err.text(), timeout=5.0)
        _wait_until(
            lambda: any("Ting unreachable for 2 minutes" in m["body"] for m in sp.snapshot()),
            timeout=5.0,
        )
        self.proxy.clear_rules()
        _stop(p)

    def test_repeated_stale_acks_backoff_announce_and_recover(self):
        # B4 regression: forced `409 stale_lease` on every ack while connect/events succeed
        # must NOT spin tight reconnect storms; it must back off, trip the outage notice,
        # and recover cleanly once unstuck with zero duplicate handoffs and one notice pair.
        sp = self.make_spinor("staleack")
        iam, env = self.make_actor("staleack", tings=[self.ting1], spinor=sp)
        p, err = self.start_connector(
            env,
            test_timings={
                "TING_TEST_OUTAGE_MS": 450,
                "TING_TEST_BACKOFF_MS": 70,
                "TING_TEST_PROBATION_MS": 220,
                "TING_TEST_RENEW_MS": 100,
            },
        )
        _wait_until(lambda: sp.count() == 1, timeout=5.0)

        stale_body = json.dumps(
            {"error": "stale_lease", "message": "Connection was replaced or expired"}
        ).encode()
        connects_during_flap = {"count": 0}

        def force_stale_acks(m, path, b):
            if m == "POST" and (path == "/v1/connect" or path.startswith("/v1/connect?")):
                connects_during_flap["count"] += 1
                return None
            if m == "POST" and path.startswith("/v1/connection/delivered"):
                return {"kind": "status", "code": 409, "body": stale_body}
            return None

        self.proxy.add_rule(force_stale_acks)
        self.send_dm(self.ting1, iam, "stale-ack-single-handoff")
        _wait_until(lambda: "Ting unreachable for 2 minutes" in err.text(), timeout=5.0)
        _wait_until(
            lambda: any("Ting unreachable for 2 minutes" in m["body"] for m in sp.snapshot()),
            timeout=5.0,
        )
        # Backoff prevented a tight reconnect storm (previous bug did ~25 leases in 97ms).
        self.assertLess(
            connects_during_flap["count"],
            20,
            f"reconnect storm on repeated stale acks: {connects_during_flap['count']} connects",
        )

        # Unstick acks -> connector reconciles, recovers after probation, and emits one reconnected notice.
        self.proxy.clear_rules()
        _wait_until(lambda: "Ting reconnected." in err.text(), timeout=5.0)
        _wait_until(
            lambda: any("Ting reconnected." in m["body"] for m in sp.snapshot()),
            timeout=5.0,
        )
        _wait_until(
            lambda: self.actor_delivered(iam) == 1,
            timeout=5.0,
            msg="durable actor cursor did not advance after stale-ack recovery",
        )
        msgs = [m["body"] for m in sp.snapshot()]
        self.assertEqual(
            sum(1 for b in msgs if "stale-ack-single-handoff" in b),
            1,
            f"DM duplicated during stale-ack flap: {msgs}",
        )
        self.assertEqual(sum(1 for b in msgs if "Ting unreachable" in b), 1)
        self.assertEqual(sum(1 for b in msgs if "Ting reconnected." in b), 1)
        self.assertEqual(err.text().count("Ting unreachable"), 1)
        self.assertEqual(err.text().count("Ting reconnected."), 1)
        _stop(p)

    def test_trickle_outage_notice_is_bounded_and_cancellable(self):
        # Pass-2 B2 regression: a slow/trickling Spinor receipt on an outage notice must
        # respect the end-to-end wall-clock deadline so HTTP recovery resumes promptly,
        # subsequent DMs are delivered, and SIGTERM during a trickling notice exits promptly.
        sp = self.make_spinor("trickle")
        iam, env = self.make_actor("trickle", tings=[self.ting1], spinor=sp)
        p, err = self.start_connector(
            env,
            test_timings={
                "TING_TEST_OUTAGE_MS": 300,
                "TING_TEST_BACKOFF_MS": 60,
                "TING_TEST_PROBATION_MS": 200,
                "TING_TEST_RENEW_MS": 120,
                "TING_TEST_NOTICE_TIMEOUT_MS": 400,
            },
        )
        _wait_until(lambda: sp.count() == 1, timeout=5.0)

        # Arm an 8-second trickle on the outage notice, and recover HTTP immediately when Spinor accepts it.
        sp.trickle_substring = "Ting unreachable for 2 minutes"
        sp.trickle_interval = 0.2
        recovered_at = {"t": None, "log_len": 0}

        def recover_http():
            recovered_at["t"] = time.monotonic()
            with self.proxy._lock:
                recovered_at["log_len"] = len(self.proxy.log)
            self.proxy.clear_rules()

        sp.trickle_on_accept = recover_http
        self.proxy.add_rule(
            lambda m, path, b: {"kind": "status", "code": 502, "body": b"Bad Gateway"}
        )

        self.assertTrue(
            sp.trickle_started.wait(timeout=5.0),
            f"outage notice never reached fake Spinor: {err.text()}",
        )
        # HTTP traffic must resume right after the 400ms notice deadline (far below both
        # the 3s per-syscall read timeout and the 8s trickle duration).
        def http_resumed():
            with self.proxy._lock:
                return len(self.proxy.log) > recovered_at["log_len"]

        _wait_until(http_resumed, timeout=1.5, msg="HTTP did not resume after notice deadline")
        resume_elapsed = time.monotonic() - recovered_at["t"]
        self.assertLess(
            resume_elapsed,
            1.5,
            f"trickling outage notice delayed HTTP resumption by {resume_elapsed:.2f}s",
        )
        # Recovery completes cleanly (two wait=1 polls + 200ms probation, still well below 8s trickle).
        _wait_until(lambda: "Ting reconnected." in err.text(), timeout=4.0)
        self.send_dm(self.ting1, iam, "dm-after-trickle-notice")
        _wait_until(
            lambda: any("dm-after-trickle-notice" in m["body"] for m in sp.snapshot()),
            timeout=5.0,
        )
        _stop(p)

        # Part 2: SIGTERM while an outage notice receipt is trickling must exit promptly.
        sp2 = self.make_spinor("trickle_cancel")
        _, env2 = self.make_actor("trickle_cancel", tings=[self.ting1], spinor=sp2)
        p2, err2 = self.start_connector(
            env2,
            test_timings={
                "TING_TEST_OUTAGE_MS": 250,
                "TING_TEST_BACKOFF_MS": 60,
                "TING_TEST_NOTICE_TIMEOUT_MS": 5000,
            },
        )
        _wait_until(lambda: sp2.count() == 1, timeout=5.0)
        sp2.trickle_substring = "Ting unreachable for 2 minutes"
        sp2.trickle_interval = 0.2
        self.proxy.add_rule(
            lambda m, path, b: {"kind": "status", "code": 502, "body": b"Bad Gateway"}
        )
        self.assertTrue(sp2.trickle_started.wait(timeout=5.0))
        t0 = time.monotonic()
        p2.send_signal(signal.SIGTERM)
        p2.wait(timeout=1.5)
        self.assertLess(time.monotonic() - t0, 1.5, "SIGTERM wedged on trickling notice")
        self.proxy.clear_rules()

    def test_outage_notice_subprocess_strips_ting_credentials(self):
        # Pass-3 regression: Codex outage/recovery notice subprocesses must strip
        # TING_TOKEN, TING_ADMIN_TOKEN, and TING_SESSION_ID just like normal deliveries.
        bin_dir = self.tmp / "fake_codex_bin"
        bin_dir.mkdir()
        log_path = self.tmp / "codex_calls.jsonl"
        fake_codex = bin_dir / "codex"
        fake_codex.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            f"log = {str(log_path)!r}\n"
            "args = sys.argv[1:]\n"
            "msg = args[args.index('--message') + 1] if '--message' in args else ''\n"
            "rec = {\n"
            "    'msg': msg,\n"
            "    'has_token': 'TING_TOKEN' in os.environ,\n"
            "    'has_admin_token': 'TING_ADMIN_TOKEN' in os.environ,\n"
            "    'has_session_id': 'TING_SESSION_ID' in os.environ,\n"
            "}\n"
            "with open(log, 'a') as f:\n"
            "    f.write(json.dumps(rec) + '\\n')\n"
        )
        fake_codex.chmod(0o755)

        _, env = self.make_actor(
            "codex_cred",
            tings=[self.ting1],
            extra_env={
                "CODEX_THREAD_ID": "codex-thread-cred-test",
                "TING_ADMIN_TOKEN": self.admin_token,
                "TING_SESSION_ID": "sess-should-be-stripped",
                "PATH": f"{bin_dir}:{os.environ.get('PATH', '')}",
            },
        )

        def read_calls():
            if not log_path.exists():
                return []
            return [json.loads(line) for line in log_path.read_text().splitlines() if line]

        p, err = self.start_connector(
            env,
            "--deliver",
            "codex",
            test_timings={
                "TING_TEST_OUTAGE_MS": 300,
                "TING_TEST_BACKOFF_MS": 60,
                "TING_TEST_PROBATION_MS": 200,
                "TING_TEST_RENEW_MS": 120,
            },
        )
        _wait_until(lambda: len(read_calls()) >= 1, timeout=5.0)

        # Trigger long outage notice, then recover to trigger recovery notice too.
        self.proxy.add_rule(
            lambda m, path, b: {"kind": "status", "code": 502, "body": b"Bad Gateway"}
        )
        _wait_until(
            lambda: any("Ting unreachable for 2 minutes" in c["msg"] for c in read_calls()),
            timeout=5.0,
            msg="fake codex did not receive outage notice",
        )
        self.proxy.clear_rules()
        _wait_until(
            lambda: any("Ting reconnected." in c["msg"] for c in read_calls()),
            timeout=5.0,
            msg="fake codex did not receive recovery notice",
        )
        _stop(p)

        calls = read_calls()
        self.assertTrue(
            any("Ting unreachable for 2 minutes" in c["msg"] for c in calls),
            f"missing outage notice call: {calls}",
        )
        self.assertTrue(
            any("Ting reconnected." in c["msg"] for c in calls),
            f"missing recovery notice call: {calls}",
        )
        for c in calls:
            self.assertFalse(c["has_token"], f"TING_TOKEN leaked to codex: {c}")
            self.assertFalse(c["has_admin_token"], f"TING_ADMIN_TOKEN leaked to codex: {c}")
            self.assertFalse(c["has_session_id"], f"TING_SESSION_ID leaked to codex: {c}")


class CommandRetries(unittest.TestCase):
    """Isolated end-to-end acceptance tests for PR 2 bounded one-shot retries."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ting-cmd-retries-")
        self.data_dir = str(Path(self.tmp) / "data")
        os.makedirs(self.data_dir, exist_ok=True)
        self.admin_token = secrets.token_hex(16)
        self.server = None
        self.proxy = None
        self.procs = []
        self._start_tingd()
        self.proxy = FaultProxy("127.0.0.1", self.server_port)

        self.admin_cfg = str(Path(self.tmp) / "cfg-admin")
        self.admin_env = dict(
            ENV,
            TING_URL=self.proxy.url,
            TING_ADMIN_TOKEN=self.admin_token,
            TING_CONFIG_DIR=self.admin_cfg,
            TING_TEST_ONE_SHOT_BUDGET_MS="8000",
            TING_TEST_ONE_SHOT_BACKOFF_MS="40",
        )
        minted = self.cli("token", "mint", "--label", "cmd-test", env=self.admin_env, json_out=True)
        self.user_token = minted["token"]
        self.user_base_env = dict(
            ENV,
            TING_URL=self.proxy.url,
            TING_TOKEN=self.user_token,
            TING_TEST_ONE_SHOT_BUDGET_MS="8000",
            TING_TEST_ONE_SHOT_BACKOFF_MS="40",
        )
        self.ting1 = self.cli(
            "create",
            "--title",
            "Primary",
            "--welcome",
            "Welcome to Primary",
            env=self.user_base_env,
            json_out=True,
        )["id"]
        self.actor_a, self.env_a = self.make_actor("alice", [self.ting1])
        self.actor_b, self.env_b = self.make_actor("bob", [self.ting1])

    def tearDown(self):
        for p in self.procs:
            _stop(p)
        if self.proxy is not None:
            self.proxy.close()
        _stop(self.server)
        for root, dirs, files in os.walk(self.tmp, topdown=False):
            for f in files:
                with contextlib.suppress(OSError):
                    os.unlink(os.path.join(root, f))
            for d in dirs:
                with contextlib.suppress(OSError):
                    os.rmdir(os.path.join(root, d))
        with contextlib.suppress(OSError):
            os.rmdir(self.tmp)

    def _start_tingd(self, addr="127.0.0.1:0"):
        env = dict(ENV, TING_ADMIN_TOKEN=self.admin_token)
        self.server = subprocess.Popen(
            [BIN / "tingd", "--data-dir", self.data_dir, "--listen", addr],
            env=env,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        ready = _read_line(self.server.stderr, timeout=10.0).strip()
        self.assertIn("listening on", ready, f"tingd failed to start: {ready!r}")
        self.server_url = ready.split()[-1]
        self.server_port = int(self.server_url.rsplit(":", 1)[1])
        if self.proxy is not None:
            self.proxy.set_upstream("127.0.0.1", self.server_port)

    def restart_tingd(self, down_for=0.0):
        _stop(self.server)
        self.server = None
        if down_for > 0:
            time.sleep(down_for)
        self._start_tingd()

    def make_actor(self, name, tings=()):
        cfg = str(Path(self.tmp) / f"cfg-{name}")
        env = dict(
            self.user_base_env,
            TING_CONFIG_DIR=cfg,
            TING_IDENTITY=f"agent:{name}",
        )
        out = self.cli("iam", "--name", name.title(), env=env, json_out=True)
        actor_id = out["actor_id"]
        for t in tings:
            self.cli("join", t, env=env, json_out=True)
        return actor_id, env

    def cli(
        self,
        *args,
        env=None,
        stdin=None,
        json_out=False,
        expect_error=None,
        timeout=15,
    ):
        cmd = [BIN / "ting"]
        if json_out:
            cmd.append("--json")
        cmd.extend(args)
        p = subprocess.run(
            cmd,
            env=env or self.env_a,
            input=stdin,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        if expect_error is not None:
            self.assertNotEqual(p.returncode, 0, f"expected failure for {args}: {p.stdout} {p.stderr}")
            self.assertIn(expect_error, p.stderr, f"stderr mismatch for {args}: {p.stderr}")
            return p
        self.assertEqual(p.returncode, 0, f"command {args} failed:\nstdout={p.stdout}\nstderr={p.stderr}")
        if json_out:
            return json.loads(p.stdout)
        return p

    def _reset_proxy(self):
        self.proxy.clear_rules()
        with self.proxy._lock:
            self.proxy.log.clear()
            self.proxy.sig_inputs.clear()
            self.proxy.captured_requests.clear()

    def _extract_nonce(self, sig_input):
        import re

        m = re.search(r'nonce="([^"]+)"', sig_input or "")
        return m.group(1) if m else None

    def test_reads_retry_404_502_truncated_and_restart_with_clean_json(self):
        # Inject bare 404, 502, truncated 200 JSON, and real restart before allowing GET /v1/tings.
        faults = [
            {"kind": "status", "code": 404, "body": b"proxy not found"},
            {"kind": "status", "code": 502, "body": b"Bad Gateway"},
            {"kind": "truncated_json"},
        ]
        restarted = {"done": False}

        def list_rule(m, path, b):
            if m == "GET" and path.startswith("/v1/tings"):
                if faults:
                    return faults.pop(0)
                if not restarted["done"]:
                    restarted["done"] = True
                    self.restart_tingd()
                    return {"kind": "status", "code": 503, "body": b"", "headers": {"Retry-After": "0"}}
            return None

        self._reset_proxy()
        self.proxy.add_rule(list_rule)
        p = self.cli("--json", "list", env=self.env_a)
        self.assertEqual(p.stderr, "", f"expected clean stderr with --json, got: {p.stderr!r}")
        data = json.loads(p.stdout)
        self.assertTrue(any(item["id"] == self.ting1 for item in data["items"]))

        # `ting --json status`: truncated probe + 502 on GET /v1/status -> recovers cleanly.
        status_faults = {"probe": True, "status": True}

        def status_rule(m, path, b):
            if m == "GET" and path.startswith("/v1/tings") and status_faults["probe"]:
                status_faults["probe"] = False
                return {"kind": "truncated_json"}
            if m == "GET" and path.startswith("/v1/status") and status_faults["status"]:
                status_faults["status"] = False
                return {"kind": "status", "code": 502, "body": b"Bad Gateway"}
            return None

        self._reset_proxy()
        self.proxy.add_rule(status_rule)
        p = self.cli("--json", "status", env=self.env_a)
        self.assertEqual(p.stderr, "")
        st = json.loads(p.stdout)
        self.assertTrue(st["server"]["reachable"] and st["token"]["valid"])
        self.assertEqual(st["actor_id"], self.actor_a)

        # `ting query -` with piped stdin retries across 502 + restart without rereading stdin.
        q_fault = {"done": False}

        def query_rule(m, path, b):
            if m == "POST" and path == "/v1/query" and not q_fault["done"]:
                q_fault["done"] = True
                self.restart_tingd()
                return {"kind": "status", "code": 502, "body": b"Bad Gateway"}
            return None

        self._reset_proxy()
        self.proxy.add_rule(query_rule)
        q_in = json.dumps({"type": "messages", "ting": self.ting1})
        p = self.cli("query", "-", env=self.env_a, stdin=q_in)
        self.assertEqual(p.stderr, "")
        q_out = json.loads(p.stdout)
        self.assertIn("items", q_out)

    def test_send_lost_success_response_and_restart_zero_duplicates(self):
        # Forward POST /messages to real tingd so it COMMITS, lose the 200 response,
        # restart tingd on the same data directory, and verify retry recovers the
        # original receipt with fresh nonce, identical key/body/credentials, and 1 message.
        lost = {"done": False}

        def send_rule(m, path, b):
            if m == "POST" and path == f"/v1/tings/{self.ting1}/messages" and not lost["done"]:
                lost["done"] = True
                return {
                    "kind": "forward_then_status",
                    "code": 502,
                    "body": b"secret-proxy-body-must-not-leak",
                    "on_forwarded": lambda status, raw: self.restart_tingd(),
                }
            return None

        self._reset_proxy()
        self.proxy.add_rule(send_rule)
        p = self.cli(
            "--json",
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "Single delivery check",
            env=self.env_a,
            stdin="piped body across restart",
        )
        self.assertNotIn("secret-proxy-body-must-not-leak", p.stderr)
        # Only normal server X-Ting-Warning (if any) may appear; zero retry progress lines!
        for line in p.stderr.splitlines():
            self.assertTrue(
                line.startswith("Warning: "),
                f"unexpected non-warning stderr line on --json send: {line!r}",
            )
        receipt = json.loads(p.stdout)
        self.assertTrue(receipt["commit"].startswith("cmt-"))

        with self.proxy._lock:
            posts = [
                r
                for r in self.proxy.captured_requests
                if r["method"] == "POST" and r["path"] == f"/v1/tings/{self.ting1}/messages"
            ]
        self.assertEqual(len(posts), 2, f"expected 2 send attempts, got {len(posts)}")
        self.assertEqual(posts[0]["body"], posts[1]["body"])
        self.assertEqual(posts[0]["headers"]["idempotency-key"], posts[1]["headers"]["idempotency-key"])
        self.assertEqual(posts[0]["headers"]["authorization"], posts[1]["headers"]["authorization"])
        self.assertEqual(posts[0]["headers"]["x-ting-identity"], posts[1]["headers"]["x-ting-identity"])
        n1 = self._extract_nonce(posts[0]["headers"].get("signature-input"))
        n2 = self._extract_nonce(posts[1]["headers"].get("signature-input"))
        self.assertTrue(n1 and n2 and n1 != n2, f"expected fresh nonces: {n1!r} vs {n2!r}")

        self._reset_proxy()
        msgs = self.cli(
            "messages", "--in", self.ting1, "--bodies", env=self.env_b, json_out=True
        )["items"]
        matching = [m for m in msgs if m["tldr"] == "Single delivery check"]
        self.assertEqual(len(matching), 1, f"duplicate message committed: {matching}")
        self.assertEqual(matching[0]["body"], "piped body across restart")

    def test_send_draft_recovery_changed_body_and_sticky_uncertainty(self):
        # 1. Ambiguous failure exhausting short budget keeps draft & --request-id; manual retry recovers once.
        short_env = dict(
            self.env_a,
            TING_TEST_ONE_SHOT_BUDGET_MS="250",
            TING_TEST_ONE_SHOT_BACKOFF_MS="80",
        )
        req_id = f"req-{secrets.token_hex(6)}"
        forwarded = {"done": False}

        def lose_all(m, path, b):
            if m == "POST" and path == f"/v1/tings/{self.ting1}/messages":
                if not forwarded["done"]:
                    forwarded["done"] = True
                    return {"kind": "forward_then_status", "code": 502, "body": b""}
                return {"kind": "status", "code": 502, "body": b""}
            return None

        self._reset_proxy()
        self.proxy.add_rule(lose_all)
        p = self.cli(
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "Draft recovery test",
            "--request-id",
            req_id,
            env=short_env,
            stdin="saved draft payload",
            expect_error="Outcome unknown:",
        )
        self.assertIn(f"--request-id {req_id}", p.stderr)
        self.assertIn("The body is kept", p.stderr)

        # Replaying with identical TLDR + --request-id (omitting --body/stdin) reuses kept draft and recovers receipt!
        self._reset_proxy()
        rec = self.cli(
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "Draft recovery test",
            "--request-id",
            req_id,
            env=self.env_a,
            json_out=True,
        )
        self.assertTrue(rec["commit"].startswith("cmt-"))

        # Changed body with the same request ID fails with 409 and does NOT duplicate.
        p_changed = self.cli(
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "Changed TLDR",
            "--body",
            "different body",
            "--request-id",
            req_id,
            env=self.env_a,
            expect_error="409",
        )
        self.assertIn("Not sent", p_changed.stderr)

        # Changed token with the same request ID and identical body also fails with 409 and does NOT duplicate.
        other_tok = self.cli("token", "mint", "--label", "other-tok", env=self.admin_env, json_out=True)["token"]
        other_env_a = dict(self.env_a, TING_TOKEN=other_tok)
        p_tok = self.cli(
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "Draft recovery test",
            "--body",
            "saved draft payload",
            "--request-id",
            req_id,
            env=other_env_a,
            expect_error="409",
        )
        self.assertIn("Not sent", p_tok.stderr)

        msgs = self.cli("messages", "--in", self.ting1, "--bodies", env=self.env_b, json_out=True)["items"]
        self.assertEqual(len([m for m in msgs if m["tldr"] == "Draft recovery test"]), 1)

        # 2. Sticky uncertainty: 502 then 401 unauthorized -> reports Outcome unknown (NOT Not sent) and keeps 401 cause.
        seq = [
            {"kind": "status", "code": 502, "body": b""},
            {
                "kind": "status",
                "code": 401,
                "body": json.dumps({"error": "unauthorized", "message": "token revoked"}),
                "headers": {"Content-Type": "application/json"},
            },
        ]
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: seq.pop(0)
            if m == "POST" and path == f"/v1/tings/{self.ting1}/messages" and seq
            else None
        )
        p_sticky = self.cli(
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "Sticky test",
            env=self.env_a,
            expect_error="Outcome unknown:",
        )
        self.assertIn("HTTP 401", p_sticky.stderr)
        self.assertNotIn("Not sent", p_sticky.stderr)

        # 3. Definite pre-send refusal exhaustion reports `Not sent` (NOT Outcome unknown).
        with socket.socket() as dead:
            dead.bind(("127.0.0.1", 0))
            dead_url = f"http://127.0.0.1:{dead.getsockname()[1]}"
            dead_env = dict(
                self.env_a,
                TING_URL=dead_url,
                TING_TEST_ONE_SHOT_BUDGET_MS="250",
                TING_TEST_ONE_SHOT_BACKOFF_MS="40",
            )
            p_unsent = self.cli(
                "send",
                "--in",
                self.ting1,
                "--to",
                self.actor_b,
                "--tldr",
                "Definitely unsent",
                env=dead_env,
                expect_error="Not sent (",
            )
            self.assertNotIn("Outcome unknown", p_unsent.stderr)

    def test_exec_lost_success_noop_sticky_and_no_retry_on_real_rejection(self):
        # 1. Effectful exec (file append + staged message): lose 200 + restart -> 1 append, 1 message!
        script = (
            f'echo "line-once" >> /log.txt; '
            f'ting send --to /log.txt --to {self.actor_b} --tldr "Exec appended"\n'
        )
        lost = {"done": False}

        def exec_rule(m, path, b):
            if m == "POST" and path == f"/v1/tings/{self.ting1}/exec" and not lost["done"]:
                lost["done"] = True
                return {
                    "kind": "forward_then_drop",
                    "on_forwarded": lambda status, raw: self.restart_tingd(),
                }
            return None

        self._reset_proxy()
        self.proxy.add_rule(exec_rule)
        res = self.cli("exec", "--in", self.ting1, env=self.env_a, stdin=script, json_out=True)
        self.assertEqual(res["exit_code"], 0)
        self.assertTrue(res["commit"].startswith("cmt-"))

        with self.proxy._lock:
            exec_posts = [
                r
                for r in self.proxy.captured_requests
                if r["method"] == "POST" and r["path"] == f"/v1/tings/{self.ting1}/exec"
            ]
        self.assertEqual(len(exec_posts), 2)
        self.assertEqual(exec_posts[0]["body"], exec_posts[1]["body"])
        self.assertEqual(exec_posts[0]["headers"]["idempotency-key"], exec_posts[1]["headers"]["idempotency-key"])
        self.assertNotEqual(
            self._extract_nonce(exec_posts[0]["headers"].get("signature-input")),
            self._extract_nonce(exec_posts[1]["headers"].get("signature-input")),
        )

        self._reset_proxy()
        cat = self.cli("exec", "--in", self.ting1, "--read-only", "cat /log.txt", env=self.env_a, json_out=True)
        self.assertEqual(cat["stdout"], "line-once\n")
        msgs = self.cli("messages", "--in", self.ting1, env=self.env_b, json_out=True)["items"]
        self.assertEqual(len([m for m in msgs if m["tldr"] == "Exec appended"]), 1)

        # 2. Net-zero / no-receipt exec after ambiguity -> Outcome unknown, never exits 0 or claims rolled back!
        noop_fault = {"done": False}
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: (noop_fault.__setitem__("done", True) or {"kind": "status", "code": 502, "body": b""})
            if m == "POST" and path == f"/v1/tings/{self.ting1}/exec" and not noop_fault["done"]
            else None
        )
        p_noop = self.cli(
            "exec",
            "--in",
            self.ting1,
            "--request-id",
            "noopreq1",
            "echo nothing-staged",
            env=self.env_a,
            expect_error="Outcome unknown",
        )
        self.assertIn("noopreq1", p_noop.stderr)
        self.assertNotIn("rolled back", p_noop.stderr)

        # 3. Later structure rejection after ambiguity -> Outcome unknown, NOT rolled back!
        rej_seq = [
            {"kind": "status", "code": 502, "body": b""},
            {
                "kind": "status",
                "code": 422,
                "body": json.dumps(
                    {"error": "structure", "committed": False, "findings": [{"path": "/x", "message": "bad"}]}
                ),
                "headers": {"Content-Type": "application/json"},
            },
        ]
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: rej_seq.pop(0)
            if m == "POST" and path == f"/v1/tings/{self.ting1}/exec" and rej_seq
            else None
        )
        p_after = self.cli(
            "exec",
            "--in",
            self.ting1,
            "echo x > /x",
            env=self.env_a,
            expect_error="Outcome unknown",
        )
        self.assertNotIn("rolled back", p_after.stderr)

        # 4. Definitive nonzero shell exit is NOT retried (1 POST only) and preserves exit code.
        self._reset_proxy()
        p_nz = subprocess.run(
            [BIN / "ting", "exec", "--in", self.ting1, "echo fail >&2; exit 7"],
            env=self.env_a,
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        self.assertEqual(p_nz.returncode, 7)
        with self.proxy._lock:
            nz_posts = [r for r in self.proxy.captured_requests if r["path"].endswith("/exec")]
        self.assertEqual(len(nz_posts), 1)

        # 5. `ting exec --read-only` retries across 502 and succeeds.
        ro_fault = {"done": False}
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: (ro_fault.__setitem__("done", True) or {"kind": "status", "code": 502, "body": b""})
            if m == "POST" and path == f"/v1/tings/{self.ting1}/exec" and not ro_fault["done"]
            else None
        )
        ro = self.cli("exec", "--in", self.ting1, "--read-only", "cat /log.txt", env=self.env_a, json_out=True)
        self.assertEqual(ro["stdout"], "line-once\n")

    def test_keyed_resource_subscription_copy_and_upload_commit_retries(self):
        # Seed a file for meta, copy, and subscribe tests.
        self.cli("exec", "--in", self.ting1, "echo seed > /seed.txt", env=self.env_a, json_out=True)

        # 1. Keyed resource write: meta --set with lost 200 + restart -> succeeds once.
        meta_lost = {"done": False}
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: (
                meta_lost.__setitem__("done", True)
                or {
                    "kind": "forward_then_status",
                    "code": 502,
                    "body": b"",
                    "on_forwarded": lambda s, r: self.restart_tingd(),
                }
            )
            if m == "POST" and path == f"/v1/tings/{self.ting1}/resources" and not meta_lost["done"]
            else None
        )
        meta_out = self.cli(
            "meta", "--in", self.ting1, "/seed.txt", "--set", "owner_note=ok", env=self.env_a, json_out=True
        )
        self.assertTrue(meta_out["commit"].startswith("cmt-"))

        # 2. Keyed workflow create with piped stdin + lost 200 + restart -> 1 workflow created.
        wf_lost = {"done": False}
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: (
                wf_lost.__setitem__("done", True)
                or {
                    "kind": "forward_then_status",
                    "code": 502,
                    "body": b"",
                    "on_forwarded": lambda s, r: self.restart_tingd(),
                }
            )
            if m == "POST" and path == f"/v1/tings/{self.ting1}/resources" and not wf_lost["done"]
            else None
        )
        wf = self.cli(
            "workflow",
            "create",
            "--in",
            self.ting1,
            "/task1.md",
            env=self.env_a,
            stdin="Review retry contract\n",
            json_out=True,
        )
        self.assertTrue(wf["commit"].startswith("cmt-"))
        self._reset_proxy()
        wf_list = self.cli("workflow", "list", "--in", self.ting1, env=self.env_a, json_out=True)["items"]
        self.assertEqual(len([w for w in wf_list if w["path"] == "/task1.md"]), 1)

        # 3. Keyed subscription with lost 200 + restart -> 1 subscription.
        sub_lost = {"done": False}
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: (
                sub_lost.__setitem__("done", True)
                or {
                    "kind": "forward_then_status",
                    "code": 502,
                    "body": b"",
                    "on_forwarded": lambda s, r: self.restart_tingd(),
                }
            )
            if m == "POST" and path == f"/v1/tings/{self.ting1}/subscriptions" and not sub_lost["done"]
            else None
        )
        sub = self.cli(
            "feed", "subscribe", "--in", self.ting1, "/seed.txt", "--because", "watch", env=self.env_a, json_out=True
        )
        self.assertTrue(sub["commit"].startswith("cmt-"))

        # 4. Within-ting copy with lost 200 + restart -> succeeds once.
        cp_lost = {"done": False}
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: (
                cp_lost.__setitem__("done", True)
                or {
                    "kind": "forward_then_status",
                    "code": 502,
                    "body": b"",
                    "on_forwarded": lambda s, r: self.restart_tingd(),
                }
            )
            if m == "POST" and path == f"/v1/tings/{self.ting1}/copy" and not cp_lost["done"]
            else None
        )
        cp_res = self.cli("cp", f"{self.ting1}:/seed.txt", f"{self.ting1}:/seed-copy.txt", env=self.env_a, json_out=True)
        self.assertTrue(cp_res["commit"].startswith("cmt-"))

        # 5. Upload commit: forward commits, lose 200, RESTART tingd (staging vanishes!), retry recovers receipt!
        local_file = Path(self.tmp) / "upload.txt"
        local_file.write_text("uploaded payload across commit restart\n")
        commit_lost = {"done": False}
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: (
                commit_lost.__setitem__("done", True)
                or {
                    "kind": "forward_then_status",
                    "code": 502,
                    "body": b"",
                    "on_forwarded": lambda s, r: self.restart_tingd(),
                }
            )
            if m == "POST" and "/transfers/" in path and path.endswith("/commit") and not commit_lost["done"]
            else None
        )
        up = self.cli("cp", str(local_file), f"{self.ting1}:/uploaded.txt", env=self.env_a, json_out=True)
        self.assertTrue(up["commit"].startswith("cmt-"))
        self._reset_proxy()
        dl = self.cli("cp", f"{self.ting1}:/uploaded.txt", "-", env=self.env_a)
        self.assertEqual(dl.stdout, "uploaded payload across commit restart\n")

        # 6. Upload commit where staging vanished BEFORE any ambiguous commit attempt -> Transfer interrupted!
        vanish_clean = {"done": False}
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: (
                vanish_clean.__setitem__("done", True)
                or (self.restart_tingd() or None)
            )
            if m == "POST" and "/transfers/" in path and path.endswith("/commit") and not vanish_clean["done"]
            else None
        )
        p_int = self.cli(
            "cp",
            str(local_file),
            f"{self.ting1}:/uncommitted.txt",
            env=self.env_a,
            expect_error="Transfer interrupted",
        )
        self.assertNotIn("Outcome unknown", p_int.stderr)

        # 7. Upload commit where attempt 1 was ambiguous (502) and then staging vanished (404 not_found) -> Outcome unknown!
        vanish_ambig = {"done": False}
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: (
                vanish_ambig.__setitem__("done", True)
                or (self.restart_tingd() or {"kind": "status", "code": 502, "body": b""})
            )
            if m == "POST" and "/transfers/" in path and path.endswith("/commit") and not vanish_ambig["done"]
            else None
        )
        p_amb = self.cli(
            "cp",
            str(local_file),
            f"{self.ting1}:/ambiguous.txt",
            env=self.env_a,
            expect_error="Outcome unknown",
        )
        self.assertIn("Inspect the destination", p_amb.stderr)

    def test_repeatable_writes_close_revoke_and_archive_ting(self):
        # 1. `ting iam close` with lost 200 + restart: re-signs with original keys, gets receipt, retires keys once!
        _, env_c = self.make_actor("charlie", [self.ting1])
        close_lost = {"done": False}
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: (
                close_lost.__setitem__("done", True)
                or {
                    "kind": "forward_then_status",
                    "code": 502,
                    "body": b"",
                    "on_forwarded": lambda s, r: self.restart_tingd(),
                }
            )
            if m == "POST" and path == "/v1/iam/close" and not close_lost["done"]
            else None
        )
        closed = self.cli("iam", "close", "--reason", "done", env=env_c, json_out=True)
        self.assertIsInstance(closed["closed_ms"], int)
        # Keys should now be retired on disk.
        key_files = list(Path(env_c["TING_CONFIG_DIR"]).rglob("*.key"))
        self.assertEqual(key_files, [], f"expected local keys retired after close: {key_files}")

        # 2. `ting token revoke <id>` with lost 200 + restart -> succeeds!
        self._reset_proxy()
        extra = self.cli("token", "mint", "--label", "temp", env=self.admin_env, json_out=True)
        rev_lost = {"done": False}
        self.proxy.add_rule(
            lambda m, path, b: (
                rev_lost.__setitem__("done", True)
                or {
                    "kind": "forward_then_status",
                    "code": 502,
                    "body": b"",
                    "on_forwarded": lambda s, r: self.restart_tingd(),
                }
            )
            if m == "DELETE" and path == f"/v1/admin/tokens/{extra['id']}" and not rev_lost["done"]
            else None
        )
        rev = self.cli("token", "revoke", extra["id"], env=self.admin_env, json_out=True)
        self.assertEqual(rev["revoked"], extra["id"])

        # 3. `ting archive <ting>` with lost 200 + restart -> succeeds!
        self._reset_proxy()
        t_arch = self.cli(
            "create", "--title", "ArchiveMe", "--welcome", "Bye", env=self.user_base_env, json_out=True
        )["id"]
        arch_lost = {"done": False}
        self.proxy.add_rule(
            lambda m, path, b: (
                arch_lost.__setitem__("done", True)
                or {
                    "kind": "forward_then_status",
                    "code": 502,
                    "body": b"",
                    "on_forwarded": lambda s, r: self.restart_tingd(),
                }
            )
            if m == "POST" and path == f"/v1/tings/{t_arch}/archive" and not arch_lost["done"]
            else None
        )
        archived = self.cli("archive", t_arch, env=self.user_base_env, json_out=True)
        self.assertEqual(archived["state"], "archived")

    def test_unproven_writes_never_replay_on_ambiguous_failure_and_preserve_raw_manifest(self):
        cases = [
            ("create", ["create", "--title", "NoDup", "--welcome", "Hi"], self.user_base_env, None, "/v1/tings", "ting list"),
            ("mint", ["token", "mint", "--label", "NoDup"], self.admin_env, None, "/v1/admin/tokens", "ting token list"),
            ("revoke-all", ["token", "revoke-all"], self.admin_env, None, "/v1/admin/tokens/revoke-all", "ting token list"),
            ("join", ["join", self.ting1], self.env_a, None, f"/v1/tings/{self.ting1}/join", "ting status"),
            ("update", ["update", self.ting1, "--title", "New"], self.user_base_env, None, f"/v1/tings/{self.ting1}", "ting read"),
            ("automation-stop", ["automation", "stop", "--in", self.ting1], self.env_a, None, f"/v1/tings/{self.ting1}/automation", "ting automation"),
            ("restricted", ["restricted"], self.user_base_env, '{"actions":["resource.read"],"actions":["*"]}', "/v1/tokens/restrict", "Outcome unknown"),
        ]
        for label, args, env, stdin, expected_path, check_hint in cases:
            self._reset_proxy()
            self.proxy.add_rule(
                lambda m, path, b, ep=expected_path: {"kind": "status", "code": 502, "body": b""}
                if path == ep
                else None
            )
            p = self.cli(*args, env=env, stdin=stdin, expect_error="Outcome unknown")
            self.assertIn(check_hint, p.stderr, f"{label}: missing check hint in {p.stderr!r}")
            with self.proxy._lock:
                matching = [r for r in self.proxy.captured_requests if r["path"] == expected_path]
            self.assertEqual(len(matching), 1, f"{label}: unproven write must NOT retry after 502, saw {len(matching)}")
            if label == "restricted":
                # Raw manifest with duplicate keys preserved verbatim!
                self.assertEqual(matching[0]["body"].decode(), stdin)

    def test_signals_during_backoff_and_stdin_cp_interruption(self):
        # 1. SIGTERM during backoff sleep (Retry-After: 3, strictly below 8s budget)
        # genuinely interrupts the sleeping process with no second request.
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: {
                "kind": "status",
                "code": 503,
                "body": b"",
                "headers": {"Retry-After": "3"},
            }
            if m == "GET" and path.startswith("/v1/tings")
            else None
        )
        proc = subprocess.Popen(
            [BIN / "ting", "--json", "list"],
            env=self.env_a,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.procs.append(proc)
        _wait_until(
            lambda: len(self.proxy.captured_requests) >= 1,
            timeout=5.0,
            msg="first GET /v1/tings did not arrive",
        )
        time.sleep(0.15)
        self.assertIsNone(proc.poll(), "process should still be sleeping in backoff before SIGTERM")
        t0 = time.monotonic()
        proc.terminate()
        out, _ = proc.communicate(timeout=3.0)
        elapsed = time.monotonic() - t0
        self.assertLess(elapsed, 2.0)
        if os.name == "posix":
            self.assertEqual(proc.returncode, -signal.SIGTERM)
        else:
            self.assertNotEqual(proc.returncode, 0)
        self.assertEqual(out, "")
        time.sleep(0.15)
        with self.proxy._lock:
            self.assertEqual(len(self.proxy.captured_requests), 1)

        # 2. Stdin `ting cp -` interrupted mid-stream exits promptly and never rereads or duplicates.
        self._reset_proxy()
        cp_proc = subprocess.Popen(
            [BIN / "ting", "cp", "-", f"{self.ting1}:/stream-abort.bin"],
            env=self.env_a,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        self.procs.append(cp_proc)
        cp_proc.stdin.write(b"partial-chunk")
        cp_proc.stdin.flush()
        time.sleep(0.15)
        cp_proc.terminate()
        cp_proc.communicate(timeout=3.0)
        self.assertNotEqual(cp_proc.returncode, 0)

    def test_first_200_invalid_shape_and_valid_receiptless_noops(self):
        # 1. Exhaust a send on 502 to create a draft, then replay with proxy returning
        # 200 {"error":"upstream unavailable"} without forwarding: must exit nonzero,
        # print empty stdout, keep the draft intact, make only 1 POST, and NOT leak
        # the raw proxy error message.
        self._reset_proxy()
        fast_env = dict(self.env_a, TING_TEST_ONE_SHOT_BUDGET_MS="500")
        self.proxy.add_rule(
            lambda m, path, b: {"kind": "status", "code": 502, "body": b""}
            if m == "POST" and path == f"/v1/tings/{self.ting1}/messages"
            else None
        )
        p = self.cli(
            "--json",
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "b1-send",
            "--request-id",
            "b1-key-1",
            env=fast_env,
            stdin="draft-must-survive",
            expect_error="Outcome unknown",
        )
        self.assertEqual(p.stdout, "")
        self.assertIn(f"--in {self.ting1}", p.stderr)
        self.assertIn("--request-id b1-key-1", p.stderr)
        drafts_dir = Path(self.env_a["TING_CONFIG_DIR"]) / "drafts"
        self.assertEqual(len(list(drafts_dir.iterdir())), 1)

        # Replay against a proxy returning 200 error envelope on the first attempt.
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: {
                "kind": "status",
                "code": 200,
                "body": b'{"error":"upstream unavailable"}',
                "headers": {"Content-Type": "application/json"},
            }
            if m == "POST" and path == f"/v1/tings/{self.ting1}/messages"
            else None
        )
        p = self.cli(
            "--json",
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "b1-send",
            "--request-id",
            "b1-key-1",
            env=self.env_a,
            expect_error="Outcome unknown",
        )
        self.assertEqual(p.stdout, "")
        self.assertNotIn("upstream unavailable", p.stderr)
        self.assertEqual(len(list(drafts_dir.iterdir())), 1, "draft must NOT be deleted on invalid 200")
        with self.proxy._lock:
            msg_posts = [
                r for r in self.proxy.captured_requests
                if r["method"] == "POST" and r["path"] == f"/v1/tings/{self.ting1}/messages"
            ]
        self.assertEqual(len(msg_posts), 1, "invalid 200 must be terminal (no extra write)")

        # Clear proxy and recover cleanly with the preserved draft.
        self._reset_proxy()
        receipt = self.cli(
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "b1-send",
            "--request-id",
            "b1-key-1",
            env=self.env_a,
            json_out=True,
        )
        self.assertTrue(receipt.get("commit"))
        self.assertEqual(len(list(drafts_dir.iterdir())), 0)
        msgs = self.cli("messages", "--in", self.ting1, "--bodies", env=self.env_a, json_out=True)["items"]
        self.assertEqual([m["body"] for m in msgs if m["tldr"] == "b1-send"], ["draft-must-survive"])

        # 2. First-attempt 200 {} rejected with Outcome unknown & 1 write across other mutations.
        upload_src = Path(self.tmp) / "b1-upload.bin"
        upload_src.write_bytes(b"hello-b1-upload")
        ting_arch = self.cli(
            "create", "--title", "Arch200", "--welcome", "w", env=self.user_base_env, json_out=True
        )["id"]
        tok_rev = self.cli("token", "mint", "--label", "rev200", env=self.admin_env, json_out=True)["id"]
        cases = [
            (
                "exec",
                ["--json", "exec", "--in", self.ting1, "--request-id", "b1-exec-1", "echo hi >/b1.txt"],
                self.env_a,
                lambda m, p: m == "POST" and p == f"/v1/tings/{self.ting1}/exec",
            ),
            (
                "cp commit",
                ["--json", "cp", str(upload_src), f"{self.ting1}:/b1-upload.bin"],
                self.env_a,
                lambda m, p: m == "POST" and p.endswith("/commit"),
            ),
            (
                "create",
                ["--json", "create", "--title", "Bad200", "--welcome", "w"],
                self.user_base_env,
                lambda m, p: m == "POST" and p == "/v1/tings",
            ),
            (
                "archive",
                ["--json", "archive", ting_arch],
                self.user_base_env,
                lambda m, p: m == "POST" and p == f"/v1/tings/{ting_arch}/archive",
            ),
            (
                "token revoke",
                ["--json", "token", "revoke", tok_rev],
                self.admin_env,
                lambda m, p: m == "DELETE" and p == f"/v1/admin/tokens/{tok_rev}",
            ),
        ]
        for label, args, env, pred in cases:
            self._reset_proxy()
            self.proxy.add_rule(
                lambda m, path, b, pr=pred: {
                    "kind": "status",
                    "code": 200,
                    "body": b"{}",
                    "headers": {"Content-Type": "application/json"},
                }
                if pr(m, path)
                else None
            )
            p = self.cli(*args, env=env, expect_error="Outcome unknown")
            self.assertEqual(p.stdout, "", f"{label}: must not print invalid 200 body")
            with self.proxy._lock:
                hits = [r for r in self.proxy.captured_requests if pred(r["method"], r["path"])]
            self.assertEqual(len(hits), 1, f"{label}: invalid 200 must make 1 attempt, saw {len(hits)}")

        # 3. Clean first-attempt valid receiptless responses (no-ops and nonzero shell exit) succeed.
        self._reset_proxy()
        noop_exec = self.cli("exec", "--in", self.ting1, "echo clean-noop", env=self.env_a)
        self.assertEqual(noop_exec.stdout, "clean-noop\n")
        fail_exec = subprocess.run(
            [BIN / "ting", "exec", "--in", self.ting1, "echo bad; exit 7"],
            env=self.env_a,
            capture_output=True,
            text=True,
            timeout=15,
        )
        self.assertEqual(fail_exec.returncode, 7)
        self.assertEqual(fail_exec.stdout, "bad\n")
        self.cli("exec", "--in", self.ting1, "echo x >/noop-meta.md", env=self.env_a)
        self.cli("meta", f"{self.ting1}:/noop-meta.md", "--set", "k=v", env=self.env_a, json_out=True)
        # Second identical meta --set is a receiptless server no-op and must still succeed.
        same_meta = self.cli(
            "meta", f"{self.ting1}:/noop-meta.md", "--set", "k=v", env=self.env_a, json_out=True
        )
        self.assertEqual(same_meta["path"], "/noop-meta.md")
        # Second identical subscribe is a receiptless server no-op and must still succeed.
        sub1 = self.cli("feed", "subscribe", "/noop-meta.md", "--in", self.ting1, env=self.env_a, json_out=True)
        sub2 = self.cli("feed", "subscribe", "/noop-meta.md", "--in", self.ting1, env=self.env_a, json_out=True)
        self.assertEqual(sub1["id"], sub2["id"])

    def test_ambiguous_send_and_exec_scope_pinning_and_draft_isolation(self):
        # Create a second ting B where recipient B is also joined.
        ting2 = self.cli(
            "create", "--title", "Secondary", "--welcome", "Welcome B", env=self.user_base_env, json_out=True
        )["id"]
        self.cli("join", ting2, env=self.env_b, json_out=True)

        # Actor A is currently joined ONLY to ting1. Send an implicit DM (no --in),
        # forward the first POST to tingd (so ting1 commits it), then force 502s until
        # budget exhausts so the CLI prints Outcome unknown + saves the private draft.
        forwarded = {"done": False}

        def lose_then_502(m, path, b):
            if m == "POST" and path == f"/v1/tings/{self.ting1}/messages":
                if not forwarded["done"]:
                    forwarded["done"] = True
                    return {"kind": "forward_then_status", "code": 502, "body": b""}
                return {"kind": "status", "code": 502, "body": b""}
            return None

        self._reset_proxy()
        self.proxy.add_rule(lose_then_502)
        fast_env = dict(self.env_a, TING_TEST_ONE_SHOT_BUDGET_MS="500")
        p = self.cli(
            "send",
            "--to",
            self.actor_b,
            "--tldr",
            "private-dm",
            "--request-id",
            "scope-pin-1",
            env=fast_env,
            stdin="top-secret-for-ting1-only",
            expect_error="Outcome unknown",
        )
        self.assertIn(f"--in {self.ting1}", p.stderr)
        self.assertIn("--request-id scope-pin-1", p.stderr)

        # Switch actor A's sole joined ting from ting1 to ting2!
        self._reset_proxy()
        self.cli("leave", self.ting1, env=self.env_a, json_out=True)
        self.cli("join", ting2, env=self.env_a, json_out=True)

        # Rerunning the implicit command with the same --request-id (no --in, no body)
        # MUST refuse locally before making any POST /messages to ting2!
        self._reset_proxy()
        refused = self.cli(
            "send",
            "--to",
            self.actor_b,
            "--tldr",
            "private-dm",
            "--request-id",
            "scope-pin-1",
            env=self.env_a,
            expect_error=self.ting1,
        )
        self.assertIn("Refusing to reuse", refused.stderr)
        with self.proxy._lock:
            posts_to_t2 = [
                r for r in self.proxy.captured_requests
                if r["method"] == "POST" and r["path"] == f"/v1/tings/{ting2}/messages"
            ]
        self.assertEqual(len(posts_to_t2), 0, "must not POST ambiguous draft to another ting")

        # Even passing explicit --in ting2 with a new --body refuses reusing an ambiguous key.
        self._reset_proxy()
        self.cli(
            "send",
            "--in",
            ting2,
            "--to",
            self.actor_b,
            "--tldr",
            "private-dm",
            "--body",
            "override",
            "--request-id",
            "scope-pin-1",
            env=self.env_a,
            expect_error="Refusing to reuse",
        )
        msgs_t2 = self.cli("messages", "--in", ting2, "--bodies", env=self.env_b, json_out=True)["items"]
        self.assertEqual([m for m in msgs_t2 if m["tldr"] == "private-dm"], [])

        # While actor A has still left ting1, following the pinned guidance gets a real
        # 403 from tingd before receipt lookup. Because the saved draft records prior
        # ambiguity, CLI MUST report `Outcome unknown` (never `Not sent`), preserve the
        # 403 cause and pinned scope/key guidance, and keep the original draft intact.
        self._reset_proxy()
        p403 = self.cli(
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "private-dm",
            "--request-id",
            "scope-pin-1",
            env=self.env_a,
            expect_error="Outcome unknown",
        )
        self.assertNotIn("Not sent", p403.stderr)
        self.assertIn("403", p403.stderr)
        self.assertIn(f"--in {self.ting1}", p403.stderr)
        self.assertIn("--request-id scope-pin-1", p403.stderr)

        # Even if a rejected manual retry supplies a different body, the original
        # ambiguous draft body must NOT be overwritten.
        p403_alt = self.cli(
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "private-dm",
            "--body",
            "different-body-on-rejected-retry",
            "--request-id",
            "scope-pin-1",
            env=self.env_a,
            expect_error="Outcome unknown",
        )
        self.assertNotIn("Not sent", p403_alt.stderr)
        self.assertIn("403", p403_alt.stderr)

        # Rejoin ting1 and follow the pinned guidance `--in <ting1> --request-id scope-pin-1`
        # without supplying stdin/body: recovers the original receipt with 1 copy in ting1, 0 in ting2.
        self.cli("join", self.ting1, env=self.env_a, json_out=True)
        recovered = self.cli(
            "send",
            "--in",
            self.ting1,
            "--to",
            self.actor_b,
            "--tldr",
            "private-dm",
            "--request-id",
            "scope-pin-1",
            env=self.env_a,
            json_out=True,
        )
        self.assertTrue(recovered.get("commit"))
        msgs_t1 = self.cli("messages", "--in", self.ting1, "--bodies", env=self.env_b, json_out=True)["items"]
        matching_t1 = [m for m in msgs_t1 if m["tldr"] == "private-dm"]
        self.assertEqual(len(matching_t1), 1)
        self.assertEqual(matching_t1[0]["body"], "top-secret-for-ting1-only")

        # Implicit exec ambiguous guidance also includes the resolved `--in <ting>`.
        self.cli("leave", ting2, env=self.env_a, json_out=True)
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: {"kind": "status", "code": 502, "body": b""}
            if m == "POST" and path == f"/v1/tings/{self.ting1}/exec"
            else None
        )
        p_exec = self.cli(
            "exec",
            "--request-id",
            "exec-pin-1",
            "echo x >/exec-pin.txt",
            env=fast_env,
            expect_error="Outcome unknown",
        )
        self.assertIn(f"--in {self.ting1}", p_exec.stderr)
        self.assertIn("--request-id exec-pin-1", p_exec.stderr)

    def test_status_rejects_malformed_200_and_proxy_4xx_envelopes(self):
        # Real /v1/tings probe succeeds, while proxy overrides /v1/status with
        # bogus 200 or non-identity 4xx error envelopes. None may exit 0 or print
        # token.valid: true / empty {}.
        bad_responses = [
            ("200 empty", 200, b"{}"),
            ("200 error envelope", 200, b'{"error":"upstream"}'),
            ("404 unknown route", 404, b'{"error":"not_found","message":"unknown route"}'),
            ("403 proxy denied", 403, b'{"error":"access_denied","message":"proxy denied"}'),
        ]
        for label, code, body in bad_responses:
            self._reset_proxy()
            self.proxy.add_rule(
                lambda m, path, b, c=code, raw=body: {
                    "kind": "status",
                    "code": c,
                    "body": raw,
                    "headers": {"Content-Type": "application/json"},
                }
                if m == "GET" and path.startswith("/v1/status")
                else None
            )
            p = self.cli("--json", "status", env=self.env_a, expect_error="/v1/status")
            self.assertEqual(p.stdout, "", f"{label}: must not emit misleading JSON stdout")

    def test_automation_test_apply_post_commit_401_warns_without_hiding_auth_error(self):
        # Install a real automation that writes /auto-applied.txt, enable it, then
        # forward `automation test --apply` to tingd and override the response with
        # 401 (simulating post-commit access recheck failure): must make 1 POST (no
        # retry), preserve the 401 auth error, warn the caller to inspect runs after
        # restoring access, and confirm the server really committed the run.
        self._reset_proxy()
        script = (
            "mkdir -p /.config/scripts/automations\n"
            "cat <<'EOF' > /.config/scripts/automations/demo.py\n"
            '"""Record test apply."""\n'
            "from pathlib import Path\n"
            "from ting import subscribe\n"
            '@subscribe("/trigger.txt", events="resource")\n'
            "def on_change(event):\n"
            '    Path("/auto-applied.txt").write_text("applied\\n")\n'
            "EOF\n"
            "echo go > /trigger.txt\n"
        )
        self.cli("exec", "--in", self.ting1, env=self.env_a, stdin=script)
        self.cli(
            "automation",
            "enable",
            "demo",
            "--allow",
            "resource.write",
            "--in",
            self.ting1,
            env=self.env_a,
            json_out=True,
        )
        status = self.cli("automation", "status", "--in", self.ting1, env=self.env_a, json_out=True)
        ev_seq = str(status["head"])

        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: {
                "kind": "forward_then_status",
                "code": 401,
                "body": b'{"error":"unauthorized","message":"token revoked"}',
                "headers": {"Content-Type": "application/json"},
            }
            if m == "POST" and path == f"/v1/tings/{self.ting1}/automation"
            else None
        )
        p = self.cli(
            "automation",
            "test",
            "demo",
            "--event",
            ev_seq,
            "--apply",
            "--in",
            self.ting1,
            env=self.env_a,
            expect_error="token revoked",
        )
        self.assertIn("may already have run and committed handler effects", p.stderr)
        self.assertIn(f"ting automation runs --in {self.ting1}", p.stderr)
        with self.proxy._lock:
            posts = [
                r for r in self.proxy.captured_requests
                if r["method"] == "POST" and r["path"] == f"/v1/tings/{self.ting1}/automation"
            ]
        self.assertEqual(len(posts), 1, "401 must never retry")

        # Verify the server actually recorded the run and committed /auto-applied.txt.
        self._reset_proxy()
        runs = self.cli("automation", "runs", "--in", self.ting1, env=self.env_a, json_out=True)["items"]
        self.assertTrue(any(r.get("name") == "demo" and r.get("status") == "succeeded" for r in runs))
        content = self.cli("exec", "--read-only", "--in", self.ting1, "cat /auto-applied.txt", env=self.env_a)
        self.assertEqual(content.stdout, "applied\n")

        # Definite 400 validation error must NOT carry the post-commit auth warning.
        self._reset_proxy()
        self.proxy.add_rule(
            lambda m, path, b: {
                "kind": "status",
                "code": 400,
                "body": b'{"error":"invalid_input","message":"bad event"}',
                "headers": {"Content-Type": "application/json"},
            }
            if m == "POST" and path == f"/v1/tings/{self.ting1}/automation"
            else None
        )
        p400 = self.cli(
            "automation",
            "test",
            "demo",
            "--event",
            "1",
            "--apply",
            "--in",
            self.ting1,
            env=self.env_a,
            expect_error="bad event",
        )
        self.assertNotIn("may already have run", p400.stderr)


class _ServiceWs:
    """Minimal RFC 6455 client for testing /v1/service without external dependencies."""

    def __init__(self, sock, initial_buf=b""):
        self.sock = sock
        self.buf = bytearray(initial_buf)

    @classmethod
    def connect(cls, host, port, path, headers):
        sock = socket.create_connection((host, port), timeout=10.0)
        key = base64.b64encode(os.urandom(16)).decode("ascii")
        lines = [
            f"GET {path} HTTP/1.1",
            f"Host: {host}:{port}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}",
            "Sec-WebSocket-Version: 13",
            "Sec-WebSocket-Protocol: ting.service.1",
        ]
        for k, v in headers.items():
            lines.append(f"{k}: {v}")
        req = ("\r\n".join(lines) + "\r\n\r\n").encode("utf-8")
        sock.sendall(req)
        raw = bytearray()
        while b"\r\n\r\n" not in raw:
            chunk = sock.recv(4096)
            if not chunk:
                sock.close()
                raise AssertionError(f"EOF during websocket upgrade: {raw!r}")
            raw.extend(chunk)
        split = raw.index(b"\r\n\r\n")
        head = raw[:split].decode("utf-8", errors="replace")
        rest = bytes(raw[split + 4:])
        status_line = head.splitlines()[0]
        if " 101 " not in status_line:
            sock.close()
            raise AssertionError(f"Expected 101 Switching Protocols, got: {head!r}")
        return cls(sock, rest)

    def _read_exact(self, n, timeout=10.0):
        self.sock.settimeout(timeout)
        while len(self.buf) < n:
            chunk = self.sock.recv(max(4096, n - len(self.buf)))
            if not chunk:
                return None
            self.buf.extend(chunk)
        out = bytes(self.buf[:n])
        del self.buf[:n]
        return out

    def send_text(self, text):
        payload = text.encode("utf-8")
        mask = os.urandom(4)
        header = bytearray([0x81])
        length = len(payload)
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        header.extend(mask)
        masked = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
        self.sock.sendall(bytes(header) + masked)

    def recv_event(self, timeout=10.0):
        """Returns ('text', str) or ('close', (code, reason)) or ('eof', None)."""
        while True:
            hdr = self._read_exact(2, timeout=timeout)
            if hdr is None:
                return ("eof", None)
            opcode = hdr[0] & 0x0F
            masked = (hdr[1] & 0x80) != 0
            length = hdr[1] & 0x7F
            if length == 126:
                ext = self._read_exact(2, timeout=timeout)
                if ext is None:
                    return ("eof", None)
                length = struct.unpack("!H", ext)[0]
            elif length == 127:
                ext = self._read_exact(8, timeout=timeout)
                if ext is None:
                    return ("eof", None)
                length = struct.unpack("!Q", ext)[0]
            mask = self._read_exact(4, timeout=timeout) if masked else None
            payload = self._read_exact(length, timeout=timeout) if length else b""
            if payload is None:
                return ("eof", None)
            if mask is not None:
                payload = bytes(b ^ mask[i & 3] for i, b in enumerate(payload))
            if opcode == 0x1:
                return ("text", payload.decode("utf-8"))
            if opcode == 0x8:
                if len(payload) >= 2:
                    code = struct.unpack("!H", payload[:2])[0]
                    reason = payload[2:].decode("utf-8", errors="replace")
                    return ("close", (code, reason))
                return ("close", None)
            if opcode == 0x9:
                # Pong reply
                mask_p = os.urandom(4)
                p = bytearray([0x8A, 0x80 | len(payload)])
                p.extend(mask_p)
                p.extend(bytes(b ^ mask_p[i & 3] for i, b in enumerate(payload)))
                self.sock.sendall(bytes(p))
                continue
            if opcode == 0xA:
                continue

    def assert_no_frame(self, wait=0.25):
        self.sock.settimeout(wait)
        try:
            chunk = self.sock.recv(1)
        except socket.timeout:
            return
        if chunk:
            raise AssertionError(f"Expected no frame on service socket, got byte {chunk!r}")

    def close(self):
        with contextlib.suppress(OSError):
            self.sock.close()


class ServiceCallRestarts(unittest.TestCase):
    """End-to-end restart recovery test for Slice 4 (ting services invoke & lookup)."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="ting-svc-restarts-")
        self.data_dir = str(Path(self.tmp) / "data")
        os.makedirs(self.data_dir, exist_ok=True)
        self.admin_token = secrets.token_hex(16)
        self.server = None
        self.addCleanup(self._cleanup)
        self._start_tingd()

        self.admin_env = dict(
            ENV,
            TING_URL=self.server_url,
            TING_ADMIN_TOKEN=self.admin_token,
            TING_CONFIG_DIR=str(Path(self.tmp) / "cfg-admin"),
        )
        minted = self.cli("token", "mint", "--label", "svc-restart", env=self.admin_env, json_out=True)
        self.user_token = minted["token"]
        self.base_env = dict(ENV, TING_URL=self.server_url, TING_TOKEN=self.user_token)
        self.ting = self.cli(
            "create", "--title", "ServicesRestart", "--welcome", "Welcome",
            env=self.base_env, json_out=True,
        )["id"]
        self.svc_iam, self.svc_env = self.make_actor("svc", "service:restart-demo")
        self.caller_iam, self.caller_env = self.make_actor("caller", "agent:restart-caller")

    def _cleanup(self):
        _stop(self.server)
        self.server = None
        for root, dirs, files in os.walk(self.tmp, topdown=False):
            for f in files:
                with contextlib.suppress(OSError):
                    os.unlink(os.path.join(root, f))
            for d in dirs:
                with contextlib.suppress(OSError):
                    os.rmdir(os.path.join(root, d))
        with contextlib.suppress(OSError):
            os.rmdir(self.tmp)

    def _start_tingd(self, port=0):
        env = dict(ENV, TING_ADMIN_TOKEN=self.admin_token)
        self.server = subprocess.Popen(
            [BIN / "tingd", "--data-dir", self.data_dir, "--listen", f"127.0.0.1:{port}"],
            env=env,
            stderr=subprocess.PIPE,
            bufsize=0,
        )
        ready = _read_line(self.server.stderr, timeout=10.0).strip()
        self.assertIn("listening on", ready, f"tingd failed to start: {ready!r}")
        self.server_url = ready.split()[-1]
        self.server_port = int(self.server_url.rsplit(":", 1)[1])

    def cli(self, *args, env=None, json_out=False):
        cmd = [BIN / "ting"]
        if json_out:
            cmd.append("--json")
        cmd.extend(args)
        p = subprocess.run(cmd, env=env or self.base_env, capture_output=True, text=True, timeout=15)
        self.assertEqual(p.returncode, 0, f"ting {args} failed: {p.stdout}\n{p.stderr}")
        return json.loads(p.stdout) if json_out else p

    def make_actor(self, short, identity):
        cfg = str(Path(self.tmp) / f"cfg-{short}")
        env = dict(self.base_env, TING_CONFIG_DIR=cfg, TING_IDENTITY=identity)
        out = self.cli("iam", "--name", short.title(), env=env, json_out=True)
        self.cli("join", self.ting, env=env)
        return out["actor_id"], env

    def _signed_headers(self, env, method, target, headers, body=b""):
        payload = {"method": method, "path": target, "headers": headers}
        if isinstance(body, (bytes, bytearray)):
            payload["body_b64"] = base64.b64encode(body).decode("ascii")
        else:
            payload["body"] = body
        proof_env = dict(env, TING_URL=self.server_url)
        out = subprocess.check_output(
            ["node", ROOT / "tests/proof.mjs"],
            env=proof_env,
            text=True,
            input=json.dumps(payload),
            timeout=10,
        )
        return {**headers, **json.loads(out)}

    def _http_json(self, env, method, target, body=b"", extra_headers=None):
        headers = {
            "Authorization": f"Bearer {self.user_token}",
            "X-Ting-Identity": env["TING_IDENTITY"],
        }
        if extra_headers:
            headers.update(extra_headers)
        if body:
            headers["Content-Type"] = "application/json"
        signed = self._signed_headers(env, method, target, headers, body)
        conn = http.client.HTTPConnection("127.0.0.1", self.server_port, timeout=15)
        try:
            conn.request(method, target, body if body else None, signed)
            resp = conn.getresponse()
            raw = resp.read()
            return resp.status, json.loads(raw) if raw else None
        finally:
            conn.close()

    def _open_service_ws(self):
        headers = {
            "Authorization": f"Bearer {self.user_token}",
            "X-Ting-Identity": self.svc_env["TING_IDENTITY"],
        }
        signed = self._signed_headers(self.svc_env, "GET", "/v1/service", headers, b"")
        return _ServiceWs.connect("127.0.0.1", self.server_port, "/v1/service", signed)

    def _declare_spawn(self, ws, rpc_id=1):
        ws.send_text(json.dumps({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "method": "declare",
            "params": {
                "commands": [
                    {
                        "name": "spawn",
                        "doc": "Start a worker with a brief.",
                        "params": [
                            {"name": "name", "type": "text", "required": True},
                            {"name": "brief", "type": "text", "required": True},
                        ],
                    }
                ]
            },
        }))
        kind, payload = ws.recv_event()
        self.assertEqual(kind, "text")
        ack = json.loads(payload)
        self.assertEqual(ack["id"], rpc_id)
        return ack["result"]["revision"]

    def test_restart_mid_call_reconnect_reject_old_pin_and_recover_via_lookup(self):
        key1 = "Qm3vT8kLp2XcR7nW4yZa9B"
        claims = {}
        invoke_count = 0

        # 1. Connect provider and declare `spawn`, obtaining revision_1.
        ws1 = self._open_service_ws()
        try:
            rev1 = self._declare_spawn(ws1, rpc_id=1)

            # Confirm discovery advertises the exact pinned ref.
            st, listed = self._http_json(self.caller_env, "GET", f"/v1/tings/{self.ting}/commands")
            self.assertEqual(st, 200, listed)
            self.assertEqual(len(listed["commands"]), 1)
            self.assertEqual(listed["commands"][0]["ref"], f"{self.ting}/{self.svc_iam}/spawn@{rev1}")

            # 2. Launch invoke in a background thread so we can restart tingd mid-call.
            invoke_body = json.dumps({
                "ref": f"{self.ting}/{self.svc_iam}/spawn@{rev1}",
                "args": {"name": "nova", "brief": "Summarize /README.md"},
            }).encode("utf-8")
            result_box = {}

            def run_invoke():
                result_box["resp"] = self._http_json(
                    self.caller_env,
                    "POST",
                    f"/v1/tings/{self.ting}/commands",
                    body=invoke_body,
                    extra_headers={"Idempotency-Key": key1},
                )

            t = threading.Thread(target=run_invoke)
            t.start()

            # 3. Provider receives the invoke frame and durably records the claim,
            #    but does NOT send a reply before tingd restarts.
            kind, frame = ws1.recv_event(timeout=5.0)
            self.assertEqual(kind, "text")
            rpc = json.loads(frame)
            self.assertEqual(rpc["method"], "invoke")
            self.assertEqual(rpc["params"]["ting"], self.ting)
            self.assertEqual(rpc["params"]["caller"], self.caller_iam)
            self.assertEqual(rpc["params"]["key"], key1)
            self.assertEqual(rpc["params"]["revision"], rev1)
            invoke_count += 1
            claims[(self.ting, self.caller_iam, key1)] = {
                "state": "started",
                "command": "spawn",
            }

            # 4. Restart tingd mid-call (graceful SIGTERM -> 1001 going_away + 504 outcome_unknown).
            self.server.terminate()
            close_kind, close_info = ws1.recv_event(timeout=5.0)
            self.assertEqual(close_kind, "close", f"expected close frame on shutdown, got {(close_kind, close_info)}")
            self.assertEqual(close_info, (1001, "going away"))

            t.join(timeout=8.0)
            self.assertFalse(t.is_alive(), "invoke HTTP call did not terminate on shutdown")
            st_mid, body_mid = result_box["resp"]
            self.assertEqual(st_mid, 504, body_mid)
            self.assertEqual(body_mid["error"], "outcome_unknown")
            self.assertEqual(set(body_mid.keys()), {"error", "message"})

            self.server.wait(timeout=5.0)
            self.server.stderr.close()
            self.server = None
        finally:
            ws1.close()

        # Start fresh tingd on the same port and data_dir (same server URL / key binding).
        self._start_tingd(port=self.server_port)

        # 5. Reconnect provider and re-declare; revision_2 must differ from revision_1.
        ws2 = self._open_service_ws()
        try:
            rev2 = self._declare_spawn(ws2, rpc_id=1)
            self.assertNotEqual(rev2, rev1)

            # 6. Retrying with the old pin rev1 MUST be refused with 409 declaration_changed
            #    and send ZERO frames to the reconnected provider.
            st_old, body_old = self._http_json(
                self.caller_env,
                "POST",
                f"/v1/tings/{self.ting}/commands",
                body=invoke_body,
                extra_headers={"Idempotency-Key": key1},
            )
            self.assertEqual(st_old, 409, body_old)
            self.assertEqual(body_old["error"], "declaration_changed")
            ws2.assert_no_frame(0.25)
            self.assertEqual(invoke_count, 1)

            # 7. Caller recovers via GET lookup — NO second invoke is ever sent!
            lookup_box = {}

            def run_lookup():
                lookup_box["resp"] = self._http_json(
                    self.caller_env,
                    "GET",
                    f"/v1/tings/{self.ting}/services/{self.svc_iam}/calls/{key1}",
                )

            tl = threading.Thread(target=run_lookup)
            tl.start()

            lkind, lframe = ws2.recv_event(timeout=5.0)
            self.assertEqual(lkind, "text")
            lrpc = json.loads(lframe)
            self.assertEqual(lrpc["method"], "lookup")
            self.assertEqual(lrpc["params"], {
                "ting": self.ting,
                "caller": self.caller_iam,
                "key": key1,
            })
            ws2.send_text(json.dumps({
                "jsonrpc": "2.0",
                "id": lrpc["id"],
                "result": claims[(self.ting, self.caller_iam, key1)],
            }))
            tl.join(timeout=5.0)
            st_l, body_l = lookup_box["resp"]
            self.assertEqual(st_l, 200, body_l)
            self.assertEqual(body_l, {
                "state": "started",
                "command": "spawn",
            })
            self.assertEqual(invoke_count, 1, "lookup must never cause a second invoke")

            # 8. Even if the provider declares empty commands, lookup STILL succeeds
            #    (lookup does not depend on current declaration).
            ws2.send_text(json.dumps({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "declare",
                "params": {"commands": []},
            }))
            self.assertEqual(ws2.recv_event()[0], "text")
            claims[(self.ting, self.caller_iam, key1)] = {
                "state": "done",
                "command": "spawn",
                "text": "nova finished cleanly.",
            }
            lookup_box.clear()
            tl2 = threading.Thread(target=run_lookup)
            tl2.start()
            lkind2, lframe2 = ws2.recv_event(timeout=5.0)
            self.assertEqual(lkind2, "text")
            lrpc2 = json.loads(lframe2)
            self.assertEqual(lrpc2["method"], "lookup")
            ws2.send_text(json.dumps({
                "jsonrpc": "2.0",
                "id": lrpc2["id"],
                "result": claims[(self.ting, self.caller_iam, key1)],
            }))
            tl2.join(timeout=5.0)
            st_l2, body_l2 = lookup_box["resp"]
            self.assertEqual(st_l2, 200, body_l2)
            self.assertEqual(body_l2["state"], "done")
            self.assertEqual(body_l2["text"], "nova finished cleanly.")

            # 9. Verify no messages were created in the ting by invoke or lookup.
            st_msgs, msgs = self._http_json(self.caller_env, "GET", f"/v1/tings/{self.ting}/messages")
            self.assertEqual(st_msgs, 200, msgs)
            self.assertEqual(msgs.get("items", []), [])
        finally:
            ws2.close()


if __name__ == "__main__":
    unittest.main()

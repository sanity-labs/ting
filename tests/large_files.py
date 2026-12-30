"""Opt-in multi-GiB transfer check. TING_BIN=target/release python3 -B tests/large_files.py"""
import http.client
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import time
import unittest

import e2e


class Large(e2e.Ting):
    # Load only the opt-in scenario when run as a script.
    def round_trip(self):
        size = int(os.getenv("TING_FILE_BYTES", 2**32 + 7919))
        self.assertGreater(shutil.disk_usage(self.tmp).free, 4 * size + 2**30)
        source = Path(self.tmp) / "generated"
        dest = Path(self.tmp) / "verified"
        with source.open("wb") as f:
            f.write(b"begin\n")
            # Populate the middle with text so the shell can seek in it.
            block = (b"x" * 1023 + b"\n") * 1024
            while f.tell() < size - 4:
                f.write(block[:size - 4 - f.tell()])
            f.write(b"\nend")
        self.call("join", self.ting_id, actor="copy")
        second = self.call("create", "--title", "Relay")["id"]
        self.call("join", second, actor="copy")
        a = self.ting_id + ":/large"
        b = second + ":/large"
        samples = {}

        def cp(op, src, dst):
            start = time.monotonic()
            env = dict(self.env, CODEX_THREAD_ID="copy")
            cmd = [e2e.BIN / "ting", "cp", src, dst]
            with subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE) as proc:
                peak = [0, 0]
                while proc.poll() is None:
                    rows = subprocess.run(
                        ["ps", "-o", "pid=,rss=", "-p", f"{proc.pid},{self.server.pid}"],
                        capture_output=True, text=True, check=False
                    ).stdout.splitlines()
                    for row in rows:
                        pid, kb = map(int, row.split())
                        i = int(pid == self.server.pid)
                        peak[i] = max(peak[i], kb)
                    time.sleep(.1)
                self.assertEqual(proc.returncode, 0)
                samples[op] = dict(seconds=round(time.monotonic()-start, 2),
                                   clientMiB=round(peak[0]/1024, 1),
                                   daemonMiB=round(peak[1]/1024, 1))
                self.assertLess(max(peak), 256 * 1024)

        cp("upload", source, a)
        def shell(script):
            return self.call("exec", "--in", self.ting_id, script, actor="copy")["stdout"]

        preview = shell("rg -q begin /large && head -n 1 /large && tail -n 1 < /large && tail -c 1 /large")
        self.assertEqual(preview, "begin\nendd")
        transfer = f"tings/{self.ting_id}/transfers"
        ident = "codex:copy"
        ticket = self.http("POST", transfer, {"source": "/large"}, identity=ident)
        url = transfer + "/" + ticket["id"]
        conn = http.client.HTTPConnection(self.env["TING_URL"].split("//")[1], timeout=10)
        headers = {"Authorization": "Bearer " + self.env["TING_TOKEN"],
                   "X-Ting-Identity": ident, "Range": f"bytes={size - 4}-"}
        try:
            endpoint = "/v1/" + url + "/data"
            conn.request("GET", endpoint, headers=self.signed("GET", endpoint, headers))
            res = conn.getresponse()
            self.assertEqual(res.status, 206)
            self.assertEqual(res.read(), b"\nend")
        finally:
            conn.close()
            self.http("DELETE", url, identity=ident)
        if size > 2**32 + 2:
            self.resume(source, size, ticket["entries"][0]["digest"], transfer, ident)
        cp("relay", a, b)
        cp("download", b, dest)
        meta = self.call("meta", a, actor="copy")
        self.assertEqual(meta["size"], size)
        self.assertEqual(meta["blake3"], self.call("meta", b, actor="copy")["blake3"])
        self.assertEqual(dest.stat().st_size, size)
        with dest.open("rb") as f:
            self.assertEqual(f.read(6), b"begin\n")
            f.seek(-4, 2)
            self.assertEqual(f.read(), b"\nend")
        shell("cp /large /clone && mv /clone /moved")
        self.assertEqual(shell("echo new >/large && cat /large && tail -c 3 /moved"), "new\nend")
        self.assertEqual(self.call("meta", a, actor="copy")["id"], meta["id"])
        self.assertEqual(len(list((Path(self.tmp) / "tings" / self.ting_id / "blobs").glob("*/*"))), 1)
        print(json.dumps({"bytes": size, **samples}))


    def resume(self, source, size, digest, transfer, ident):
        # Cut the first request short. Resume on both sides of the 32-bit boundary.
        ticket = self.http("POST", transfer, {
            "dest": "/resumed", "entries": [{"path": "", "size": size}]
        }, identity=ident)
        url = transfer + "/" + ticket["id"]
        endpoint = "/v1/" + url + "/data"
        headers = {"Authorization": "Bearer " + self.env["TING_TOKEN"], "X-Ting-Identity": ident}

        def connection():
            return http.client.HTTPConnection(self.env["TING_URL"].split("//")[1], timeout=30)

        start = 0
        with source.open("rb") as f:
            for end in (2**32 - 1, 2**32 + 1, size):
                conn = connection()
                try:
                    length = size if start == 0 else end - start
                    conn.request("PATCH", endpoint, headers=self.signed("PATCH", endpoint, {
                        **headers, "Upload-Offset": str(start), "Content-Length": str(length)}))
                    while f.tell() < end:
                        conn.send(f.read(min(1024 * 1024, end - f.tell())))
                    if start == 0:
                        conn.sock.shutdown(socket.SHUT_WR)
                    try:
                        res = conn.getresponse()
                        self.assertEqual(res.status, 422 if start == 0 else 200)
                        res.read()
                    except http.client.RemoteDisconnected:
                        self.assertEqual(start, 0)
                finally:
                    conn.close()
                conn = connection()
                try:
                    conn.request("HEAD", endpoint, headers=self.signed("HEAD", endpoint, headers))
                    res = conn.getresponse()
                    self.assertEqual(res.status, 200)
                    start = int(res.headers["Upload-Offset"])
                    self.assertEqual(start, end)
                finally:
                    conn.close()
        self.http("POST", url + "/commit", {"size": size, "digests": [digest]},
                  identity=ident, **{"Idempotency-Key": ticket["id"]})


if __name__ == "__main__":
    result = unittest.TextTestRunner().run(Large("round_trip"))
    raise SystemExit(not result.wasSuccessful())

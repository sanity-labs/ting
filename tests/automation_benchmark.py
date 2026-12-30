"""Run after cargo build --locked --release on an idle multicore host.

Compare the same CPU-bound code serialized by a single automation and
distributed between two. Measure real same-ting HTTP traffic and a fast
handler inside the slow handler's execution interval, with no sleep builtin.
"""

import json
import os
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

os.environ.setdefault(
    "TING_BIN", str(Path(__file__).resolve().parents[1] / "target/release")
)
from e2e import Ting, ROOT


class SignedBench(Ting):
    """Reuse the test signing client so each sample includes signing, not Node startup."""

    def setUp(self):
        super().setUp()
        self.signer = subprocess.Popen(
            [
                "node",
                "--input-type=module",
                "-e",
                """
import {createInterface} from 'node:readline';
import {proof} from './tests/proof.mjs';
const base = process.env.TING_URL;
for await (const line of createInterface({ input: process.stdin })) {
    const [method, path, headers, body] = JSON.parse(line);
    console.log(JSON.stringify(await proof(method, new URL(base).host, path, headers, body, base)));
}
""",
                "benchmark",
            ],
            cwd=ROOT,
            env=self.env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        self.addCleanup(self.close_signer)

    def signed(self, method, path, headers, body=""):
        print(
            json.dumps([method, path, headers, body]),
            file=self.signer.stdin,
            flush=True,
        )
        return {**headers, **json.loads(self.signer.stdout.readline())}

    def close_signer(self):
        self.signer.stdin.close()
        self.signer.wait(timeout=3)
        self.signer.stdout.close()


def p95(values):
    return round(sorted(values)[-1 - len(values) // 20], 2)


def benchmark(t):
    ting = t.ting_id
    t.call("join", ting, actor="bench")

    def post(kind, **body):
        return t.http("POST", f"tings/{ting}/{kind}", body, identity="codex:bench")

    def execute(script):
        result = post("exec", script=script)
        assert result["exit_code"] == 0, result
        return result

    def wait(count, status="succeeded"):
        until = time.monotonic() + 9
        while time.monotonic() < until:
            rows = post("automation", op="runs")["items"]
            assert not any(r["status"] in ("failed", "skipped") for r in rows), rows
            if (
                len(rows) == count
                and rows[0]["status"] == status
                and all(r["status"] == "succeeded" for r in rows[1:])
            ):
                return rows
            time.sleep(0.005)
        raise AssertionError(rows)

    folder = "/.config/scripts/automations"
    execute(f"mkdir -p {folder}; echo 0 >/probe")
    # Calibrate to about 0.8 s of computation on this machine.
    start = time.perf_counter()
    execute("monty -c 'x=0\nfor i in range(4000000):\n    x+=i\nprint(x)'")
    n = int(4_000_000 * 0.8 / (time.perf_counter() - start))
    for name, pattern in [
        ("serial", "/serial*"),
        ("left", "/left"),
        ("right", "/right"),
        ("quick", "/quick"),
    ]:
        iterations = n if name != "quick" else 10
        execute(f"""cat >{folder}/{name}.py <<'END'
from pathlib import Path
@subscribe("{pattern}", events="resource")
def calculate(event):
    total = 0
    for i in range({iterations}):
        total += i
    Path("/done-{name}").write_text(str(total))
END""")
        post("automation", op="enable", name=name, allow=["resource.write"])

    def measure(script, count):
        start = time.perf_counter()
        execute(script)
        rows = wait(count)
        assert all(r["status"] == "succeeded" for r in rows)
        return (time.perf_counter() - start) * 1000, rows[:2]

    serial, pair = measure("echo x >/serial1; echo x >/serial2", 2)
    assert pair[0]["started"] >= pair[1]["ended"]
    parallel, pair = measure("echo x >/left; echo x >/right", 4)
    overlap = min(r["ended"] for r in pair) - max(r["started"] for r in pair)
    assert overlap > 0.5 * min(r["duration_ms"] for r in pair), pair
    assert serial / parallel > 1.25, (serial, parallel)

    latencies = {"meta": [], "write": [], "status": []}

    def probe(i, samples):
        for name, fn in [
            ("meta", lambda: post("resources", op="meta", target="/probe")),
            ("write", lambda: execute(f"echo {i} >/probe")),
            ("status", lambda: post("automation", op="status")),
        ]:
            start = time.perf_counter()
            fn()
            samples[name].append((time.perf_counter() - start) * 1000)

    idle = {k: [] for k in latencies}
    for i in range(30):
        probe(i, idle)
    execute("echo again >/left")
    wait(5, "running")
    execute("echo x >/quick")
    i = 0
    until = time.monotonic() + 9
    while time.monotonic() < until:
        probe(i, latencies)
        i += 1
        rows = post("automation", op="runs")["items"]
        if len(rows) == 6 and rows[1]["status"] != "running":
            break
        time.sleep(0.003)
    else:
        raise AssertionError(rows)
    fast, slow = wait(6)[:2]
    assert fast["name"] == "quick" and slow["status"] == "succeeded"
    assert (
        slow["started"] <= fast["started"] < slow["ended"]
        and fast["ended"] < slow["ended"]
    )
    assert i >= 20, i
    assert max(map(p95, latencies.values())) < min(100, slow["duration_ms"] / 4)
    expected = n * (n - 1) // 2
    assert execute("cat /done-left")["stdout"] == str(expected)
    # Use a separate signed CLI process so the benchmark client can keep
    # sending requests while a foreground shell holds its dispatch permit.
    manual = {k: [] for k in latencies}
    script = f"monty -c 'x=0\nfor i in range({n}):\n    x+=i\nprint(x)'"
    with ThreadPoolExecutor(max_workers=1) as pool:
        start = time.perf_counter()
        shell = pool.submit(t.call, "exec", script, actor="bench")
        time.sleep(0.05)
        execute("echo second >/quick")
        quick = wait(7)[0]
        assert quick["name"] == "quick" and not shell.done()
        while not shell.done():
            probe(len(manual["meta"]), manual)
            time.sleep(0.003)
        assert shell.result()["stdout"].strip() == str(expected)
        manual_ms = (time.perf_counter() - start) * 1000
    assert len(manual["meta"]) >= 20
    assert max(map(p95, manual.values())) < min(100, manual_ms / 4)

    print(
        json.dumps(
            dict(
                iterations=n,
                serial_ms=round(serial, 1),
                parallel_ms=round(parallel, 1),
                speedup=round(serial / parallel, 2),
                overlap_ms=overlap,
                slow_ms=slow["duration_ms"],
                quick_ms=fast["duration_ms"],
                samples_per_operation=i,
                idle_p95_ms={k: p95(v) for k, v in idle.items()},
                busy_p95_ms={k: p95(v) for k, v in latencies.items()},
                manual_ms=round(manual_ms, 1),
                manual_samples_per_operation=len(manual["meta"]),
                manual_p95_ms={k: p95(v) for k, v in manual.items()},
            ),
            indent=2,
        )
    )


if __name__ == "__main__":
    case = SignedBench()
    try:
        case.setUp()
        benchmark(case)
    finally:
        case.doCleanups()

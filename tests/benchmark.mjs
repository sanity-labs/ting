// Single-space push reference from 65d9506. See research/load-optimized.md.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { appendFileSync } from "node:fs";
import { cpus, release } from "node:os";

const reference = {
  seconds: 8.52,
  p95: 42.3,
  p99: 61.3,
  rssMiB: 231.9,
  threads: 48,
};
// Allow 25% on elapsed time and 50% on push p95 (milliseconds).
const limits = { seconds: 10.65, p95: 63.45 };
const workflows = process.argv[2] === "--workflows";
const args = [
  "tests/load.mjs",
  ...(workflows ? ["--workflows"] : []),
  "--json",
  "--push",
  "--spaces",
  "1",
  "--agents",
  "1000",
  "--rounds",
  "5",
  "--dms",
  "2",
  "--concurrency",
  "64",
];

function measure() {
  const result = JSON.parse(
    execFileSync(process.execPath, args, {
      env: { ...process.env, NUUM_BIN: "target/release" },
      encoding: "utf8",
      stdio: ["ignore", "pipe", "inherit"],
    }),
  );
  const { setup, workload, teardown, maxPolls, maxRssMiB, maxThreads } = result;
  assert.equal(maxPolls, 1000);
  const expected = workflows ? {
    create: 5000, claim: 5000, "lost-claim": 5000, handoff: 5000, post: 5000,
    complete: 5000, delivery: 30000, feed: 5000, confirm: 5000,
  } : {
    dm: 10000,
    post: 1000,
    delivery: 14500,
    feed: 5000,
    confirm: 5000,
    read: 5000,
    subscribe: 5000,
    unsubscribe: 5000,
    "leave-space": 5000,
    "join-space": 5000,
  };
  for (const [op, count] of Object.entries(expected))
    assert.equal(
      workload.operations[op]?.count,
      count,
      "Unexpected count for " + op,
    );
  const { p95, p99 } = workload.operations.delivery;
  return {
    seconds: workload.seconds,
    p95,
    p99,
    rssMiB: maxRssMiB,
    threads: maxThreads,
    http503: setup.http503 + workload.http503 + teardown.http503,
  };
}

function compare(runs) {
  const median = {};
  const failures = [];
  for (const key of Object.keys(reference)) {
    const values = runs.map((r) => r[key]);
    assert(
      values.every((n) => Number.isFinite(n) && n > 0),
      "Invalid " + key,
    );
    median[key] = values.sort((a, b) => a - b)[1];
    if (!workflows && key in limits && median[key] > limits[key])
      failures.push(key + " exceeds " + limits[key].toFixed(2));
  }
  if (runs.some((r) => r.http503 !== 0))
    failures.push("HTTP 503 during benchmark");
  return { median, failures };
}

assert.equal(process.argv.length, workflows ? 3 : 2, "Use tests/load.mjs for custom options");
execFileSync(
  "cargo",
  ["build", "--locked", "--release", "-p", "nuumd", "--target-dir", "target"],
  { stdio: "inherit" },
);
const revision = execFileSync("git", ["describe", "--always", "--dirty"], {
  encoding: "utf8",
}).trim();
const host = {
  platform: process.platform,
  release: release(),
  cpu: cpus()[0].model,
  node: process.version,
};
if (workflows) console.log("Workflows, single-space push", revision, host.cpu);
else console.log("File subscriptions, single-space push", revision, host.cpu, "vs Apple M4 reference (65d9506)");
const runs = [];
for (let i = 1; i <= 3; i++) {
  const run = measure();
  runs.push(run);
  console.log(
    `Run ${i}/3   ${run.seconds.toFixed(2)} s   push p95 ${run.p95.toFixed(1)} ms   ${run.http503} HTTP 503s`,
  );
}
const { median, failures } = compare(runs);
const history = "target/benchmark.jsonl";
const entry = {
  date: new Date().toISOString(),
  revision,
  host,
  scenario: workflows ? "workflow-handoff" : "push-1-feed-cursor",
  runs,
  reference: workflows ? null : reference,
  limits: workflows ? null : limits,
  median,
  failures,
};
appendFileSync(history, JSON.stringify(entry) + "\n");
console.table(
  Object.keys(reference).map((metric) => ({
    metric,
    median: +median[metric].toFixed(2),
    ...(!workflows && {
      reference: reference[metric],
      change: ((median[metric] / reference[metric] - 1) * 100).toFixed(1) + "%",
      limit: limits[metric]?.toFixed(2) ?? "report only",
    }),
  })),
);
console.log("Saved", history);
if (failures.length) {
  console.error("FAIL", failures.join(", "));
  process.exitCode = 1;
} else {
  console.log("PASS");
}

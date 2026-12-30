// Run with Node >= 20 against a disposable local release server. No npm dependencies.
import {proof} from "./proof.mjs";
import assert from "node:assert/strict";
import { spawn, execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";
import { parseArgs } from "node:util";

const { values } = parseArgs({
  options: {
    agents: { type: "string", default: "1000" },
    tings: { type: "string", default: "10" },
    dms: { type: "string", default: "2" },
    rounds: { type: "string", default: "5" },
    concurrency: { type: "string", default: "64" },
    workflows: { type: "boolean", default: false },
    push: { type: "boolean", default: false },
    json: { type: "boolean", default: false },
    restricted: { type: "boolean", default: false },
    subtrees: { type: "boolean", default: false },
    live: { type: "boolean", default: false },
  },
});
const log = values.json ? () => {} : console.log;
const [size, tings, rounds, concurrency] = [
  values.agents,
  values.tings,
  values.rounds,
  values.concurrency,
].map(Number);
const workflows = values.workflows;
const push = values.push || workflows;
const dms = Number(values.dms);
assert(
  Number.isSafeInteger(dms) && dms >= 1 && dms <= 99,
  "Use 1–99 DMs per sender per round",
);
for (const n of [size, tings, rounds, concurrency])
  assert(Number.isSafeInteger(n) && n > 0);
const groupSize = 10;
assert(
  size % groupSize === 0 && tings <= size / groupSize,
  "Use groups of 10 with at least one group per ting",
);
const clock = () => performance.now();
const launched = clock();
const agents = Array.from({ length: size }, (_, i) => ({
  i,
  group: Math.floor(i / groupSize),
}));
const leaders = agents.filter((a) => a.i % groupSize === 0);
const admin = randomBytes(32).toString("hex");
const dir = mkdtempSync(join(tmpdir(), "ting-load-"));
const server = spawn(
  resolve(process.env.TING_BIN || "target/release", "tingd"),
  ["--data-dir", dir, "--listen", "127.0.0.1:0"],
  {
    env: { PATH: process.env.PATH, TING_ADMIN_TOKEN: admin },
    stdio: ["ignore", "ignore", "pipe"],
  },
);
const lines = createInterface({ input: server.stderr });
const httpPool = new http.Agent({
  keepAlive: true,
  maxFreeSockets: size + concurrency,
});
let port,
  token = admin,
  ending = false,
  active = 0,
  maxPolls = 0,
  maxRSS = 0,
  maxThreads = 0;
let fatal,
  samples = new Map(),
  retries = new Map(),
  retried = new Map();
const pending = [];
const record = (op, ms) => {
  if (!samples.has(op)) samples.set(op, []);
  samples.get(op).push(ms);
};
function report(label, start) {
  const elapsed = (clock() - start) / 1000;
  const count = [...samples].reduce(
    (n, [k, v]) => n + (k === "delivery" || k === "live" ? 0 : v.length),
    0,
  );
  const failures = [...retries.values()].reduce((a, b) => a + b, 0);
  log(
    label,
    elapsed.toFixed(2) + "s",
    count + " operations",
    Math.round(count / elapsed) + " ops/s",
    failures + " HTTP 503s",
    Object.fromEntries(retries),
    "operations retried",
    Object.fromEntries(retried),
  );
  const operations = {};
  for (const [op, ms] of samples) {
    ms.sort((a, b) => a - b);
    const pct = (p) => ms[Math.ceil(p * ms.length) - 1];
    const [p50, p95, p99] = [0.5, 0.95, 0.99].map(pct);
    operations[op] = { count: ms.length, p50, p95, p99 };
    log(
      op.padEnd(15),
      ms.length,
      "p50/p95/p99 ms",
      p50.toFixed(1),
      p95.toFixed(1),
      p99.toFixed(1),
    );
  }
  samples = new Map();
  retries = new Map();
  retried = new Map();
  return { seconds: elapsed, http503: failures, operations };
}
function resources() {
  const pid = String(server.pid);
  const rss = Number(
    execFileSync("ps", ["-p", pid, "-o", "rss="], { encoding: "utf8" }),
  );
  const flags = process.platform === "darwin" ? ["-M"] : ["-L"];
  const threads =
    execFileSync("ps", [...flags, "-p", pid], {
      encoding: "utf8",
      maxBuffer: 4 << 20,
    })
      .trim()
      .split("\n").length - 1;
  maxRSS = Math.max(maxRSS, rss / 1024);
  maxThreads = Math.max(maxThreads, threads);
}

// Queue outside the latency timer. Each retry and its backoff count toward latency.
let slots = concurrency;
async function bounded(fn) {
  if (slots) slots--;
  else await new Promise((resolve) => pending.push(resolve));
  try {
    return await fn();
  } finally {
    if (pending.length) pending.shift()();
    else slots++;
  }
}
function request(method, path, headers, body) {
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        host: "127.0.0.1",
        port,
        path: "/v1/" + path,
        method,
        headers,
        agent: httpPool,
        signal: AbortSignal.timeout(30000),
      },
      (res) => {
        let raw = "";
        res.setEncoding("utf8");
        res.on("data", (chunk) => {
          raw += chunk;
        });
        res.on("error", reject);
        res.on("end", () => resolve([res.statusCode, raw]));
      },
    );
    req.on("error", reject);
    req.end(body);
  });
}
async function call(op, a, method, path, data, key) {
  const start = clock();
  const headers = {
    authorization: "Bearer " + (a?.token ?? token),
    "content-type": "application/json",
  };
  if (a && !a.token) {
    headers["x-ting-harness"] = "codex";
    headers["x-ting-external"] = "load-" + a.i;
  }
  if (a?.lease) headers["x-ting-lease"] = a.lease;
  if (key) headers["idempotency-key"] = key;
  for (let attempt = 0; ; attempt++) {
    if (ending || fatal) throw fatal || new Error("stopped");
    const [status, raw] = await request(
      method,
      path,
      {...headers,...await proof(method,"127.0.0.1:"+port,"/v1/"+path,headers,JSON.stringify(data))},
      JSON.stringify(data),
    );
    if (status === 503) {
      if (!attempt) retried.set(op, (retried.get(op) || 0) + 1);
      retries.set(op, (retries.get(op) || 0) + 1);
      if (clock() - start < 15000) {
        await sleep(Math.min(500, 10 * 2 ** attempt) * (0.5 + Math.random()));
        continue;
      }
    }
    if (status === 409 && op === "claim") {
      assert.equal(JSON.parse(raw).error, "conflict");
      record("lost-claim", clock() - start);
      return null;
    }
    if (status !== 200)
      throw new Error(op + " HTTP " + status + " " + raw.slice(0, 160));
    record(op, clock() - start);
    return JSON.parse(raw);
  }
}
const all = (list, fn) => Promise.all(list.map((a) => bounded(() => fn(a))));
const next = (a) => agents[a.group * groupSize + ((a.i + 1) % groupSize)];
const prev = (a) =>
  agents[a.group * groupSize + ((a.i + groupSize - 1) % groupSize)];
async function send(a, key, resource = false) {
  const body = { tldr: key, body: key + " " + "x".repeat(512) };
  // Also explicitly address a subscriber to test deduplication.
  body.to = key.startsWith("gap") ? [] : [next(a).id];
  if (resource) body.to.push(a.resource);
  return call(
    resource ? "post" : "dm",
    a,
    "POST",
    "tings/" + a.ting + "/messages",
    body,
    key,
  );
}
async function poll(a) {
  // Ramp the initial sockets to avoid overflowing the loopback accept backlog.
  // All pollers are launched before publication starts.
  await sleep(Math.floor(a.i / 50) * 10);
  active++;
  maxPolls = Math.max(maxPolls, active);
  const start = clock();
  try {
    let confirmation;
    const total = workflows ? 6 : a.i % groupSize === 0 ? dms : dms + 1;
    while (a.seen.size < total) {
      if (clock() - start > 60000)
        throw new Error("Timed out waiting for actor " + a.i);
      const batch = await call("poll", a, confirmation ? "POST" : "GET",
        "connection/events?wait=1", confirmation);
      confirmation = undefined;
      if (!batch) continue;
      for (const e of batch.events) {
        assert(e.ordinal > a.delivered, "Out-of-order delivery");
        a.delivered = e.ordinal;
        assert(
          !a.seen.has(e.id) && !("body" in e),
          "Duplicate push or leaked body",
        );
        a.seen.add(e.id);
        const key = eventKey(e);
        assert(sentAt.has(key), "Unexpected event in push: " + key);
        record("delivery", clock() - sentAt.get(key));
      }
      assert.equal(batch.next, a.delivered);
      confirmation = { through: batch.next };
    }
    const confirmed = await call("confirm", a, "POST", "connection/delivered", confirmation);
    assert.equal(confirmed.delivered, a.delivered);
  } finally {
    active--;
  }
}
async function subscription(a, on) {
  const op = on ? "subscribe" : "unsubscribe";
  const body = on ? { op, target: a.selector } : { op, id: a.subscription };
  const result = await call(op, a, "POST", "tings/" + a.ting + "/subscriptions", body);
  assert.equal(result.target, a.selector);
  if (on) a.subscription = result.id;
  else assert.equal(result.id, a.subscription);
}
const sentAt = new Map();
const eventKey = (e) => e.workflow ? e.workflow.id + "/" + e.workflow.state : e.tldr;

// In a ring, each actor competes twice, once on its own task and once on
// the previous actor's. A third actor posts a note to the file and the
// previous assignee. Each pair must receive exactly six copies altogether.
async function workflowRound(r) {
  const start = clock();
  sentAt.clear();
  const work = (a, op, query) =>
    call(op, a, "POST", "tings/" + a.ting + "/resources",
      { op: "workflow", query }, op + "-" + a.i + "-" + (query.id ?? r));
  await all(agents, async (a) => {
    a.seen = new Set();
    a.expected = [];
    const target = "/task-" + r + "-" + a.i + ".md";
    const task = await work(a, "create", { kind: "create", target, content: "Review " + target });
    assert.equal(task.state, "pending");
    assert.equal(task.assignee, null);
    a.task = task;
  });
  const listeners = Promise.all(agents.map(poll));
  listeners.catch((e) => { fatal = e; });
  await sleep(200 + Math.floor((size - 1) / 50) * 10);
  assert.equal(active, size, "Failed to start all pollers");

  // Queue both contenders next to one another without exceeding concurrency.
  await all(agents.flatMap((owner) => [owner, next(owner)].map((actor) =>
    ({ owner, actor }))), async ({ owner, actor }) => {
    const { id } = owner.task;
    if (!sentAt.has(id + "/in-progress")) sentAt.set(id + "/in-progress", clock());
    const won = await work(actor, "claim", { kind: "claim", id });
    if (won) {
      assert.equal(won.state, "in-progress");
      assert.equal(won.assignee, actor.id);
      assert(!owner.task.winner, "Two successful claims");
      owner.task.winner = actor;
    }
  });
  await all(agents, async (a) => {
    const { id, winner, path } = a.task;
    assert(winner, "Neither actor won");
    const reviewer = winner === a ? next(a) : a;
    const note = "review-" + id;
    winner.expected.push(id + "/in-progress", id + "/pending", note);
    reviewer.expected.push(id + "/pending", note, id + "/completed");
    sentAt.set(id + "/pending", clock());
    const handoff = await work(winner, "handoff", {
      kind: "update", id, assign: "me:" + reviewer.id, state: "in-progress:pending",
    });
    assert.equal(handoff.assignee, reviewer.id);
    sentAt.set(note, clock());
    await call("post", prev(a), "POST", "tings/" + a.ting + "/messages",
      { tldr: note, to: [winner.id, path] }, note);
    sentAt.set(id + "/completed", clock());
    const done = await work(reviewer, "complete", {
      kind: "update", id, assign: "me:me", state: "pending:completed",
    });
    assert.equal(done.state, "completed");
  });
  await listeners;
  await all(agents, async (a) => {
    const { items } = await call("feed", a, "GET", "feed?after=" + a.after);
    assert.deepEqual(items.map(eventKey).sort(), a.expected.sort());
    assert.deepEqual(new Set(items.map((e) => e.id)), a.seen);
    a.after = items[0].ordinal;
    assert.equal(a.after, a.delivered);
  });
  log("workflow round", r + 1, ((clock() - start) / 1000).toFixed(2) + "s");
}
async function round(r) {
  const start = clock();
  sentAt.clear();
  await all(agents, async (a) => {
    a.seen = new Set();
    await subscription(a, true);
  });
  // Keep senders independent of the pool of long-polling connections.
  const listeners = push ? Promise.all(agents.map(poll)) : Promise.resolve();
  listeners.catch((e) => {
    fatal = e;
  });
  if (push) {
    await sleep(200 + Math.floor((size - 1) / 50) * 10);
    assert.equal(active, size, "Failed to start all pollers");
  }
  const pub = (a, key, resource) => {
    sentAt.set(key, clock());
    return send(a, key, resource);
  };
  await all(agents, async (a) => {
    a.sent = [await pub(a, "one-" + r + "-" + a.i)];
    if (a.i % groupSize === 0)
      a.post = await pub(a, "post-" + r + "-" + a.i, true);
    for (let i = 1; i < dms; i++)
      a.sent.push(await pub(a, i + "-" + r + "-" + a.i));
  });
  await listeners;
  await all(agents, async (a) => {
    const sender = prev(a);
    const expected = new Set(sender.sent.map((m) => m.id));
    const leader = leaders[a.group];
    if (leader !== a) expected.add(leader.post.id);
    if (push) assert.deepEqual(a.seen, expected);
    const feed = await call("feed", a, "GET", "feed?after=" + a.after);
    assert.equal(feed.items.length, expected.size);
    assert.deepEqual(new Set(feed.items.map((e) => e.id)), expected);
    assert(feed.items.every((e) => !("body" in e) && e.ting === a.ting));
    const msg = await call(
      "read",
      a,
      "GET",
      "tings/" + a.ting + "/messages/" + sender.sent[0].id,
    );
    assert.equal(msg.body, "one-" + r + "-" + sender.i + " " + "x".repeat(512));
    a.after = feed.items[0].ordinal;
    if (push) assert.equal(a.delivered, a.after);
    assert(feed.items.every((e) => Number.isSafeInteger(e.ordinal)));
    await subscription(a, false);
  });
  // No subscriber should see a post published in this interval.
  await all(leaders, (a) => send(a, "gap-" + r + "-" + a.i, true));
  await all(agents, async (a) => {
    const left = await call(
      "leave-ting",
      a,
      "DELETE",
      "tings/" + a.ting + "/join",
    );
    assert.deepEqual(left.joined, []);
  });
  await all(agents, async (a) => {
    const status = await call(
      "join-ting",
      a,
      "PUT",
      "tings/" + a.ting + "/join",
      {},
    );
    assert.equal(status.joined[0].id, a.ting);
  });
  log("round", r + 1, ((clock() - start) / 1000).toFixed(2) + "s");
}
// Optional extra app per ting. Timestamp at the ting writer includes
// transaction, coalescing, wire time and parsing on the same host.
async function observe(ting, i) {
  const app = { i: "viewer-" + i };
  await call("view-join", app, "PUT", "tings/" + ting + "/join", {});
  const ws = new WebSocket("ws://127.0.0.1:" + port + "/v1/live");
  await once(ws, "open");
  let seq = 0, count = 0;
  const views = {
    ledger: { type: "messages", ting, bodies: true },
    tree: { type: "resources", ting, path: "/*", include: ["messages", "workflow"] },
    board: { type: "workflows", ting },
  };
  const snapshots = new Set();
  ws.onmessage = ({ data }) => {
    try {
      const batch = JSON.parse(data);
      assert.equal(batch.ting, ting, data.slice(0, 200));
      for (const change of batch.changes) {
        assert(!change.error, change.message);
        if (change.snapshot) snapshots.add(change.view);
        if (change.view !== "ledger") continue;
        for (const row of change.append || []) {
          assert(row.seq > seq);
          seq = row.seq;
          if (!workflows) assert.equal(row.body, row.tldr + " " + "x".repeat(512));
          record("live", Date.now() - row.created_ms);
          count++;
        }
      }
    } catch (error) { fatal = error; }
  };
  const identity="codex:load-" + app.i;
  ws.send(JSON.stringify({token, identity, proof:await proof("GET","127.0.0.1:"+port,"/v1/live",
    {authorization:"Bearer "+token,"x-ting-identity":identity})}));
  ws.send(JSON.stringify({ replace: views }));
  const deadline = clock() + 5000;
  while (!fatal && clock() < deadline && snapshots.size < 3) await sleep(5);
  if (fatal) throw fatal;
  assert.deepEqual(snapshots, new Set(Object.keys(views)));
  return async () => {
    const expected = leaders.filter(a => a.ting === ting).length *
      (workflows ? groupSize : dms * groupSize + 2) * rounds;
    const deadline = clock() + 5000;
    while (!fatal && clock() < deadline && count < expected) await sleep(5);
    ws.close();
    if (fatal) throw fatal;
    assert.equal(count, expected, "Missing live messages");
  };
}

async function run() {
  const [ready] = await Promise.race([
    once(lines, "line"),
    once(server, "error").then(([e]) => {
      throw e;
    }),
    once(server, "exit").then(() => {
      throw new Error("tingd exited before listening");
    }),
  ]);
  assert(ready.includes("listening"), ready);
  port = new URL(ready.split(" ").at(-1)).port;
  lines.on("line", (line) => console.error(line));
  log({
    size,
    tings,
    rounds,
    concurrency,
    push,
    dms,
    workflows,
    subtrees: values.subtrees,
    restricted: values.restricted,
  });
  const init = clock();
  token = (await call("mint", null, "POST", "admin/tokens", { label: "load" }))
    .token;
  const ids = await all(
    Array.from({ length: tings }, (_, i) => i),
    async (i) =>
      (await call("ting", null, "POST", "tings", { title: "Ting " + i })).id,
  );
  await all(agents, async (a) => {
    const group = "/group-" + a.group;
    a.after = a.delivered = 0;
    a.selector = values.subtrees ? group + "/**" : group;
    a.resource = values.subtrees ? group + "/notes" : group;
    a.ting = ids[a.group % tings];
    if (values.restricted) {
      const role = await call("restrict", null, "POST", "tokens/restrict", {
        identity: "load:" + a.i,
        tings: [a.ting],
        users: "*",
        actions: ["message.send", "resource.read", ...(workflows ? ["resource.write"] : [])],
        manage: { subscriptions: true },
      });
      assert(role.token.startsWith("ting_"));
      a.token = role.token;
    }
    const info = await call("connect", a, "POST", "connect", {
      tings: [a.ting],
      instance: "agent-" + a.i,
    });
    a.id = info.actor_id;
    a.lease = info.lease;
    assert(info.connected);
  });
  // Seed ordinary text files with the unrestricted parent credential.
  if (!workflows) await all(ids, async (ting, i) => {
    const writer = { i: "setup-" + i };
    await call("seed-join", writer, "PUT", "tings/" + ting + "/join", {});
    const script = leaders
      .filter((a) => a.ting === ting)
      .map((a) => {
        const mkdir = values.subtrees ? "mkdir /group-" + a.group + "; " : "";
        return mkdir + "echo group >" + a.resource;
      })
      .join("; ");
    const result = await call("seed", writer, "POST", "tings/" + ting + "/exec", { script });
    assert.equal(result.exit_code, 0, result.stderr);
  });
  assert.equal(new Set(agents.map((a) => a.id)).size, size);
  await all(agents, (a) => call("warmup", a, "GET", "connection/events"));
  resources();
  const observers = values.live ? await Promise.all(ids.map(observe)) : [];
  const setup = report("setup", init);
  const start = clock();
  let renewAt = init + 10000;
  for (let r = 0; r < rounds; r++) {
    if (clock() > renewAt) {
      await all(agents, (a) =>
        call("renew", a, "POST", "connection/renew", {}),
      );
      renewAt = clock() + 10000;
    }
    if (workflows) await workflowRound(r);
    else await round(r);
    resources();
  }
  const messages = (workflows ? size : dms * size + 2 * leaders.length) * rounds;
  const delivered = (workflows ? 6 * size : (dms + 1) * size - leaders.length) * rounds;
  await Promise.all(observers.map(finish => finish()));
  const workload = report("workload", start);
  const { seconds } = workload;
  log(
    "Across all workload phases:",
    (messages / seconds).toFixed(1),
    "messages/s",
    (delivered / seconds).toFixed(1),
    "deliveries/s",
  );
  const check = clock();
  await all(agents, async (a) => {
    const result = await call("verify", a, "GET", "feed?after=" + a.after);
    assert.deepEqual(result.items, []);
    const status = await call("disconnect", a, "DELETE", "connection");
    assert.equal(status.connected, false);
  });
  const teardown = report("teardown", check);
  log(
    "PASS",
    messages,
    "messages",
    delivered,
    "verified deliveries",
    "peak sampled RSS MiB",
    maxRSS.toFixed(1),
    "threads",
    maxThreads,
    "max pollers",
    maxPolls,
  );
  if (values.json) {
    console.log(
      JSON.stringify({
        restricted: values.restricted,
        workflows,
        subtrees: values.subtrees,
        setup,
        workload,
        teardown,
        messages,
        delivered,
        maxPolls,
        maxThreads,
        maxRssMiB: maxRSS,
      }),
    );
  }
}
try {
  await run();
} catch (e) {
  console.error(fatal || e);
  report("incomplete", launched);
  process.exitCode = 1;
} finally {
  ending = true;
  httpPool.destroy();
  if (server.pid && server.exitCode === null && server.signalCode === null) {
    server.kill();
    await once(server, "exit");
  }
  rmSync(dir, { recursive: true, force: true });
}

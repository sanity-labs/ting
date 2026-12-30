import assert from "node:assert/strict";
import { after, before, describe, it } from "node:test";
import { performance } from "node:perf_hooks";
import {
  TingError,
  createClient,
  type LiveStateView,
  type LiveStreamView,
  type TingClient,
} from "ting-core";
import { generateKeys, signedTransport } from "ting-core/node";
import { startDaemon, type TestDaemon } from "./harness.js";

function waitFor(
  check: () => boolean,
  subscribeFn: (cb: () => void) => () => void,
  timeoutMs = 10_000,
  label = "condition",
): Promise<void> {
  if (check()) return Promise.resolve();
  return new Promise<void>((resolve, reject) => {
    let done = false;
    const timer = setTimeout(() => {
      if (done) return;
      done = true;
      unsub();
      reject(new Error(`Timed out after ${timeoutMs}ms waiting for ${label}`));
    }, timeoutMs);

    const onUpdate = () => {
      if (done) return;
      if (check()) {
        done = true;
        clearTimeout(timer);
        unsub();
        resolve();
      }
    };
    const unsub = subscribeFn(onUpdate);
    onUpdate();
  });
}

function waitForView<R>(
  view: LiveStateView<R>,
  predicate: (view: LiveStateView<R>) => boolean,
  timeoutMs = 10_000,
  label = "view condition",
): Promise<void> {
  return waitFor(() => predicate(view), (cb) => view.subscribe(cb), timeoutMs, label);
}

function waitForStream<R>(
  view: LiveStreamView<R>,
  predicate: (view: LiveStreamView<R>) => boolean,
  timeoutMs = 10_000,
  label = "stream condition",
): Promise<void> {
  return waitFor(() => predicate(view), (cb) => view.subscribe(cb), timeoutMs, label);
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function percentile(sorted: number[], p: number): number {
  if (sorted.length === 0) return 0;
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[idx]!;
}

describe("live views against real tingd", () => {
  let daemon: TestDaemon;
  let token: string;
  let client: TingClient;

  before(async () => {
    daemon = await startDaemon("ting-live-test-");
    token = await daemon.issueToken("live-main");
    client = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:live-main",
        keys: generateKeys(),
      }),
      live: {
        closeDelayMs: 50,
        reconnectBaseMs: 50,
        reconnectMaxMs: 300,
      },
    });
    await client.me.update({ name: "Live Tester" });
  });

  after(async () => {
    await daemon.stop();
  });

  it("streams and state views receive live updates, preserve unchanged row identity, and paginate with loadOlder", async () => {
    const ting = await client.tings.create({ title: "Live Basics", slug: "live-basics" });
    const scoped = client.in(ting.id);
    await scoped.join();

    // Seed 10 messages before opening a stream view with limit: 3.
    for (let i = 1; i <= 10; i += 1) {
      await scoped.messages.send({ to: ["/"], tldr: `seed-${i}` });
    }

    // Open stream view via slug (not canonical ID) and a state view on resources.
    const msgView = client.live({ type: "messages", ting: "live-basics", limit: 3 });
    const resView = client.live({ type: "resources", ting: ting.id, path: "/*" });

    const stopMsg = msgView.subscribe(() => {});
    const stopRes = resView.subscribe(() => {});
    try {
      await Promise.all([
      waitForStream(msgView, (v) => v.status === "live", 5_000, "msgView live"),
      waitForView(resView, (v) => v.status === "live", 5_000, "resView live"),
    ]);

    assert.equal(msgView.rows.length, 3);
    assert.equal(msgView.more, true);
    assert.equal(Object.isFrozen(msgView.rows), true);
    assert.deepEqual(
      msgView.rows.map((r) => r.tldr),
      ["seed-8", "seed-9", "seed-10"],
    );

    // Write two files so we can verify unchanged row object identity on state updates.
    await scoped.exec(`printf 'one' > a.txt && printf 'two' > b.txt`);
    await waitForView(
      resView,
      (v) => v.rows.some((r) => r.path === "/a.txt") && v.rows.some((r) => r.path === "/b.txt"),
      5_000,
      "a.txt and b.txt",
    );

    const rowA = resView.rows.find((r) => r.path === "/a.txt")!;
    const rowB = resView.rows.find((r) => r.path === "/b.txt")!;

    // Update ONLY b.txt -> rowA must preserve object identity while rowB updates.
    await scoped.exec(`printf 'two-updated' > b.txt`);
    await waitForView(
      resView,
      (v) => v.rows.find((r) => r.path === "/b.txt")?.size === "two-updated".length,
      5_000,
      "b.txt updated",
    );
    const nextRowA = resView.rows.find((r) => r.path === "/a.txt")!;
    const nextRowB = resView.rows.find((r) => r.path === "/b.txt")!;
    assert.equal(nextRowA, rowA, "Unchanged row must keep object identity");
    assert.notEqual(nextRowB, rowB, "Changed row must be a new object");

    // Paginate backward with loadOlder() while concurrently sending new messages.
    const sendLive = (async () => {
      await scoped.messages.send({ to: ["/"], tldr: "live-11" });
      await scoped.messages.send({ to: ["/"], tldr: "live-12" });
    })();

    while (msgView.more) {
      await msgView.loadOlder();
    }
    await sendLive;
    await waitForStream(
      msgView,
      (v) => v.rows.some((r) => r.tldr === "live-12"),
      5_000,
      "live-12 arrived",
    );

    assert.equal(msgView.more, false);
    assert.equal(msgView.rows.length, 12);
    assert.deepEqual(
      msgView.rows.map((r) => r.tldr),
      [
        "seed-1",
        "seed-2",
        "seed-3",
        "seed-4",
        "seed-5",
        "seed-6",
        "seed-7",
        "seed-8",
        "seed-9",
        "seed-10",
        "live-11",
        "live-12",
      ],
    );
    for (let i = 1; i < msgView.rows.length; i += 1) {
      assert.ok(
        msgView.rows[i]!.seq > msgView.rows[i - 1]!.seq,
        "Stream rows must be strictly ordered",
      );
    }

    } finally {
      stopMsg();
      stopRes();
      await sleep(80);
    }
  });

  it("never shows different halves of a commit across two views of the same ting", async () => {
    const ting = await client.tings.create({ title: "Atomic Views" });
    const scoped = client.in(ting.id);
    await scoped.join();

    // Seed two files in one commit with matching size = 1 byte.
    await scoped.exec(`printf 'x' > a.txt && printf 'y' > b.txt`);

    // Three pairs of views on the same ting:
    //   Pair 1: two separate resource views (/a.txt and /b.txt) modified in one commit
    //   Pair 2: resources (state) + history (stream)
    //   Pair 3: messages (stream) + events (stream)
    const resAView = client.live({ type: "resource", ting: ting.id, path: "/a.txt" });
    const resBView = client.live({ type: "resource", ting: ting.id, path: "/b.txt" });
    const resView = client.live({ type: "resources", ting: ting.id, path: "/*" });
    const histView = client.live({ type: "history", ting: ting.id });
    const msgView = client.live({ type: "messages", ting: ting.id });
    const evtView = client.live({ type: "events", ting: ting.id });

    const violations: string[] = [];
    let checks = 0;

    const checkConsistency = () => {
      checks += 1;
      // 1) Two separate views of /a.txt and /b.txt must NEVER show different halves of a commit.
      if (resAView.status === "live" && resBView.status === "live") {
        const sizeA = resAView.rows[0]?.size;
        const sizeB = resBView.rows[0]?.size;
        if (sizeA !== sizeB) {
          violations.push(`resource A/B half-commit: sizeA=${String(sizeA)} sizeB=${String(sizeB)}`);
        }
      }

      // 2) In resView + histView, a.txt and b.txt agree on size and commit count equals a.size.
      const a = resView.rows.find((r) => r.path === "/a.txt");
      const b = resView.rows.find((r) => r.path === "/b.txt");
      if (a && b) {
        if (a.size !== b.size) {
          violations.push(`resources half-commit: a.size=${a.size} b.size=${b.size}`);
        }
        if (resView.status === "live" && histView.status === "live") {
          if (histView.rows.length !== a.size) {
            violations.push(
              `resources/history skew: commits=${histView.rows.length}, a.size=${a.size}`,
            );
          }
        }
      }

      // 3) When both msgView and evtView are live, every message in msgView must match message events
      // in evtView at the exact same notification tick.
      if (msgView.status === "live" && evtView.status === "live") {
        const msgSeqs = msgView.rows.map((r) => r.seq);
        const evtMsgSeqs = evtView.rows.filter((r) => r.type === "message").map((r) => r.seq);
        if (JSON.stringify(msgSeqs) !== JSON.stringify(evtMsgSeqs)) {
          violations.push(
            `messages/events skew: msgSeqs=${JSON.stringify(msgSeqs)} evtMsgSeqs=${JSON.stringify(evtMsgSeqs)}`,
          );
        }
      }
    };

    // Use distinct callbacks per view so every view's own subscriber checks cross-view consistency.
    const stopA = resAView.subscribe(() => checkConsistency());
    const stopB = resBView.subscribe(() => checkConsistency());
    const stop1 = resView.subscribe(() => checkConsistency());
    const stop2 = histView.subscribe(() => checkConsistency());
    const stop3 = msgView.subscribe(() => checkConsistency());
    const stop4 = evtView.subscribe(() => checkConsistency());
    try {
      await Promise.all([
        waitForView(resAView, (v) => v.status === "live", 5_000, "resAView live"),
        waitForView(resBView, (v) => v.status === "live", 5_000, "resBView live"),
        waitForView(resView, (v) => v.status === "live", 5_000, "resView live"),
        waitForStream(histView, (v) => v.status === "live", 5_000, "histView live"),
        waitForStream(msgView, (v) => v.status === "live", 5_000, "msgView live"),
        waitForStream(evtView, (v) => v.status === "live", 5_000, "evtView live"),
      ]);

      // Perform 15 atomic multi-file commits (commit v = step+1 has size step+1 bytes) and 15 messages,
      // awaiting every odd step to observe individual uncoalesced batches and bursting even steps together.
      for (let step = 1; step <= 15; step += 1) {
        const size = step + 1;
        const payloadA = "a".repeat(size);
        const payloadB = "b".repeat(size);
        await scoped.exec(`printf '%s' '${payloadA}' > a.txt && printf '%s' '${payloadB}' > b.txt`);
        await scoped.messages.send({ to: ["/"], tldr: `atomic-${step}` });
        if (step % 2 === 1) {
          await waitForStream(histView, (v) => v.rows.length >= size, 5_000, `hist step ${step}`);
        }
      }

    await Promise.all([
      waitForView(
        resView,
        (v) => v.rows.find((r) => r.path === "/a.txt")?.size === 16,
        5_000,
        "resView size 16",
      ),
      waitForStream(histView, (v) => v.rows.length === 16, 5_000, "histView 16 commits"),
      waitForStream(msgView, (v) => v.rows.length === 15, 5_000, "msgView 15 messages"),
      waitForStream(
        evtView,
        (v) => v.rows.filter((r) => r.type === "message").length === 15,
        5_000,
        "evtView 15 message events",
      ),
    ]);

    assert.ok(checks > 15, `Expected many consistency checks, got ${checks}`);
    assert.deepEqual(violations, [], `Detected cross-view commit skew: ${violations.join("; ")}`);

    } finally {
      stopA();
      stopB();
      stop1();
      stop2();
      stop3();
      stop4();
      await sleep(80);
    }
  });

  it("handles terminal closure on ting leave, revoked token, closed identity, and keeps healthy idle sockets open via probes", async () => {
    // 1) Healthy idle socket stays live across multiple idle probes against real tingd.
    const probeClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:live-probe",
        keys: generateKeys(),
      }),
      live: {
        closeDelayMs: 20,
        heartbeatIntervalMs: 120,
        heartbeatTimeoutMs: 500,
      },
    });
    const probeView = probeClient.live({ type: "tings" });
    const stopProbe = probeView.subscribe(() => {});
    await waitForView(probeView, (v) => v.status === "live", 5_000, "probeView live");
    await sleep(420); // triggers >= 3 idle `{}` probes with real tingd
    assert.equal(probeView.status, "live", "Idle socket must remain live across real tingd probes");
    assert.equal(probeView.error, null);
    stopProbe();
    await sleep(50);

    // 2) Leaving a ting closes only views on that ting terminally (403 forbidden) while other views stay live.
    const tingA = await client.tings.create({ title: "Leave Me" });
    const tingB = await client.tings.create({ title: "Stay Here" });
    await client.in(tingA.id).join();
    await client.in(tingB.id).join();

    const memberToken = await daemon.issueToken("member-leave");
    const memberClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token: memberToken,
        identity: "test:live-member",
        keys: generateKeys(),
      }),
      live: { closeDelayMs: 20, reconnectBaseMs: 50 },
    });
    await memberClient.in(tingA.id).join();
    await memberClient.in(tingB.id).join();

    const viewA = memberClient.live({ type: "messages", ting: tingA.id });
    const viewB = memberClient.live({ type: "messages", ting: tingB.id });
    const stopA = viewA.subscribe(() => {});
    const stopB = viewB.subscribe(() => {});
    try {
      await Promise.all([
      waitForStream(viewA, (v) => v.status === "live", 5_000, "viewA live"),
      waitForStream(viewB, (v) => v.status === "live", 5_000, "viewB live"),
    ]);

    await memberClient.in(tingA.id).leave();
    await client.in(tingA.id).messages.send({ to: ["/"], tldr: "after-leave" });

    await waitForStream(viewA, (v) => v.status === "closed", 5_000, "viewA closed after leave");
    assert.equal(viewA.rows.length, 0);
    assert.ok(viewA.error instanceof TingError);
    assert.equal(viewA.error.code, "forbidden");
    assert.equal(viewA.error.status, 403);

    // viewB on the same socket MUST remain live and keep receiving updates.
    assert.equal(viewB.status, "live");
    await client.in(tingB.id).messages.send({ to: ["/"], tldr: "still-here" });
    await waitForStream(
      viewB,
      (v) => v.rows.some((r) => r.tldr === "still-here"),
      5_000,
      "viewB still live",
    );

    // 3) Revoking the token closes ALL remaining views terminally with 401 unauthorized and does not reconnect.
    await daemon.revokeToken(memberToken);
    await client.in(tingB.id).messages.send({ to: ["/"], tldr: "trigger-revoke-check" });

    await waitForStream(viewB, (v) => v.status === "closed", 5_000, "viewB closed on revoke");
    assert.equal(viewB.rows.length, 0);
    assert.ok(viewB.error instanceof TingError);
    assert.equal(viewB.error.status, 401);
    assert.equal(viewB.error.code, "unauthorized");

    } finally {
      stopA();
      stopB();
    }

    // 4) Bad credentials on initial login close terminally with 401 without reconnecting.
    const badClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token: memberToken, // already revoked
        identity: "test:live-bad-token",
        keys: generateKeys(),
      }),
      live: { closeDelayMs: 20, reconnectBaseMs: 50 },
    });
    const badView = badClient.live({ type: "tings" });
    const stopBad = badView.subscribe(() => {});
    await waitForView(badView, (v) => v.status === "closed", 5_000, "badView closed");
    assert.equal(badView.error?.status, 401);
    assert.equal(badView.error?.code, "unauthorized");
    stopBad();

    // 5) Closing an identity (`me.close()`) terminates its live connection with 410 identity_closed.
    const closingClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:live-closing-id",
        keys: generateKeys(),
      }),
      live: { closeDelayMs: 20, reconnectBaseMs: 50 },
    });
    await closingClient.me.update({ name: "Soon Closed" });
    const closingView = closingClient.live({ type: "tings" });
    const stopClosing = closingView.subscribe(() => {});
    await waitForView(closingView, (v) => v.status === "live", 5_000, "closingView live");

    await closingClient.me.close();
    // Trigger a registry signal so tingd re-checks the live connection's identity.
    await client.tings.create({ title: "Trigger Identity Check" });
    await waitForView(closingView, (v) => v.status === "closed", 5_000, "closingView closed");
    assert.equal(closingView.error?.status, 410);
    assert.equal(closingView.error?.code, "identity_closed");
    stopClosing();
  });

  it("handles pre-connect loadOlder, 64-view capacity rollback, credential conflict, and non-fatal 32 MiB validation errors against real tingd", async () => {
    const ting = await client.tings.create({ title: "Review Regressions" });
    const scoped = client.in(ting.id);
    await scoped.join();

    // Seed 4 messages.
    for (let i = 1; i <= 4; i += 1) {
      await scoped.messages.send({ to: ["/"], tldr: `m${i}` });
    }

    // 1) loadOlder() before initial socket connects must never skip forward rows (3 and 4).
    const baseTransport = signedTransport({
      url: daemon.url,
      token,
      identity: "test:live-preconnect",
      keys: generateKeys(),
    });
    const joiner = createClient({ transport: baseTransport });
    await joiner.in(ting.id).join();
    let releaseSocket!: () => void;
    const socketGate = new Promise<void>((r) => {
      releaseSocket = r;
    });
    const delayedClient = createClient({
      transport: {
        request: (req) => baseTransport.request(req),
        live: async (signal) => {
          await socketGate;
          return baseTransport.live(signal);
        },
      },
      live: { closeDelayMs: 0, reconnectBaseMs: 50 },
    });

    const lagged = delayedClient.live({ type: "messages", ting: ting.id, after: 2 });
    const stopLagged = lagged.subscribe(() => {});
    try {
      assert.equal(lagged.more, true);
      await lagged.loadOlder();
      assert.deepEqual(
        lagged.rows.map((r) => r.tldr),
        ["m1", "m2"],
      );
      releaseSocket();
      await waitForStream(
        lagged,
        (v) => v.status === "live" && v.rows.length === 4,
        5_000,
        "lagged stream catches up to 4 rows",
      );
      assert.deepEqual(
        lagged.rows.map((r) => r.tldr),
        ["m1", "m2", "m3", "m4"],
      );
    } finally {
      stopLagged();
    }

    // 2) At 64-view capacity: close 2 views and immediately open 1 malformed (limit:0) + 1 valid (limit:65).
    const capClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:live-cap",
        keys: generateKeys(),
      }),
      live: { closeDelayMs: 0, reconnectBaseMs: 50 },
    });
    const capStops: (() => void)[] = [];
    const capViews = [];
    try {
      for (let i = 1; i <= 64; i += 1) {
        const v = capClient.live({ type: "tings", limit: i });
        capViews.push(v);
        capStops.push(v.subscribe(() => {}));
      }
      await waitForView(capViews[63]!, (v) => v.status === "live", 5_000, "64 views live");

      // Unsubscribe two and immediately open one bad + one good in the same tick.
      capStops[0]!();
      capStops[1]!();
      const badCap = capClient.live({ type: "tings", limit: 0 });
      const goodCap = capClient.live({ type: "tings", limit: 65 });
      const stopBadCap = badCap.subscribe(() => {});
      const stopGoodCap = goodCap.subscribe(() => {});
      capStops.push(stopBadCap, stopGoodCap);

      await Promise.all([
        waitForView(badCap, (v) => v.status === "closed", 5_000, "badCap closed"),
        waitForView(goodCap, (v) => v.status === "live", 5_000, "goodCap live"),
      ]);
      assert.equal(badCap.error?.code, "invalid_input");
    } finally {
      for (const s of capStops) s();
    }

    // 3) Credential conflict (`sessions::binding`) closes all views terminally with 409 conflict without reconnect storm.
    const conflictIdentity = "test:live-conflict-alice";
    const conflictKeys = generateKeys();
    const aliceClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: conflictIdentity,
        keys: conflictKeys,
      }),
      live: { closeDelayMs: 0, reconnectBaseMs: 50 },
    });
    await aliceClient.me.update({ name: "Alice" });
    const restricted = await aliceClient.restrict({
      identity: conflictIdentity,
      name: "Bob",
      tings: "*",
      actions: "*",
    });

    let conflictSocketOpens = 0;
    const conflictBase = signedTransport({
      url: daemon.url,
      token: restricted.token,
      identity: conflictIdentity,
      keys: conflictKeys,
    });
    const conflictClient = createClient({
      transport: {
        request: (req) => conflictBase.request(req),
        live: (signal) => {
          conflictSocketOpens += 1;
          return conflictBase.live(signal);
        },
      },
      live: { closeDelayMs: 0, reconnectBaseMs: 20 },
    });

    const cView1 = conflictClient.live({ type: "tings" });
    const cView2 = conflictClient.live({ type: "messages", ting: ting.id });
    const stopC1 = cView1.subscribe(() => {});
    const stopC2 = cView2.subscribe(() => {});
    try {
      await Promise.all([
        waitForView(cView1, (v) => v.status === "closed", 5_000, "cView1 closed on conflict"),
        waitForStream(cView2, (v) => v.status === "closed", 5_000, "cView2 closed on conflict"),
      ]);
      assert.equal(cView1.error?.code, "conflict");
      assert.equal(cView1.error?.status, 409);
      assert.equal(cView2.error?.code, "conflict");
      assert.equal(cView2.error?.status, 409);
      await sleep(80);
      assert.equal(conflictSocketOpens, 1, "Must not reconnect after deterministic credential conflict");
    } finally {
      stopC1();
      stopC2();
    }

    // 4) Malformed `resources` include containing `"32 MiB"` must not be misclassified as fatal size limit.
    const incClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:live-inc-32mib",
        keys: generateKeys(),
      }),
      live: { closeDelayMs: 0, reconnectBaseMs: 50 },
    });
    await incClient.in(ting.id).join();
    const badInc = incClient.live({
      type: "resources",
      ting: ting.id,
      path: "/*",
      include: ["32 MiB" as unknown as "workflow"],
    });
    const goodInc = incClient.live({ type: "messages", ting: ting.id });
    const stopBadInc = badInc.subscribe(() => {});
    const stopGoodInc = goodInc.subscribe(() => {});
    try {
      await Promise.all([
        waitForView(badInc, (v) => v.status === "closed", 5_000, "badInc closed"),
        waitForStream(goodInc, (v) => v.status === "live", 5_000, "goodInc live"),
      ]);
      assert.equal(badInc.error?.code, "invalid_input");
      assert.equal(goodInc.rows.length, 4);
    } finally {
      stopBadInc();
      stopGoodInc();
    }
  });

  it("measures loopback write-to-subscriber latency", async () => {
    const ting = await client.tings.create({ title: "Latency Bench" });
    const scoped = client.in(ting.id);
    await scoped.join();

    const msgView = client.live({ type: "messages", ting: ting.id });
    const resView = client.live({ type: "resources", ting: ting.id, path: "/*" });
    await scoped.exec(`printf 'init' > bench.txt`);

    const stopMsg = msgView.subscribe(() => {});
    const stopRes = resView.subscribe(() => {});
    try {
      await Promise.all([
      waitForStream(msgView, (v) => v.status === "live", 5_000, "bench msg live"),
      waitForView(
        resView,
        (v) => v.status === "live" && v.rows.some((r) => r.path === "/bench.txt"),
        5_000,
        "bench res live",
      ),
    ]);

    const msgStartToCb: number[] = [];
    const msgAckToCb: number[] = [];
    const iterations = 25;

    for (let i = 1; i <= iterations; i += 1) {
      const marker = `lat-msg-${i}`;
      let cbAt = 0;
      const arrived = waitForStream(
        msgView,
        (v) => {
          if (v.rows.some((r) => r.tldr === marker)) {
            if (cbAt === 0) cbAt = performance.now();
            return true;
          }
          return false;
        },
        5_000,
        marker,
      );
      const t0 = performance.now();
      await scoped.messages.send({ to: ["/"], tldr: marker });
      const tAck = performance.now();
      await arrived;
      msgStartToCb.push(cbAt - t0);
      msgAckToCb.push(cbAt - tAck);
    }

    const resStartToCb: number[] = [];
    const resAckToCb: number[] = [];
    for (let i = 1; i <= iterations; i += 1) {
      const tick = String(i);
      let cbAt = 0;
      const arrived = waitForView(
        resView,
        (v) => {
          const row = v.rows.find((r) => r.path === "/bench.txt");
          if (row?.fields?.tick === tick) {
            if (cbAt === 0) cbAt = performance.now();
            return true;
          }
          return false;
        },
        5_000,
        `bench tick ${i}`,
      );
      const t0 = performance.now();
      await scoped.resources.setFields("/bench.txt", { fields: { tick } });
      const tAck = performance.now();
      await arrived;
      resStartToCb.push(cbAt - t0);
      resAckToCb.push(cbAt - tAck);
    }

    const fmt = (nums: number[]) => {
      const sorted = [...nums].sort((a, b) => a - b);
      return `min=${sorted[0]!.toFixed(2)}ms p50=${percentile(sorted, 50).toFixed(2)}ms p95=${percentile(sorted, 95).toFixed(2)}ms max=${sorted[sorted.length - 1]!.toFixed(2)}ms`;
    };

    console.log(
      `[live-latency] messages.send (n=${iterations}): write-start->cb ${fmt(msgStartToCb)} | http-ack->cb ${fmt(msgAckToCb)}`,
    );
    console.log(
      `[live-latency] setFields     (n=${iterations}): write-start->cb ${fmt(resStartToCb)} | http-ack->cb ${fmt(resAckToCb)}`,
    );

    assert.ok(percentile([...msgStartToCb].sort((a, b) => a - b), 95) < 500);
    assert.ok(percentile([...resStartToCb].sort((a, b) => a - b), 95) < 500);

    } finally {
      stopMsg();
      stopRes();
      await sleep(80);
    }
  });
});

describe("live views survive repeated SIGKILL and restart of tingd during writes", () => {
  let daemon: TestDaemon;

  before(async () => {
    daemon = await startDaemon("ting-live-restart-");
  });

  after(async () => {
    await daemon.stop();
  });

  it("keeps every stream complete, ordered and duplicate-free, and every state view equal to a fresh query across 4 kill/restart cycles", async () => {
    const token = await daemon.issueToken("restart-test");

    const reader = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:restart-reader",
        keys: generateKeys(),
      }),
      live: {
        closeDelayMs: 50,
        reconnectBaseMs: 30,
        reconnectMaxMs: 150,
      },
    });
    const writer = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:restart-writer",
        keys: generateKeys(),
      }),
    });

    await reader.me.update({ name: "Restart Reader" });
    await writer.me.update({ name: "Restart Writer" });

    const ting = await writer.tings.create({ title: "Crash Recovery", slug: "crash-recovery" });
    await writer.in(ting.id).join();
    await reader.in(ting.id).join();
    // Subscribe reader to /alerts/** so feed receives deliveries too.
    const w = writer.in(ting.id);
    await w.exec(`mkdir -p alerts tasks && printf 'alerts\\n' > alerts/ops.md && printf 'tasks\\n' > tasks/.keep`);
    await reader.in(ting.id).subscriptions.add({ target: "/alerts/**", events: ["message"] });

    // Open all 4 stream view kinds + 3 state view kinds (using slug for messages view!).
    const messagesView = reader.live({ type: "messages", ting: "crash-recovery" });
    const eventsView = reader.live({ type: "events", ting: ting.id });
    const historyView = reader.live({ type: "history", ting: ting.id });
    const feedView = reader.live({ type: "feed" });
    const resourcesView = reader.live({ type: "resources", ting: ting.id, path: "/*" });
    const workflowsView = reader.live({ type: "workflows", ting: ting.id });
    const tingsView = reader.live({ type: "tings" });

    let sawReconnecting = false;
    const track = () => {
      if (messagesView.status === "reconnecting" || resourcesView.status === "reconnecting") {
        sawReconnecting = true;
      }
    };

    const stops = [
      messagesView.subscribe(track),
      eventsView.subscribe(track),
      historyView.subscribe(track),
      feedView.subscribe(track),
      resourcesView.subscribe(track),
      workflowsView.subscribe(track),
      tingsView.subscribe(track),
    ];
    try {
      const waitAllLive = (label: string) =>
      Promise.all([
        waitForStream(messagesView, (v) => v.status === "live", 10_000, `${label}: messages`),
        waitForStream(eventsView, (v) => v.status === "live", 10_000, `${label}: events`),
        waitForStream(historyView, (v) => v.status === "live", 10_000, `${label}: history`),
        waitForStream(feedView, (v) => v.status === "live", 10_000, `${label}: feed`),
        waitForView(resourcesView, (v) => v.status === "live", 10_000, `${label}: resources`),
        waitForView(workflowsView, (v) => v.status === "live", 10_000, `${label}: workflows`),
        waitForView(tingsView, (v) => v.status === "live", 10_000, `${label}: tings`),
      ]);

    await waitAllLive("initial");

    let expectedMessages = 0;

    for (let round = 1; round <= 4; round += 1) {
      // Write a batch BEFORE killing tingd.
      for (let i = 1; i <= 5; i += 1) {
        expectedMessages += 1;
        await w.messages.send({
          to: [i % 2 === 0 ? "/alerts/ops.md" : "/"],
          tldr: `r${round}-pre-${i}`,
        });
      }
      await w.exec(
        `printf 'round-${round}-pre' > file-${round}.txt && printf 'counter=${round}' > shared.txt`,
      );
      if (round === 2) {
        // Delete file-1.txt on round 2 to verify state removals across reconnects too.
        await w.exec(`rm -f file-1.txt`);
      }
      await w.workflows.create({
        target: `/tasks/task-${round}.md`,
        content: `# Task ${round}\n`,
        description: `Round ${round} task`,
      });

      // On round 3, rename the ting's slug before killing tingd to prove reconnect uses the canonical ting ID.
      if (round === 3) {
        await writer.tings.update(ting.id, { slug: "crash-recovery-renamed" });
      }

      // Fire writes in flight across the SIGKILL and restart of tingd!
      const inflightWrites = [1, 2].map((i) => {
        const tldr = `r${round}-inflight-${i}`;
        return w.messages.send({ to: ["/"], tldr }).then(() => tldr);
      });
      await daemon.restart("SIGKILL");
      const inflightSettled = await Promise.allSettled(inflightWrites);
      const fulfilledInflight: string[] = [];
      for (const outcome of inflightSettled) {
        if (outcome.status === "fulfilled") {
          fulfilledInflight.push(outcome.value);
        }
      }

      // Immediately write MORE changes after restart (potentially while reader is still reconnecting,
      // testing both stream catch-up replay and state view offline diffing).
      for (let i = 1; i <= 5; i += 1) {
        expectedMessages += 1;
        await w.messages.send({
          to: [i % 2 === 0 ? "/alerts/ops.md" : "/"],
          tldr: `r${round}-post-${i}`,
        });
      }
      await w.exec(`printf 'round-${round}-post' > file-${round}.txt`);

      await waitAllLive(`round-${round}`);
      await waitForStream(
        messagesView,
        (v) =>
          v.rows.some((r) => r.tldr === `r${round}-post-5`) &&
          fulfilledInflight.every((tldr) => v.rows.some((r) => r.tldr === tldr)),
        10_000,
        `round-${round} messages caught up`,
      );
    }

    assert.equal(sawReconnecting, true, "Must have observed reconnecting status during kills");

    // Wait for all views to settle on the final state.
    await Promise.all([
      waitForStream(
        messagesView,
        (v) => v.rows.some((r) => r.tldr === "r4-post-5") && v.rows.length >= expectedMessages,
        10_000,
        "final messages",
      ),
      waitForView(
        resourcesView,
        (v) =>
          v.rows.find((r) => r.path === "/file-4.txt")?.size === "round-4-post".length &&
          !v.rows.some((r) => r.path === "/file-1.txt"),
        10_000,
        "final resources",
      ),
      waitForView(workflowsView, (v) => v.rows.length === 4, 10_000, "final workflows"),
      waitForStream(feedView, (v) => v.rows.length >= 16, 10_000, "final feed"),
    ]);

    // Compare EVERY stream view against a fresh full HTTP query!
    const freshMessages = await reader.query({ type: "messages", ting: ting.id, limit: 200 });
    const freshEvents = await reader.query({ type: "events", ting: ting.id, limit: 500 });
    const freshHistory = await reader.query({ type: "history", ting: ting.id, limit: 200 });
    const freshFeed = await reader.query({ type: "feed", limit: 200 });

    assert.deepEqual(messagesView.rows, freshMessages.items, "messages stream must match fresh query");
    assert.deepEqual(eventsView.rows, freshEvents.items, "events stream must match fresh query");
    assert.deepEqual(historyView.rows, freshHistory.items, "history stream must match fresh query");
    assert.deepEqual(feedView.rows, freshFeed.items, "feed stream must match fresh query");

    // Explicitly verify strict ordering and zero duplicates on every stream.
    const checkUniqueOrdered = (nums: number[], name: string) => {
      assert.ok(nums.length > 0, `${name} should be non-empty`);
      for (let i = 1; i < nums.length; i += 1) {
        assert.ok(
          nums[i]! > nums[i - 1]!,
          `${name} not strictly ordered at ${i}: ${nums[i - 1]} -> ${nums[i]}`,
        );
      }
      assert.equal(new Set(nums).size, nums.length, `${name} contains duplicates`);
    };
    checkUniqueOrdered(messagesView.rows.map((r) => r.seq), "messages");
    checkUniqueOrdered(eventsView.rows.map((r) => r.seq), "events");
    checkUniqueOrdered(historyView.rows.map((r) => r.version), "history");
    checkUniqueOrdered(feedView.rows.map((r) => r.ordinal), "feed");

    // Compare EVERY state view against a fresh HTTP query!
    const freshResources = await reader.query({ type: "resources", ting: ting.id, path: "/*" });
    const freshWorkflows = await reader.query({ type: "workflows", ting: ting.id });
    const freshTings = await reader.query({ type: "tings" });

    assert.deepEqual(
      resourcesView.rows,
      freshResources.items,
      "resources state must match fresh query",
    );
    assert.deepEqual(
      workflowsView.rows,
      freshWorkflows.items,
      "workflows state must match fresh query",
    );
    assert.deepEqual(tingsView.rows, freshTings.items, "tings state must match fresh query");

    } finally {
      for (const stop of stops) stop();
      await sleep(80);
    }
  });
});

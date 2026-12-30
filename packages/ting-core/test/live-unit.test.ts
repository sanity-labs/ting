import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { TingError } from "ting-core";
import type {
  LiveSocket,
  LiveSocketCloseEvent,
  QueryResult,
  QueryRow,
  RequestOptions,
  TingQuery,
  Transport,
} from "ting-core";
import {
  MAX_INCOMING_FRAME_BYTES,
  MAX_LIVE_VIEWS,
  createLiveManager,
  type LiveOptions,
  type LiveScheduler,
} from "../dist/live.js";

interface FakeTimer {
  id: number;
  at: number;
  fn: () => void;
  cancelled: boolean;
}

class FakeClock implements LiveScheduler {
  private currentMs = 0;
  private nextId = 1;
  private timers: FakeTimer[] = [];
  private microtasks: (() => void)[] = [];
  randomValue = 0.5;

  now(): number {
    return this.currentMs;
  }

  random(): number {
    return this.randomValue;
  }

  setTimeout(fn: () => void, ms: number): unknown {
    const timer: FakeTimer = {
      id: this.nextId++,
      at: this.currentMs + Math.max(0, ms),
      fn,
      cancelled: false,
    };
    this.timers.push(timer);
    return timer;
  }

  clearTimeout(handle: unknown): void {
    const timer = handle as FakeTimer | undefined;
    if (timer) timer.cancelled = true;
  }

  queueMicrotask(fn: () => void): void {
    this.microtasks.push(fn);
  }

  async flushMicrotasks(): Promise<void> {
    // Drain both JS Promise microtasks and fake scheduler microtasks.
    for (let i = 0; i < 20; i += 1) {
      while (this.microtasks.length > 0) {
        const fn = this.microtasks.shift()!;
        fn();
      }
      await Promise.resolve();
      if (this.microtasks.length === 0) break;
    }
  }

  async advance(ms: number): Promise<void> {
    const target = this.currentMs + ms;
    await this.flushMicrotasks();
    for (;;) {
      this.timers = this.timers.filter((t) => !t.cancelled);
      this.timers.sort((a, b) => a.at - b.at || a.id - b.id);
      const next = this.timers[0];
      if (!next || next.at > target) break;
      this.timers.shift();
      this.currentMs = next.at;
      if (!next.cancelled) {
        next.fn();
      }
      await this.flushMicrotasks();
    }
    this.currentMs = target;
    await this.flushMicrotasks();
  }
}

class FakeSocket implements LiveSocket {
  readonly sent: unknown[] = [];
  readonly closeCalls: { code?: number; reason?: string }[] = [];
  private messageListeners = new Set<(frame: unknown) => void>();
  private closeListeners = new Set<(event: LiveSocketCloseEvent) => void>();
  private buffered: unknown[] = [];
  private closedEvent: LiveSocketCloseEvent | null = null;
  private state: "open" | "closing" | "closed" = "open";
  /** When true, calling close() simulates a half-open socket that never emits onClose. */
  hangOnClose = false;

  get readyState(): "open" | "closing" | "closed" {
    return this.state;
  }

  send(frame: unknown): void {
    if (this.state !== "open") {
      throw new Error("FakeSocket is not open");
    }
    this.sent.push(structuredClone(frame));
  }

  close(code?: number, reason?: string): void {
    this.closeCalls.push({ code, reason });
    if (this.state === "closed") return;
    if (this.hangOnClose) {
      this.state = "closing";
      return;
    }
    this.emitClose(code ?? 1000, reason ?? "");
  }

  onMessage(listener: (frame: unknown) => void): () => void {
    this.messageListeners.add(listener);
    if (this.buffered.length > 0) {
      const pending = this.buffered.splice(0, this.buffered.length);
      for (const frame of pending) {
        listener(frame);
      }
    }
    return () => {
      this.messageListeners.delete(listener);
    };
  }

  onClose(listener: (event: LiveSocketCloseEvent) => void): () => void {
    if (this.closedEvent !== null) {
      listener(this.closedEvent);
      return () => {};
    }
    this.closeListeners.add(listener);
    return () => {
      this.closeListeners.delete(listener);
    };
  }

  emitMessage(frame: unknown): void {
    if (this.messageListeners.size === 0) {
      this.buffered.push(frame);
      return;
    }
    for (const listener of [...this.messageListeners]) {
      listener(frame);
    }
  }

  emitClose(code = 1006, reason = ""): void {
    if (this.state === "closed") return;
    this.state = "closed";
    const ev: LiveSocketCloseEvent = { code, reason };
    this.closedEvent = ev;
    for (const listener of [...this.closeListeners]) {
      listener(ev);
    }
  }
}

interface PendingConnect {
  signal?: AbortSignal;
  resolve(socket: FakeSocket): void;
  reject(err: unknown): void;
}

function makeHarness(
  options?: LiveOptions,
  httpQueryHandler?: (
    q: TingQuery,
    opts?: RequestOptions,
  ) => Promise<QueryResult<QueryRow<TingQuery>>>,
) {
  const clock = new FakeClock();
  const pendingConnects: PendingConnect[] = [];
  const sockets: FakeSocket[] = [];
  const httpQueries: TingQuery[] = [];

  const transport: Transport = {
    async request() {
      throw new Error("Unexpected transport.request in unit test");
    },
    live(signal?: AbortSignal): Promise<LiveSocket> {
      return new Promise<LiveSocket>((resolve, reject) => {
        pendingConnects.push({
          signal,
          resolve(sock) {
            sockets.push(sock);
            resolve(sock);
          },
          reject,
        });
      });
    },
  };

  const query = async <Q extends TingQuery>(
    q: Q,
    opts?: RequestOptions,
  ): Promise<QueryResult<QueryRow<Q>>> => {
    httpQueries.push(structuredClone(q));
    if (!httpQueryHandler) {
      return { items: [], more: false, through: null } as QueryResult<QueryRow<Q>>;
    }
    return (await httpQueryHandler(q, opts)) as QueryResult<QueryRow<Q>>;
  };

  const manager = createLiveManager({
    transport,
    query,
    options,
    scheduler: clock,
  });

  async function acceptNextSocket(configure?: (sock: FakeSocket) => void): Promise<FakeSocket> {
    assert.ok(pendingConnects.length > 0, "Expected a pending transport.live() call");
    const next = pendingConnects.shift()!;
    const sock = new FakeSocket();
    configure?.(sock);
    next.resolve(sock);
    await clock.flushMicrotasks();
    return sock;
  }

  return { clock, pendingConnects, sockets, httpQueries, manager, acceptNextSocket };
}

describe("live views unit state machine", () => {
  it("defers socket open until first subscribe and shares equal queries regardless of key or include order", async () => {
    const h = makeHarness({ closeDelayMs: 1000 });

    const v1 = h.manager.live({
      type: "resources",
      ting: "t-12345",
      path: "/*",
      include: ["workflow", "messages", "workflow"],
      limit: undefined,
    });
    const v2 = h.manager.live({
      include: ["messages", "workflow"],
      path: "/*",
      ting: "t-12345",
      type: "resources",
    });

    assert.equal(v1, v2, "Equal queries must share the same view instance");
    assert.equal(h.pendingConnects.length, 0, "Creating a view must not open a socket");
    assert.equal("loadOlder" in v1, false, "State views must not expose loadOlder");

    const stream = h.manager.live({ type: "messages", ting: "t-12345" });
    assert.equal("loadOlder" in stream, true, "Stream views must expose loadOlder");

    const stop1 = v1.subscribe(() => {});
    const stop2 = stream.subscribe(() => {});
    assert.equal(h.pendingConnects.length, 1, "Multiple views must share one socket");

    const sock = await h.acceptNextSocket();
    assert.equal(sock.sent.length, 1);
    const frame = sock.sent[0] as { generation: number; replace: Record<string, unknown> };
    assert.equal(frame.generation, 1);
    assert.equal(Object.keys(frame.replace).length, 2);

    stop1();
    stop2();
    // Still open during close delay.
    await h.clock.advance(500);
    assert.equal(sock.readyState, "open");
    // Closes after close delay when no views remain.
    await h.clock.advance(600);
    assert.equal(sock.readyState, "closed");
  });

  it("handles view reopened during close delay without reloading, and after close delay with a fresh wire ID", async () => {
    const h = makeHarness({ closeDelayMs: 2000 });
    const q = { type: "messages", ting: "t-12345" } as const;

    const v1 = h.manager.live(q);
    let calls = 0;
    const stop1 = v1.subscribe(() => {
      calls += 1;
    });
    const sock = await h.acceptNextSocket();
    const firstReplace = sock.sent[0] as { replace: Record<string, unknown> };
    const wireId1 = Object.keys(firstReplace.replace)[0]!;

    sock.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        {
          view: wireId1,
          snapshot: [{ id: "msg-1", seq: 1, ting: "t-12345", tldr: "one" }],
          through: 1,
          more: false,
        },
      ],
    });
    assert.equal(v1.status, "live");
    assert.equal(v1.rows.length, 1);
    assert.equal(calls, 1);

    // Unsubscribe -> enters close delay, stays open on server and keeps receiving updates.
    stop1();
    await h.clock.advance(1000);
    assert.equal(sock.sent.length, 1, "Must not send close during close delay");

    sock.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        {
          view: wireId1,
          append: [{ id: "msg-2", seq: 2, ting: "t-12345", tldr: "two" }],
          through: 2,
          more: false,
        },
      ],
    });
    assert.equal(v1.rows.length, 2);

    // Reopen during close delay -> same view, zero reload, timer cancelled.
    const v1b = h.manager.live(q);
    assert.equal(v1b, v1);
    const stop1b = v1b.subscribe(() => {});
    await h.clock.advance(3000);
    assert.equal(v1b.status, "live");
    assert.equal(v1b.rows.length, 2);
    assert.equal(sock.sent.length, 1, "Reopening during close delay must not send any edit");

    // Keep another view open so socket stays open when v1 closes.
    const other = h.manager.live({ type: "tings" });
    const stopOther = other.subscribe(() => {});
    await h.clock.flushMicrotasks();

    // Now let v1's close delay expire.
    stop1b();
    await h.clock.advance(2000);
    assert.equal(v1.status, "closed");

    // Reopen after close delay -> brand new view and fresh wire ID.
    const v2 = h.manager.live(q);
    assert.notEqual(v2, v1);
    const stop2 = v2.subscribe(() => {});
    await h.clock.flushMicrotasks();

    const lastOpen = sock.sent[sock.sent.length - 1] as { open: Record<string, unknown> };
    const wireId2 = Object.keys(lastOpen.open)[0]!;
    assert.notEqual(wireId2, wireId1);

    // Late frame for wireId1 must be ignored and must not contaminate v2.
    sock.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        {
          view: wireId1,
          append: [{ id: "msg-stale", seq: 99, ting: "t-12345", tldr: "stale" }],
          through: 99,
          more: false,
        },
      ],
    });
    assert.equal(v2.rows.length, 0);

    stop2();
    stopOther();
  });

  it("applies old-generation frames for retained views while ignoring removed views", async () => {
    const h = makeHarness({ closeDelayMs: 0 });
    const v1 = h.manager.live({ type: "messages", ting: "t-12345", to: "/a" });
    const v2 = h.manager.live({ type: "messages", ting: "t-12345", to: "/b" });
    const stop1 = v1.subscribe(() => {});
    const stop2 = v2.subscribe(() => {});

    const sock = await h.acceptNextSocket();
    const entries = Object.entries(
      (sock.sent[0] as { replace: Record<string, { to?: string }> }).replace,
    );
    const id1 = entries.find(([, q]) => q.to === "/a")![0];
    const id2 = entries.find(([, q]) => q.to === "/b")![0];

    // Remove v2 and add v3 BEFORE gen-1 frames arrive.
    stop2();
    const v3 = h.manager.live({ type: "messages", ting: "t-12345", to: "/c" });
    const stop3 = v3.subscribe(() => {});
    await h.clock.flushMicrotasks();

    // In-flight gen-1 batch arrives with changes for both v1 and removed v2.
    sock.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        {
          view: id1,
          snapshot: [{ id: "m1", seq: 1, ting: "t-12345", tldr: "for a" }],
          through: 1,
          more: false,
        },
        {
          view: id2,
          snapshot: [{ id: "m2", seq: 2, ting: "t-12345", tldr: "for b" }],
          through: 2,
          more: false,
        },
      ],
    });

    assert.equal(v1.status, "live");
    assert.equal(v1.rows.length, 1);
    assert.equal(v2.status, "closed");
    assert.equal(v2.rows.length, 0);
    assert.equal(v3.status, "connecting");

    stop1();
    stop3();
  });

  it("applies a batch atomically before notifying, notifies shared callbacks once, isolates throws, and handles subscribe/unsubscribe in callbacks", async () => {
    const h = makeHarness({ closeDelayMs: 0 });
    const vA = h.manager.live({ type: "resources", ting: "t-12345", path: "/*" });
    const vB = h.manager.live({ type: "messages", ting: "t-12345" });

    let sharedCalls = 0;
    const observedPairs: [number, number][] = [];
    const sharedCb = () => {
      sharedCalls += 1;
      observedPairs.push([vA.rows.length, vB.rows.length]);
    };

    let secondCbCalls = 0;
    let stopSecond: (() => void) | null = null;
    let addedLaterCalls = 0;

    const throwingCb = () => {
      stopSecond?.();
      vA.subscribe(() => {
        addedLaterCalls += 1;
      });
      throw new Error("subscriber boom");
    };

    const stopA1 = vA.subscribe(throwingCb);
    stopSecond = vA.subscribe(() => {
      secondCbCalls += 1;
    });
    const stopA3 = vA.subscribe(sharedCb);
    const stopB1 = vB.subscribe(sharedCb);

    const sock = await h.acceptNextSocket();
    const entries = Object.entries(
      (sock.sent[0] as { replace: Record<string, { type: string }> }).replace,
    );
    const idA = entries.find(([, q]) => q.type === "resources")![0];
    const idB = entries.find(([, q]) => q.type === "messages")![0];

    sock.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        { view: idA, snapshot: [{ id: "res-1", path: "/a" }], more: false },
        {
          view: idB,
          snapshot: [{ id: "msg-1", seq: 1, ting: "t-12345", tldr: "hi" }],
          through: 1,
          more: false,
        },
      ],
    });

    assert.equal(sharedCalls, 1, "Shared callback must be notified at most once per batch");
    assert.deepEqual(observedPairs, [[1, 1]], "Both views must be updated before any callback runs");
    assert.equal(secondCbCalls, 0, "Callback unsubscribed during batch must not run");
    assert.equal(addedLaterCalls, 0, "Callback added during batch must not run for current batch");
    assert.equal(Object.isFrozen(vA.rows), true, "rows must be immutable");
    assert.equal(Object.isFrozen(vB.rows), true, "rows must be immutable");

    stopA1();
    stopA3();
    stopB1();
  });

  it("handles multi-frame stream replay on reconnect, distinguishes snapshot vs forward `more`, and resumes from intermediate through", async () => {
    const h = makeHarness({
      closeDelayMs: 0,
      reconnectBaseMs: 100,
      reconnectMaxMs: 1000,
    });
    const v = h.manager.live({ type: "messages", ting: "review-slug", limit: 2 });
    const statuses: string[] = [];
    const stop = v.subscribe(() => {
      statuses.push(v.status);
    });

    const sock1 = await h.acceptNextSocket();
    const id1 = Object.keys((sock1.sent[0] as { replace: Record<string, unknown> }).replace)[0]!;

    // Snapshot returns canonical ting ID "t-abcde" and more: true (older rows exist).
    sock1.emitMessage({
      generation: 1,
      ting: "t-abcde",
      changes: [
        {
          view: id1,
          snapshot: [
            { id: "m9", seq: 9, ting: "t-abcde", tldr: "9" },
            { id: "m10", seq: 10, ting: "t-abcde", tldr: "10" },
          ],
          through: 10,
          more: true,
        },
      ],
    });
    assert.equal(v.status, "live");
    assert.equal(v.more, true);
    assert.equal(v.through, 10);

    // Disconnect -> status becomes reconnecting, rows preserved.
    sock1.emitClose(1006, "dropped");
    assert.equal(v.status, "reconnecting");
    assert.equal(v.rows.length, 2);
    assert.equal(v.more, true);

    // Reconnect after backoff -> resumes with canonical ting ID and after: 10.
    await h.clock.advance(200);
    const sock2 = await h.acceptNextSocket();
    const replace2 = (sock2.sent[0] as { replace: Record<string, Record<string, unknown>> }).replace;
    const id2 = Object.keys(replace2)[0]!;
    assert.equal(replace2[id2]!.ting, "t-abcde", "Reconnect must use canonical ting ID");
    assert.equal(replace2[id2]!.after, 10, "Reconnect must resume from last applied through");

    // Replay frame 1: more: true (more newer rows remain) -> MUST stay "reconnecting"!
    sock2.emitMessage({
      generation: 2,
      ting: "t-abcde",
      changes: [
        {
          view: id2,
          append: [
            { id: "m10", seq: 10, ting: "t-abcde", tldr: "dup" },
            { id: "m11", seq: 11, ting: "t-abcde", tldr: "11" },
          ],
          through: 11,
          more: true,
        },
      ],
    });
    assert.equal(v.status, "reconnecting", "Must remain reconnecting while forward replay has more=true");
    assert.equal(v.through, 11);
    assert.equal(v.more, true, "Older-rows flag must not be clobbered by forward replay");
    assert.deepEqual(
      v.rows.map((r) => r.seq),
      [9, 10, 11],
      "Duplicate seq 10 must be deduplicated",
    );

    // Drop mid-replay! Next reconnect must resume from intermediate through=11.
    sock2.emitClose(1006, "dropped mid replay");
    await h.clock.advance(200);
    const sock3 = await h.acceptNextSocket();
    const replace3 = (sock3.sent[0] as { replace: Record<string, Record<string, unknown>> }).replace;
    const id3 = Object.keys(replace3)[0]!;
    assert.equal(replace3[id3]!.after, 11);

    // Final replay frame: more: false -> NOW caught up and becomes "live"!
    sock3.emitMessage({
      generation: 3,
      ting: "t-abcde",
      changes: [
        {
          view: id3,
          append: [{ id: "m12", seq: 12, ting: "t-abcde", tldr: "12" }],
          through: 12,
          more: false,
        },
      ],
    });
    assert.equal(v.status, "live");
    assert.equal(v.error, null);
    assert.equal(v.more, true, "Older-rows flag must still remain true after forward more:false");
    assert.deepEqual(
      v.rows.map((r) => r.seq),
      [9, 10, 11, 12],
    );

    stop();
  });

  it("reloads state views on reconnect, detects offline changes, and preserves unchanged row object identity", async () => {
    const h = makeHarness({ closeDelayMs: 0, reconnectBaseMs: 50 });
    const v = h.manager.live({ type: "resources", ting: "t-12345", path: "/*" });
    const stop = v.subscribe(() => {});

    const sock1 = await h.acceptNextSocket();
    const id1 = Object.keys((sock1.sent[0] as { replace: Record<string, unknown> }).replace)[0]!;

    sock1.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        {
          view: id1,
          snapshot: [
            { id: "r1", path: "/a", fields: { status: "ok" } },
            { id: "r2", path: "/b", fields: { status: "draft" } },
            { id: "r3", path: "/c", fields: {} },
          ],
          more: false,
        },
      ],
    });
    const origR1 = v.rows[0]!;
    const origR2 = v.rows[1]!;

    // Live delta updates r2 only -> r1 keeps exact object identity.
    sock1.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        {
          view: id1,
          upsert: [{ id: "r2", path: "/b", fields: { status: "review" } }],
          remove: [],
          order: ["r1", "r2", "r3"],
          more: false,
        },
      ],
    });
    assert.equal(v.rows[0], origR1, "Unchanged row must keep object identity across delta");
    assert.notEqual(v.rows[1], origR2);

    // Disconnect and change state offline: r1 unchanged, r2 modified, r3 deleted, r4 added.
    sock1.emitClose(1006, "net");
    assert.equal(v.status, "reconnecting");
    await h.clock.advance(100);
    const sock2 = await h.acceptNextSocket();
    const id2 = Object.keys((sock2.sent[0] as { replace: Record<string, unknown> }).replace)[0]!;

    sock2.emitMessage({
      generation: 2,
      ting: "t-12345",
      changes: [
        {
          view: id2,
          snapshot: [
            { id: "r1", path: "/a", fields: { status: "ok" } },
            { id: "r2", path: "/b", fields: { status: "done" } },
            { id: "r4", path: "/d", fields: {} },
          ],
          more: false,
        },
      ],
    });

    assert.equal(v.status, "live");
    assert.equal(v.rows.length, 3);
    assert.equal(v.rows[0], origR1, "Unchanged row must keep object identity across reconnect snapshot");
    assert.deepEqual(
      v.rows.map((r) => r.id),
      ["r1", "r2", "r4"],
    );

    stop();
  });

  it("handles loadOlder racing with live appends, reconnects, and terminal closure", async () => {
    let resolveOlder1!: (res: QueryResult<QueryRow<TingQuery>>) => void;
    let resolveOlder2!: (res: QueryResult<QueryRow<TingQuery>>) => void;
    let callCount = 0;

    const h = makeHarness({ closeDelayMs: 0, reconnectBaseMs: 50 }, async () => {
      callCount += 1;
      if (callCount === 1) {
        return new Promise((r) => {
          resolveOlder1 = r;
        });
      }
      return new Promise((r) => {
        resolveOlder2 = r;
      });
    });

    const v = h.manager.live({ type: "messages", ting: "slug-x", limit: 2 });
    const stop = v.subscribe(() => {});
    const sock1 = await h.acceptNextSocket();
    const id1 = Object.keys((sock1.sent[0] as { replace: Record<string, unknown> }).replace)[0]!;

    sock1.emitMessage({
      generation: 1,
      ting: "t-99999",
      changes: [
        {
          view: id1,
          snapshot: [
            { id: "m5", seq: 5, ting: "t-99999", tldr: "5" },
            { id: "m6", seq: 6, ting: "t-99999", tldr: "6" },
          ],
          through: 6,
          more: true,
        },
      ],
    });

    // Start two concurrent loadOlder() calls -> deduplicated into one HTTP query.
    const p1 = v.loadOlder();
    const p2 = v.loadOlder();
    assert.equal(h.httpQueries.length, 1);
    assert.deepEqual(h.httpQueries[0], {
      type: "messages",
      ting: "t-99999",
      limit: 2,
      before: 5,
    });

    // While HTTP is in flight, live append arrives AND socket drops & reconnects with another append!
    sock1.emitMessage({
      generation: 1,
      ting: "t-99999",
      changes: [
        {
          view: id1,
          append: [{ id: "m7", seq: 7, ting: "t-99999", tldr: "7" }],
          through: 7,
          more: false,
        },
      ],
    });
    sock1.emitClose(1006, "drop");
    await h.clock.advance(100);
    const sock2 = await h.acceptNextSocket();
    const id2 = Object.keys((sock2.sent[0] as { replace: Record<string, unknown> }).replace)[0]!;
    sock2.emitMessage({
      generation: 2,
      ting: "t-99999",
      changes: [
        {
          view: id2,
          append: [{ id: "m8", seq: 8, ting: "t-99999", tldr: "8" }],
          through: 8,
          more: false,
        },
      ],
    });

    // Now resolve the first loadOlder with seqs 3, 4 (plus an overlapping dup seq 5).
    resolveOlder1({
      items: [
        { id: "m3", seq: 3, ting: "t-99999", tldr: "3" },
        { id: "m4", seq: 4, ting: "t-99999", tldr: "4" },
        { id: "m5", seq: 5, ting: "t-99999", tldr: "dup" },
      ] as QueryRow<TingQuery>[],
      more: true,
      through: 8,
    });
    await Promise.all([p1, p2]);

    assert.deepEqual(
      v.rows.map((r) => r.seq),
      [3, 4, 5, 6, 7, 8],
    );
    assert.equal(v.more, true);

    // Start second loadOlder, then server closes the view terminally (forbidden) while it's in flight.
    const p3 = v.loadOlder();
    sock2.emitMessage({
      generation: 2,
      ting: "t-99999",
      changes: [{ view: id2, closed: true, error: "forbidden", message: "Left ting" }],
    });
    assert.equal(v.status, "closed");
    assert.equal(v.rows.length, 0);

    resolveOlder2({
      items: [{ id: "m1", seq: 1, ting: "t-99999", tldr: "1" }] as QueryRow<TingQuery>[],
      more: false,
      through: 8,
    });
    await assert.rejects(
      () => p3,
      (err: unknown) => err instanceof TingError && err.code === "forbidden",
    );
    assert.equal(v.rows.length, 0, "Closed view must stay empty even after late loadOlder resolves");

    stop();
  });

  it("isolates malformed queries in batched replace, handles temporary vs terminal view closure, and closes all views on auth failure", async () => {
    const h = makeHarness({ closeDelayMs: 0, reconnectBaseMs: 50 });

    const good = h.manager.live({ type: "messages", ting: "t-11111" });
    const bad = h.manager.live({ type: "messages", ting: "t-11111", before: 5 });
    const stopGood = good.subscribe(() => {});
    const stopBad = bad.subscribe(() => {});

    const sock1 = await h.acceptNextSocket();
    // Initial replace sent both views together.
    assert.equal(sock1.sent.length, 1);

    // Server rejects the whole replace atomically with invalid_input.
    sock1.emitMessage({ error: "invalid_input", message: "Use HTTP for historical pages" });
    await h.clock.flushMicrotasks();

    // Manager falls back to individual open frames for each view!
    assert.equal(sock1.sent.length, 3);
    const open1 = sock1.sent[1] as { generation: number; open: Record<string, { before?: number }> };
    const open2 = sock1.sent[2] as { generation: number; open: Record<string, { before?: number }> };
    const [goodFrame, badFrame] =
      Object.values(open1.open)[0]!.before === undefined ? [open1, open2] : [open2, open1];
    const goodId = Object.keys(goodFrame.open)[0]!;

    // Respond in the exact order they were sent!
    if (open1 === goodFrame) {
      sock1.emitMessage({
        generation: goodFrame.generation,
        ting: "t-11111",
        changes: [{ view: goodId, snapshot: [], through: 0, more: false }],
      });
      sock1.emitMessage({ error: "invalid_input", message: "Use HTTP for historical pages" });
    } else {
      sock1.emitMessage({ error: "invalid_input", message: "Use HTTP for historical pages" });
      sock1.emitMessage({
        generation: goodFrame.generation,
        ting: "t-11111",
        changes: [{ view: goodId, snapshot: [], through: 0, more: false }],
      });
    }

    assert.equal(bad.status, "closed");
    assert.equal(bad.error?.code, "invalid_input");
    assert.equal(good.status, "live");
    assert.equal(good.error, null);

    // Temporary per-view closure (`unavailable`) keeps rows and reopens with backoff.
    sock1.emitMessage({
      generation: goodFrame.generation,
      ting: "t-11111",
      changes: [{ view: goodId, closed: true, error: "unavailable", message: "Try again" }],
    });
    assert.equal(good.status, "reconnecting");
    const tempErr = good.error as TingError | null;
    assert.equal(tempErr?.code, "unavailable");

    await h.clock.advance(100);
    const reopenFrame = sock1.sent[sock1.sent.length - 1] as {
      generation: number;
      open: Record<string, unknown>;
    };
    const reopenedId = Object.keys(reopenFrame.open)[0]!;
    sock1.emitMessage({
      generation: reopenFrame.generation,
      ting: "t-11111",
      changes: [{ view: reopenedId, append: [], through: 0, more: false }],
    });
    assert.equal(good.status, "live");

    // Auth failure closes all views terminally and does NOT reconnect.
    sock1.emitMessage({ error: "unauthorized", message: "Token revoked" });
    sock1.emitClose(1000, "");
    assert.equal(good.status, "closed");
    const authErr = good.error as TingError | null;
    assert.equal(authErr?.status, 401);
    assert.equal(authErr?.code, "unauthorized");
    assert.equal(good.rows.length, 0);

    await h.clock.advance(60_000);
    assert.equal(h.pendingConnects.length, 0, "Must not reconnect after authentication failure");

    stopGood();
    stopBad();
  });

  it("handles buffered auth-error frame arriving before onMessage registration", async () => {
    const h = makeHarness({ closeDelayMs: 0 });
    const v = h.manager.live({ type: "tings" });
    const stop = v.subscribe(() => {});

    // Simulate tingd sending unauthorized + Close immediately after login frame before listeners attach.
    await h.acceptNextSocket((sock) => {
      sock.emitMessage({ error: "identity_proof", message: "Bad signature" });
      sock.emitClose(1000, "");
    });

    assert.equal(v.status, "closed");
    assert.equal(v.error?.status, 403);
    assert.equal(v.error?.code, "identity_proof");
    await h.clock.advance(10_000);
    assert.equal(h.pendingConnects.length, 0);

    stop();
  });

  it("enforces the 64-view limit (evicting idle closing views first) and 128 KiB incoming frame limit", async () => {
    const h = makeHarness({ closeDelayMs: 5000 });
    const stops: (() => void)[] = [];

    for (let i = 0; i < MAX_LIVE_VIEWS; i += 1) {
      const v = h.manager.live({ type: "resources", ting: "t-12345", path: `/dir${i}/*` });
      stops.push(v.subscribe(() => {}));
    }
    const sock = await h.acceptNextSocket();
    assert.equal(sock.sent.length, 1);

    // 65th view while all 64 have active subscribers fails ONLY the 65th view.
    let v65Notified = false;
    const v65 = h.manager.live({ type: "resources", ting: "t-12345", path: "/dir65/*" });
    const stop65 = v65.subscribe(() => {
      v65Notified = true;
    });
    assert.equal(v65.status, "closed");
    assert.equal(v65.error?.code, "invalid_input");
    assert.match(v65.error?.message ?? "", /64/);
    await h.clock.flushMicrotasks();
    assert.equal(v65Notified, true);
    stop65();

    // Unsubscribe 1 view (now in close delay) -> opening a new 65th view evicts it and succeeds!
    stops[0]!();
    const v66 = h.manager.live({ type: "resources", ting: "t-12345", path: "/dir66/*" });
    const stop66 = v66.subscribe(() => {});
    assert.equal(v66.status, "connecting");
    await h.clock.flushMicrotasks();
    const closeFrame = sock.sent[sock.sent.length - 2] as { close?: string[] };
    const openFrame = sock.sent[sock.sent.length - 1] as { open?: Record<string, unknown> };
    assert.equal(closeFrame.close?.length, 1, "Close frame must be sent before open frame");
    assert.equal(Object.keys(openFrame.open ?? {}).length, 1);

    // Single view > 128 KiB fails only that view without touching socket.
    stops[1]!();
    const huge = h.manager.live({
      type: "search",
      ting: "t-12345",
      text: "x".repeat(MAX_INCOMING_FRAME_BYTES),
    });
    const stopHuge = huge.subscribe(() => {});
    assert.equal(huge.status, "closed");
    assert.equal(huge.error?.status, 413);
    assert.equal(huge.error?.code, "payload_too_large");

    stopHuge();
    stop66();
    for (let i = 2; i < stops.length; i += 1) {
      stops[i]!();
    }
  });

  it("chunks multi-view replace frames that exceed 128 KiB into compliant frames", async () => {
    const h = makeHarness({ closeDelayMs: 0 });
    const stops: (() => void)[] = [];
    // 5 views * 35 KiB each = ~175 KiB > 128 KiB -> must split into >= 2 frames!
    for (let i = 0; i < 5; i += 1) {
      const v = h.manager.live({
        type: "search",
        ting: "t-12345",
        text: `${i}-` + "a".repeat(35_000),
      });
      stops.push(v.subscribe(() => {}));
    }

    const sock = await h.acceptNextSocket();
    assert.ok(sock.sent.length >= 2, `Expected chunked frames, got ${sock.sent.length}`);
    for (const frame of sock.sent) {
      const bytes = new TextEncoder().encode(JSON.stringify(frame)).length;
      assert.ok(
        bytes <= MAX_INCOMING_FRAME_BYTES,
        `Frame exceeded 128 KiB limit (${bytes} bytes)`,
      );
    }
    assert.ok("replace" in (sock.sent[0] as object));
    assert.ok("open" in (sock.sent[1] as object));

    for (const s of stops) s();
  });

  it("detects half-open connections via idle probe while keeping responsive idle sockets open", async () => {
    const h = makeHarness({
      closeDelayMs: 0,
      reconnectBaseMs: 100,
      heartbeatIntervalMs: 1000,
      heartbeatTimeoutMs: 300,
    });
    const v = h.manager.live({ type: "tings" });
    const stop = v.subscribe(() => {});

    const sock1 = await h.acceptNextSocket();
    const id1 = Object.keys((sock1.sent[0] as { replace: Record<string, unknown> }).replace)[0]!;
    sock1.emitMessage({
      generation: 1,
      changes: [{ view: id1, snapshot: [], more: false }],
    });
    assert.equal(v.status, "live");

    // Healthy idle socket: after 1000ms sends `{}` probe; tingd replies with expected error -> stays live!
    await h.clock.advance(1000);
    assert.deepEqual(sock1.sent[sock1.sent.length - 1], {});
    sock1.emitMessage({ error: "invalid_input", message: "Send replace or open/close" });
    await h.clock.advance(500);
    assert.equal(v.status, "live", "Healthy idle socket must stay live after probe reply");
    assert.equal(sock1.readyState, "open");

    // Now simulate a half-open socket (no reply AND close() hangs forever).
    sock1.hangOnClose = true;
    await h.clock.advance(500); // reaches 1000ms since last frame -> sends second `{}`
    assert.deepEqual(sock1.sent[sock1.sent.length - 1], {});
    await h.clock.advance(300); // heartbeatTimeoutMs elapses -> force-disconnect & reconnect!

    assert.equal(v.status, "reconnecting");
    assert.ok(sock1.closeCalls.length >= 1);

    await h.clock.advance(200);
    const sock2 = await h.acceptNextSocket();
    const id2 = Object.keys((sock2.sent[0] as { replace: Record<string, unknown> }).replace)[0]!;
    sock2.emitMessage({
      generation: 2,
      changes: [{ view: id2, snapshot: [], more: false }],
    });
    assert.equal(v.status, "live");

    stop();
  });

  it("aborts and closes a socket if all subscribers leave before transport.live() resolves", async () => {
    const h = makeHarness({ closeDelayMs: 0 });
    const v = h.manager.live({ type: "tings" });
    const stop = v.subscribe(() => {});
    assert.equal(h.pendingConnects.length, 1);
    const pending = h.pendingConnects[0]!;
    assert.equal(pending.signal?.aborted, false);

    stop();
    assert.equal(v.status, "closed");
    assert.equal(pending.signal?.aborted, true);

    // Even if a transport ignores abort and resolves anyway, the manager immediately closes the socket.
    const lateSock = await h.acceptNextSocket();
    assert.equal(lateSock.readyState, "closed");
    assert.equal(lateSock.sent.length, 0);
  });

  it("never advances forward cursor from loadOlder before initial live batch or after pre-batch drop", async () => {
    const h = makeHarness({ closeDelayMs: 0, reconnectBaseMs: 50 }, async () => ({
      items: [
        { id: "m1", seq: 1, ting: "t-12345", tldr: "1" },
        { id: "m2", seq: 2, ting: "t-12345", tldr: "2" },
      ] as QueryRow<TingQuery>[],
      more: false,
      // Real tingd returns stream head (4) on a before:3 backward page.
      through: 4,
    }));

    const v = h.manager.live({ type: "messages", ting: "t-12345", after: 2 });
    const stop = v.subscribe(() => {});

    // Run loadOlder() BEFORE the first socket finishes connecting.
    await v.loadOlder();
    assert.equal(v.through, null, "HTTP backward page must never set forward through");
    assert.deepEqual(
      v.rows.map((r) => r.seq),
      [1, 2],
    );

    // First socket connects -> must still send after: 2 (NOT after: 4!).
    const sock1 = await h.acceptNextSocket();
    const rep1 = (sock1.sent[0] as { replace: Record<string, Record<string, unknown>> }).replace;
    const id1 = Object.keys(rep1)[0]!;
    assert.equal(rep1[id1]!.after, 2);

    // Drop first socket BEFORE any live batch arrives -> reconnect must STILL send after: 2!
    sock1.emitClose(1006, "dropped before first batch");
    await h.clock.advance(100);
    const sock2 = await h.acceptNextSocket();
    const rep2 = (sock2.sent[0] as { replace: Record<string, Record<string, unknown>> }).replace;
    const id2 = Object.keys(rep2)[0]!;
    assert.equal(rep2[id2]!.after, 2);

    sock2.emitMessage({
      generation: 2,
      ting: "t-12345",
      changes: [
        {
          view: id2,
          append: [
            { id: "m3", seq: 3, ting: "t-12345", tldr: "3" },
            { id: "m4", seq: 4, ting: "t-12345", tldr: "4" },
          ],
          through: 4,
          more: false,
        },
      ],
    });

    assert.equal(v.status, "live");
    assert.equal(v.through, 4);
    assert.deepEqual(
      v.rows.map((r) => r.seq),
      [1, 2, 3, 4],
    );
    stop();
  });

  it("does not blame a surviving sibling when a malformed sibling unsubscribes before rejection arrives", async () => {
    const h = makeHarness({ closeDelayMs: 0 });
    const good = h.manager.live({ type: "tings", limit: 10 });
    const bad = h.manager.live({ type: "tings", limit: 0 });
    const stopGood = good.subscribe(() => {});
    const stopBad = bad.subscribe(() => {});

    const sock = await h.acceptNextSocket();
    assert.equal(sock.sent.length, 1);

    // Bad view unsubscribes BEFORE the server's rejection arrives.
    stopBad();
    assert.equal(bad.status, "closed");

    // Server rejects the original 2-view replace with invalid_input.
    sock.emitMessage({ error: "invalid_input", message: "Limit must be 1-500" });
    await h.clock.flushMicrotasks();

    // Surviving good view MUST NOT be blamed; it must be re-sent individually and become live!
    assert.equal(good.status, "connecting");
    assert.equal(good.error, null);
    const retryFrame = sock.sent[sock.sent.length - 1] as {
      generation: number;
      open: Record<string, { limit?: number }>;
    };
    const retryId = Object.keys(retryFrame.open)[0]!;
    assert.equal(retryFrame.open[retryId]!.limit, 10);

    sock.emitMessage({
      generation: retryFrame.generation,
      changes: [{ view: retryId, snapshot: [], more: false }],
    });
    assert.equal(good.status, "live");
    stopGood();
  });

  it("recovers from transient top-level errors without stalling or corrupting edit attribution, and does not misclassify user text containing 32 MiB", async () => {
    const h = makeHarness({ closeDelayMs: 0, reconnectBaseMs: 50 });
    const v1 = h.manager.live({ type: "messages", ting: "some-slug" });
    const stop1 = v1.subscribe(() => {});

    const sock1 = await h.acceptNextSocket();
    // Transient top-level error (e.g. DB lock during slug resolution) -> must reconnect, not stall.
    sock1.emitMessage({ error: "unavailable", message: "Try again" });
    assert.equal(v1.status, "reconnecting");
    assert.equal((v1.error as TingError | null)?.code, "unavailable");

    await h.clock.advance(100);
    const sock2 = await h.acceptNextSocket();
    const id2 = Object.keys((sock2.sent[0] as { replace: Record<string, unknown> }).replace)[0]!;
    sock2.emitMessage({
      generation: 2,
      ting: "t-12345",
      changes: [{ view: id2, snapshot: [], through: 0, more: false }],
    });
    assert.equal(v1.status, "live");

    // A validation error whose message mentions "32 MiB" from user input MUST NOT be treated as a fatal size limit.
    const bad = h.manager.live({
      type: "resources",
      ting: "t-12345",
      path: "/*",
      include: ["32 MiB" as unknown as "workflow"],
    });
    const good2 = h.manager.live({ type: "tings" });
    const stopBad = bad.subscribe(() => {});
    const stopGood2 = good2.subscribe(() => {});
    await h.clock.flushMicrotasks();

    sock2.emitMessage({
      error: "invalid_input",
      message: "unknown variant `32 MiB`, expected one of `fields`, `workflow`, `messages`",
    });
    await h.clock.flushMicrotasks();

    // Must split into individual opens rather than stalling waiting for a server close.
    const lastTwo = sock2.sent.slice(-2) as {
      generation: number;
      open: Record<string, { type: string }>;
    }[];
    assert.equal(lastTwo.length, 2);
    for (const frame of lastTwo) {
      const [id, q] = Object.entries(frame.open)[0]!;
      if (q.type === "tings") {
        sock2.emitMessage({
          generation: frame.generation,
          changes: [{ view: id, snapshot: [], more: false }],
        });
      } else {
        sock2.emitMessage({
          error: "invalid_input",
          message: "unknown variant `32 MiB`, expected one of `fields`, `workflow`, `messages`",
        });
      }
    }

    assert.equal(bad.status, "closed");
    assert.equal(bad.error?.code, "invalid_input");
    assert.equal(good2.status, "live");
    assert.equal(v1.status, "live");

    stop1();
    stopBad();
    stopGood2();
  });

  it("marks an already-live stream reconnecting during a split forward burst (more:true) until caught up", async () => {
    const h = makeHarness({ closeDelayMs: 0 });
    const res = h.manager.live({ type: "resource", ting: "t-12345", path: "/doc.md" });
    const msgs = h.manager.live({ type: "messages", ting: "t-12345" });

    const observed: { resStatus: string; msgStatus: string; msgMore: boolean; count: number }[] =
      [];
    const shared = () => {
      observed.push({
        resStatus: res.status,
        msgStatus: msgs.status,
        msgMore: msgs.more,
        count: msgs.rows.length,
      });
    };
    const stopRes = res.subscribe(shared);
    const stopMsgs = msgs.subscribe(shared);

    const sock = await h.acceptNextSocket();
    const entries = Object.entries(
      (sock.sent[0] as { replace: Record<string, { type: string }> }).replace,
    );
    const resId = entries.find(([, q]) => q.type === "resource")![0];
    const msgId = entries.find(([, q]) => q.type === "messages")![0];

    // Both views start live and empty (no older pages -> msgs.more === false).
    sock.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        { view: resId, snapshot: [{ id: "r1", path: "/doc.md", fields: { count: "0" } }], more: false },
        { view: msgId, snapshot: [], through: 0, more: false },
      ],
    });
    assert.equal(res.status, "live");
    assert.equal(msgs.status, "live");
    assert.equal(msgs.more, false);
    observed.length = 0;

    // Split forward burst: state shows 2 messages, stream delivers 1st with forward more: true.
    sock.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        {
          view: resId,
          upsert: [{ id: "r1", path: "/doc.md", fields: { count: "2" } }],
          remove: [],
          order: ["r1"],
          more: false,
        },
        {
          view: msgId,
          append: [{ id: "m1", seq: 1, ting: "t-12345", tldr: "1" }],
          through: 1,
          more: true,
        },
      ],
    });
    assert.deepEqual(observed, [
      { resStatus: "live", msgStatus: "reconnecting", msgMore: false, count: 1 },
    ]);

    // Second half arrives with more: false -> stream returns to live!
    sock.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        {
          view: msgId,
          append: [{ id: "m2", seq: 2, ting: "t-12345", tldr: "2" }],
          through: 2,
          more: false,
        },
      ],
    });
    assert.equal(msgs.status, "live");
    assert.equal(msgs.more, false);
    assert.equal(msgs.rows.length, 2);

    stopRes();
    stopMsgs();
  });

  it("never emits an oversized frame when a single query sits on the exact 128 KiB boundary", async () => {
    const h = makeHarness({ closeDelayMs: 0 });
    // Compute a search text whose `{generation:1,open:{v2:q}}` is EXACTLY 131072 bytes
    // (so `{generation:1,replace:{v2:q}}` would be 131075 bytes!).
    const baseQuery = { type: "search" as const, ting: "t-12345", text: "" };
    const overhead = new TextEncoder().encode(
      JSON.stringify({ generation: 1, open: { v2: baseQuery } }),
    ).length;
    const exactText = "a".repeat(MAX_INCOMING_FRAME_BYTES - overhead);

    const exact = h.manager.live({ type: "search", ting: "t-12345", text: exactText });
    const stopExact = exact.subscribe(() => {});

    const sock = await h.acceptNextSocket();
    assert.equal(sock.sent.length, 1);
    const bytes = new TextEncoder().encode(JSON.stringify(sock.sent[0])).length;
    assert.ok(bytes <= MAX_INCOMING_FRAME_BYTES, `Emitted frame exceeded 128 KiB: ${bytes}`);
    assert.ok("open" in (sock.sent[0] as object), "Must fall back from replace to open on empty socket");
    stopExact();

    // Now test a query that is 1 byte OVER 131072 even in `open` -> must fail view-locally without sending!
    const h2 = makeHarness({ closeDelayMs: 0 });
    const overText = "a".repeat(MAX_INCOMING_FRAME_BYTES - overhead + 1);
    const over = h2.manager.live({ type: "search", ting: "t-12345", text: overText });
    const stopOver = over.subscribe(() => {});
    const sock2 = h2.pendingConnects.length > 0 ? await h2.acceptNextSocket() : null;
    if (sock2 !== null) {
      assert.equal(sock2.sent.length, 0, "Must never send an oversized frame");
    }
    assert.equal(over.status, "closed");
    assert.equal(over.error?.status, 413);
    assert.equal(over.error?.code, "payload_too_large");
    stopOver();
  });

  it("handles duplicate callback subscriptions independently, independent loadOlder abort signals, connect timeout, and backoff-safe reentrant subscribe", async () => {
    let resolveHttp!: (res: QueryResult<QueryRow<TingQuery>>) => void;
    let httpSignal: AbortSignal | undefined;
    const h = makeHarness(
      { closeDelayMs: 0, reconnectBaseMs: 200, connectTimeoutMs: 500 },
      async (_q, opts) => {
        httpSignal = opts?.signal;
        return new Promise((r) => {
          resolveHttp = r;
        });
      },
    );

    // 1) Hanging connect times out after connectTimeoutMs and retries with backoff.
    const v = h.manager.live({ type: "messages", ting: "t-12345", limit: 2 });
    let hits = 0;
    const fn = () => {
      hits += 1;
    };
    const stop1 = v.subscribe(fn);
    const stop2 = v.subscribe(fn); // duplicate callback on same view

    assert.equal(h.pendingConnects.length, 1);
    await h.clock.advance(500);
    assert.equal(h.pendingConnects[0]!.signal?.aborted, true, "Hanging connect must be aborted");
    assert.equal(v.status, "reconnecting");
    h.pendingConnects.shift();

    await h.clock.advance(200);
    const sock = await h.acceptNextSocket();
    const id = Object.keys((sock.sent[0] as { replace: Record<string, unknown> }).replace)[0]!;
    hits = 0;
    sock.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        {
          view: id,
          snapshot: [
            { id: "m3", seq: 3, ting: "t-12345", tldr: "3" },
            { id: "m4", seq: 4, ting: "t-12345", tldr: "4" },
          ],
          through: 4,
          more: true,
        },
      ],
    });
    assert.equal(hits, 1, "Duplicate callback subscriptions still fire once per batch");

    // Unsubscribing stop1 must NOT close the view while stop2 is still active!
    stop1();
    assert.equal(v.status, "live");

    // 2) Independent AbortSignals on concurrent loadOlder calls.
    const ac1 = new AbortController();
    const p1 = v.loadOlder({ signal: ac1.signal });
    const p2 = v.loadOlder();
    ac1.abort();
    await assert.rejects(() => p1, (e: unknown) => e instanceof TingError && e.code === "aborted");
    assert.equal(httpSignal?.aborted, false, "Underlying HTTP query must continue for remaining waiter");

    resolveHttp({
      items: [{ id: "m1", seq: 1, ting: "t-12345", tldr: "1" }] as QueryRow<TingQuery>[],
      more: false,
      through: 4,
    });
    await p2;
    assert.deepEqual(
      v.rows.map((r) => r.seq),
      [1, 3, 4],
    );

    // 3) Reentrant subscribe during disconnect callback must respect scheduled backoff (no immediate connect).
    const reentrantStops: (() => void)[] = [];
    const stopGuard = v.subscribe(() => {
      if (v.status === "reconnecting" && reentrantStops.length === 0) {
        const extra = h.manager.live({ type: "tings" });
        reentrantStops.push(extra.subscribe(() => {}));
      }
    });
    sock.emitClose(1006, "drop");
    assert.equal(
      h.pendingConnects.length,
      0,
      "Reentrant subscribe during disconnect notification must not bypass backoff",
    );

    stopGuard();
    for (const s of reentrantStops) s();
    stop2();
  });

  it("reconnects valid views when the socket drops during malformed-edit fallback retries", async () => {
    const h = makeHarness({ closeDelayMs: 0, reconnectBaseMs: 50 });
    const good = h.manager.live({ type: "tings" });
    const bad = h.manager.live({ type: "tings", limit: 0 });
    const stopGood = good.subscribe(() => {});
    const stopBad = bad.subscribe(() => {});

    const sock1 = await h.acceptNextSocket();
    assert.equal(sock1.sent.length, 1);

    // Server rejects initial 2-view replace; client sends 2 individual opens.
    sock1.emitMessage({ error: "invalid_input", message: "Limit must be 1-500" });
    assert.equal(sock1.sent.length, 3);

    // Socket drops BEFORE either individual retry receives a batch (e.g. daemon restart).
    sock1.emitClose(1006, "daemon restarted during fallback");

    // Neither view may be closed terminally with the stale invalid_input error!
    assert.equal(good.status, "reconnecting");
    assert.equal(bad.status, "reconnecting");
    assert.equal(good.error?.code, "network");

    // Advance backoff -> reconnect socket opens and isolates the malformed view cleanly.
    await h.clock.advance(100);
    const sock2 = await h.acceptNextSocket();
    assert.equal(sock2.sent.length, 1);
    sock2.emitMessage({ error: "invalid_input", message: "Limit must be 1-500" });
    assert.equal(sock2.sent.length, 3);

    const retries = sock2.sent.slice(1) as {
      generation: number;
      open: Record<string, { limit?: number }>;
    }[];
    for (const frame of retries) {
      const [id, q] = Object.entries(frame.open)[0]!;
      if (q.limit === 0) {
        sock2.emitMessage({ error: "invalid_input", message: "Limit must be 1-500" });
      } else {
        sock2.emitMessage({
          generation: frame.generation,
          changes: [{ view: id, snapshot: [], more: false }],
        });
      }
    }

    assert.equal(good.status, "live");
    assert.equal(good.error, null);
    assert.equal(bad.status, "closed");
    assert.equal(bad.error?.code, "invalid_input");

    stopGood();
    stopBad();
  });

  it("starts a fresh loadOlder immediately after aborting the previous caller and ignores late resolution of the superseded task", async () => {
    const calls: {
      signal?: AbortSignal;
      resolve: (res: QueryResult<QueryRow<TingQuery>>) => void;
    }[] = [];

    const h = makeHarness({ closeDelayMs: 0 }, async (_q, opts) => {
      return new Promise((resolve) => {
        calls.push({ signal: opts?.signal, resolve });
      });
    });

    const v = h.manager.live({ type: "messages", ting: "t-12345", after: 10 });
    let notifications = 0;
    const stop = v.subscribe(() => {
      notifications += 1;
    });

    const ac = new AbortController();
    const p1 = v.loadOlder({ signal: ac.signal });
    assert.equal(calls.length, 1);

    // Abort first caller and catch its rejection.
    ac.abort();
    await assert.rejects(() => p1, (e: unknown) => e instanceof TingError && e.code === "aborted");
    assert.equal(calls[0]!.signal?.aborted, true);

    // Immediately retry with no signal -> must issue a SECOND HTTP call, NOT inherit old abort!
    const p2 = v.loadOlder();
    assert.equal(calls.length, 2, "Fresh loadOlder must start a new HTTP request");
    assert.equal(calls[1]!.signal?.aborted, false);

    // Resolve the second (active) call first.
    notifications = 0;
    calls[1]!.resolve({
      items: [
        { id: "m9", seq: 9, ting: "t-12345", tldr: "9" },
        { id: "m10", seq: 10, ting: "t-12345", tldr: "10" },
      ] as QueryRow<TingQuery>[],
      more: true,
      through: 10,
    });
    await p2;
    assert.deepEqual(
      v.rows.map((r) => r.seq),
      [9, 10],
    );
    assert.equal(v.more, true);
    assert.equal(notifications, 1);

    // Now the superseded first transport resolves late (ignoring abort) with stale data and more: false.
    calls[0]!.resolve({
      items: [{ id: "m1", seq: 1, ting: "t-12345", tldr: "stale" }] as QueryRow<TingQuery>[],
      more: false,
      through: 10,
    });
    await h.clock.flushMicrotasks();

    // Must NOT corrupt rows, more, or fire extra notifications!
    assert.deepEqual(
      v.rows.map((r) => r.seq),
      [9, 10],
    );
    assert.equal(v.more, true);
    assert.equal(notifications, 1);

    stop();
  });

  it("preserves reconnecting status across an interrupted initial after-replay until caught up", async () => {
    const h = makeHarness({ closeDelayMs: 0, reconnectBaseMs: 50 });
    const v = h.manager.live({ type: "messages", ting: "t-12345", after: 0 });
    const stop = v.subscribe(() => {});

    const sock1 = await h.acceptNextSocket();
    const id1 = Object.keys((sock1.sent[0] as { replace: Record<string, unknown> }).replace)[0]!;

    // First half of initial after-replay arrives with more: true -> stays connecting.
    sock1.emitMessage({
      generation: 1,
      ting: "t-12345",
      changes: [
        {
          view: id1,
          append: [{ id: "m1", seq: 1, ting: "t-12345", tldr: "1" }],
          through: 1,
          more: true,
        },
      ],
    });
    assert.equal(v.status, "connecting");
    assert.equal(v.error, null);

    // Socket drops before initial replay ever reached more: false.
    sock1.emitClose(1006, "dropped mid initial replay");
    assert.equal(v.status, "reconnecting");
    assert.equal((v.error as TingError | null)?.code, "network");

    // Reconnect resumes from after: 1; intermediate append with more: true must STAY reconnecting!
    await h.clock.advance(100);
    const sock2 = await h.acceptNextSocket();
    const rep2 = (sock2.sent[0] as { replace: Record<string, Record<string, unknown>> }).replace;
    const id2 = Object.keys(rep2)[0]!;
    assert.equal(rep2[id2]!.after, 1);

    sock2.emitMessage({
      generation: 2,
      ting: "t-12345",
      changes: [
        {
          view: id2,
          append: [{ id: "m2", seq: 2, ting: "t-12345", tldr: "2" }],
          through: 2,
          more: true,
        },
      ],
    });
    assert.equal(v.status, "reconnecting", "Must preserve reconnecting instead of reverting to connecting");
    assert.equal((v.error as TingError | null)?.code, "network");

    // Final append with more: false -> becomes live and clears error.
    sock2.emitMessage({
      generation: 2,
      ting: "t-12345",
      changes: [
        {
          view: id2,
          append: [{ id: "m3", seq: 3, ting: "t-12345", tldr: "3" }],
          through: 3,
          more: false,
        },
      ],
    });
    assert.equal(v.status, "live");
    assert.equal(v.error, null);
    assert.deepEqual(
      v.rows.map((r) => r.seq),
      [1, 2, 3],
    );

    stop();
  });
});

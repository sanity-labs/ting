import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { resolve } from "node:path";
import { after, before, describe, it } from "node:test";
import { TingError, createClient, type TingClient } from "ting-core";
import { generateKeys, signedTransport } from "ting-core/node";
import { startDaemon, type TestDaemon } from "./harness.js";

describe("ting-core t.files against real tingd", () => {
  let daemon: TestDaemon;
  let token: string;
  let alice: TingClient;
  let tingId: string;

  before(async () => {
    daemon = await startDaemon("ting-core-files-");
    token = await daemon.issueToken("files-suite");
    const keys = generateKeys();
    alice = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:files-alice",
        keys,
      }),
      retryDelayMs: 10,
    });
    await alice.me.update({ name: "Files Alice" });
    const created = await alice.tings.create({ title: "Files Test" });
    tingId = created.id;
    await alice.in(tingId).join();
  });

  after(async () => {
    await daemon.stop();
  });

  it("supports put, get, 304 Not Modified, ifMatch, createOnly, binary content, and delete with signed proofs", async () => {
    const t = alice.in(tingId);

    // 1) createOnly succeeds when path is absent, and returns ETag + blake3.
    const put1 = await t.files.put("/docs/hello world.txt", "hello world\n", { createOnly: true });
    assert.equal(put1.path, "/docs/hello world.txt");
    assert.ok(put1.blake3.length === 64);
    assert.equal(put1.etag, `"${put1.blake3}"`);
    assert.ok(typeof put1.commit === "string");
    assert.ok(typeof put1.version === "number");

    // 2) createOnly on an existing path fails with 412 precondition_failed + failed details.
    await assert.rejects(
      () => t.files.put("/docs/hello world.txt", "conflict", { createOnly: true }),
      (err: unknown) => {
        assert.ok(err instanceof TingError);
        assert.equal(err.status, 412);
        assert.equal(err.code, "precondition_failed");
        assert.ok(Array.isArray(err.failed) && err.failed.length === 1);
        assert.equal(err.failed[0]?.path, "/docs/hello world.txt");
        assert.equal(err.failed[0]?.expected, null);
        assert.equal(err.failed[0]?.actual, put1.blake3);
        assert.equal(err.failed[0]?.revision, put1.revision);
        return true;
      },
    );

    // 3) get returns bytes, text(), etag, blake3, and safe content-type.
    const got1 = await t.files.get("/docs/hello world.txt");
    assert.equal(got1.notModified, false);
    assert.equal(got1.text(), "hello world\n");
    assert.equal(got1.blake3, put1.blake3);
    assert.equal(got1.etag, `"${put1.blake3}"`);
    assert.equal(got1.contentType, "text/plain; charset=utf-8");

    // 4) get with matching ifNoneMatch returns 304 Not Modified.
    const got304 = await t.files.get("/docs/hello world.txt", { ifNoneMatch: put1.blake3 });
    assert.equal(got304.notModified, true);
    assert.equal(got304.bytes, null);
    assert.equal(got304.blake3, put1.blake3);

    // 5) put with wrong ifMatch returns 412 with expected/actual.
    const wrongHash = "0".repeat(64);
    await assert.rejects(
      () => t.files.put("/docs/hello world.txt", "v2\n", { ifMatch: wrongHash }),
      (err: unknown) => {
        assert.ok(err instanceof TingError);
        assert.equal(err.status, 412);
        assert.equal(err.code, "precondition_failed");
        assert.equal(err.failed?.[0]?.expected, wrongHash);
        assert.equal(err.failed?.[0]?.actual, put1.blake3);
        return true;
      },
    );

    // 6) put with matching ifMatch succeeds and preserves resource ID.
    const put2 = await t.files.put("/docs/hello world.txt", "v2\n", { ifMatch: put1.blake3 });
    assert.equal(put2.id, put1.id);
    assert.notEqual(put2.blake3, put1.blake3);

    // 7) No-op put commits nothing (omits commit/version) and keeps revision + ETag.
    const noop = await t.files.put("/docs/hello world.txt", "v2\n", { ifMatch: put2.blake3 });
    assert.equal(noop.revision, put2.revision);
    assert.equal(noop.commit, undefined);
    assert.equal(noop.version, undefined);
    assert.equal(noop.etag, `"${put2.blake3}"`);

    // 8) Binary content (NUL bytes + invalid UTF-8) round-trips byte-for-byte with application/octet-stream.
    const bin = new Uint8Array([0x00, 0x01, 0xff, 0xfe, 0x80, 0x42, 0x00, 0x99]);
    const putBin = await t.files.put("/assets/data.bin", bin, { createOnly: true });
    const gotBin = await t.files.get("/assets/data.bin");
    assert.equal(gotBin.notModified, false);
    assert.deepEqual(gotBin.bytes, bin);
    assert.equal(gotBin.contentType, "application/octet-stream");
    assert.equal(gotBin.blake3, putBin.blake3);

    // 9) delete with wrong ifMatch returns 412; matching ifMatch deletes cleanly.
    await assert.rejects(
      () => t.files.delete("/assets/data.bin", { ifMatch: wrongHash }),
      (err: unknown) => err instanceof TingError && err.status === 412 && err.code === "precondition_failed",
    );
    const delBin = await t.files.delete("/assets/data.bin", { ifMatch: putBin.blake3 });
    assert.equal(delBin.path, "/assets/data.bin");
    assert.equal(delBin.blake3, null);
    assert.ok(typeof delBin.commit === "string");

    // 10) Deleting missing path with ifMatch returns 412; unconditionally returns 404.
    await assert.rejects(
      () => t.files.delete("/assets/data.bin", { ifMatch: putBin.blake3 }),
      (err: unknown) => err instanceof TingError && err.status === 412 && err.failed?.[0]?.actual === null,
    );
    await assert.rejects(
      () => t.files.delete("/assets/data.bin"),
      (err: unknown) => err instanceof TingError && err.status === 404,
    );
  });

  it("supports atomic batch commits via t.files.commit with put, delete, check, and 412 rollback", async () => {
    const t = alice.in(tingId);

    const a = await t.files.put("/batch/a.json", '{"v":1}\n', { createOnly: true });
    const c = await t.files.put("/batch/c.json", '{"v":1}\n', { createOnly: true });

    // Failing check rolls back the entire batch and reports all failed paths.
    const badHash = "f".repeat(64);
    await assert.rejects(
      () =>
        t.files.commit({
          message: "Should fail",
          changes: [
            { op: "put", path: "/batch/b.json", content: '{"v":1}\n', ifMatch: null },
            { op: "check", path: "/batch/a.json", ifMatch: badHash },
          ],
        }),
      (err: unknown) => {
        assert.ok(err instanceof TingError);
        assert.equal(err.status, 412);
        assert.equal(err.code, "precondition_failed");
        assert.equal(err.failed?.length, 1);
        assert.equal(err.failed?.[0]?.path, "/batch/a.json");
        assert.equal(err.failed?.[0]?.expected, badHash);
        assert.equal(err.failed?.[0]?.actual, a.blake3);
        return true;
      },
    );

    // /batch/b.json was NOT created.
    await assert.rejects(
      () => t.files.get("/batch/b.json"),
      (err: unknown) => err instanceof TingError && err.status === 404,
    );

    // Valid atomic batch: update a, create b, delete c.
    const res = await t.files.commit({
      message: "Atomic batch",
      changes: [
        { op: "put", path: "/batch/a.json", content: '{"v":2}\n', ifMatch: a.blake3 },
        { op: "put", path: "/batch/b.json", content: '{"v":1}\n', ifMatch: null },
        { op: "delete", path: "/batch/c.json", ifMatch: c.blake3 },
      ],
    });
    assert.ok(typeof res.commit === "string");
    assert.ok(typeof res.version === "number");
    assert.equal(res.files.length, 3);

    const aEntry = res.files.find((f) => f.path === "/batch/a.json");
    assert.ok(aEntry?.blake3);

    // Successful batch `check` passes precondition and is omitted from `res.files`.
    const resWithCheck = await t.files.commit({
      message: "Batch with passing check",
      changes: [
        { op: "check", path: "/batch/a.json", ifMatch: aEntry.blake3 },
        { op: "put", path: "/batch/d.json", content: '{"v":1}\n', ifMatch: null },
      ],
    });
    assert.ok(typeof resWithCheck.commit === "string");
    assert.deepEqual(
      resWithCheck.files.map((f) => f.path),
      ["/batch/d.json"],
    );

    const gotB = await t.files.get("/batch/b.json");
    assert.equal(gotB.notModified, false);
    assert.equal(gotB.text(), '{"v":1}\n');
  });

  it("retries lost responses on files.put and files.commit with one commit each", async () => {
    let dropNextPut = false;
    let dropNextCommit = false;
    let putAttempts = 0;
    let commitAttempts = 0;

    const flaky = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:files-lost-resp",
        keys: generateKeys(),
        fetch: async (input, init) => {
          const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
          const res = await globalThis.fetch(input, init);
          if (init?.method === "PUT" && url.includes("/files/lost/put.txt")) {
            putAttempts += 1;
            if (dropNextPut) {
              dropNextPut = false;
              throw new TypeError("Simulated lost response after PUT commit");
            }
          }
          if (init?.method === "POST" && url.endsWith("/files")) {
            commitAttempts += 1;
            if (dropNextCommit) {
              dropNextCommit = false;
              throw new TypeError("Simulated lost response after POST /files commit");
            }
          }
          return res;
        },
      }),
      retries: 2,
      retryDelayMs: 5,
    });
    await flaky.me.update({ name: "Files Lost Resp" });
    const t = flaky.in(tingId);
    await t.join();

    const histBeforePut = await t.history.current();
    dropNextPut = true;
    const putRes = await t.files.put("/lost/put.txt", "once\n", { createOnly: true });
    assert.equal(putAttempts, 2);
    assert.ok(typeof putRes.commit === "string");
    const histAfterPut = await t.history.current();
    assert.equal(histAfterPut.current - histBeforePut.current, 1, "files.put retry must produce ONE commit");

    dropNextCommit = true;
    const commitRes = await t.files.commit({
      message: "Lost response batch",
      changes: [{ op: "put", path: "/lost/batch.txt", content: "once\n", ifMatch: null }],
    });
    assert.equal(commitAttempts, 2);
    assert.ok(typeof commitRes.commit === "string");
    const histAfterCommit = await t.history.current();
    assert.equal(
      histAfterCommit.current - histAfterPut.current,
      1,
      "files.commit retry must produce ONE commit",
    );
  });

  it("client.close() closes views/socket, releases held leases, is idempotent, and rejects later calls", async () => {
    const ephemeral = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:files-close",
        keys: generateKeys(),
      }),
      retries: 0,
    });
    await ephemeral.me.update({ name: "Close Test" });
    await ephemeral.in(tingId).join();

    const lease = await ephemeral.connection.hold({ renewIntervalMs: 5000 });
    assert.equal(lease.active, true);

    const view = ephemeral.live({ type: "resources", ting: tingId, path: "/**" });
    const stop = view.subscribe(() => {});
    const deadline = Date.now() + 3000;
    while (view.status !== "live" && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 20));
    }
    assert.equal(view.status, "live");

    await ephemeral.close();
    // Safe to call twice.
    await ephemeral.close();

    assert.equal(view.status, "closed");
    assert.equal(view.error?.code, "closed");
    assert.equal(lease.active, false);
    stop();

    // Plain requests reject with code "closed".
    await assert.rejects(
      () => ephemeral.me.get(),
      (err: unknown) => err instanceof TingError && err.status === 409 && err.code === "closed",
    );

    // Later live subscriptions fail clearly with code "closed".
    const laterView = ephemeral.live({ type: "messages", ting: tingId });
    let notified = false;
    const stopLater = laterView.subscribe(() => {
      notified = true;
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(notified, true);
    assert.equal(laterView.status, "closed");
    assert.equal(laterView.error?.code, "closed");
    assert.equal(laterView.more, false);
    stopLater();
  });

  it("nested client.close() from a subscriber shares one promise and waits for lease DELETE", async () => {
    const base = signedTransport({
      url: daemon.url,
      token,
      identity: "test:files-close-nested",
      keys: generateKeys(),
    });
    let releaseDeleteGate!: () => void;
    const deleteGate = new Promise<void>((resolve) => {
      releaseDeleteGate = resolve;
    });
    let deleteStarted!: () => void;
    const deleteStartedPromise = new Promise<void>((resolve) => {
      deleteStarted = resolve;
    });
    let deleteCompleted = false;

    const ephemeral = createClient({
      transport: {
        live: () => base.live(),
        async request(req) {
          if (req.method === "DELETE" && req.path === "/connection") {
            deleteStarted();
            await deleteGate;
            const res = await base.request(req);
            deleteCompleted = true;
            return res;
          }
          return base.request(req);
        },
      },
      retries: 0,
    });

    await ephemeral.me.update({ name: "Nested Close" });
    await ephemeral.in(tingId).join();
    const lease = await ephemeral.connection.hold({ renewIntervalMs: 5000 });

    let nestedPromise: Promise<void> | undefined;
    const view = ephemeral.live({ type: "resources", ting: tingId, path: "/**" });
    const stop = view.subscribe(() => {
      if (view.status === "closed" && nestedPromise === undefined) {
        nestedPromise = ephemeral.close();
      }
    });
    const deadline = Date.now() + 3000;
    while (view.status !== "live" && Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 20));
    }
    assert.equal(view.status, "live");

    let outerResolved = false;
    const outerPromise = ephemeral.close().then(() => {
      outerResolved = true;
    });

    await deleteStartedPromise;
    assert.ok(nestedPromise !== undefined, "subscriber should have called nested close()");
    assert.equal(outerResolved, false, "outer close() must not resolve before lease DELETE finishes");
    assert.equal(deleteCompleted, false);

    releaseDeleteGate();
    await Promise.all([outerPromise, nestedPromise]);
    assert.equal(deleteCompleted, true);
    assert.equal(outerResolved, true);
    assert.equal(lease.active, false);
    stop();
  });

  it("closing during connection.hold() rejects hold() with closed and releases the lease", async () => {
    const keys = generateKeys();
    const identity = "test:files-close-during-hold";
    const base = signedTransport({ url: daemon.url, token, identity, keys });

    let serverGranted!: () => void;
    const serverGrantedPromise = new Promise<void>((resolve) => {
      serverGranted = resolve;
    });
    let releaseConnectResponse!: () => void;
    const connectResponseGate = new Promise<void>((resolve) => {
      releaseConnectResponse = resolve;
    });

    const client1 = createClient({
      transport: {
        live: () => base.live(),
        async request(req) {
          if (req.method === "POST" && req.path === "/connect") {
            const res = await base.request(req);
            serverGranted();
            await connectResponseGate;
            return res;
          }
          return base.request(req);
        },
      },
      retries: 0,
    });

    await client1.me.update({ name: "Hold Close Race" });
    await client1.in(tingId).join();

    let onLostCalled = false;
    const holdPromise = client1.connection.hold({
      renewIntervalMs: 100,
      onLost: () => {
        onLostCalled = true;
      },
    });
    // Attach rejection handler immediately so it never triggers an unhandled rejection.
    const holdResult = holdPromise.then(
      () => ({ ok: true as const }),
      (err: unknown) => ({ ok: false as const, err }),
    );

    await serverGrantedPromise;
    const closePromise = client1.close();
    releaseConnectResponse();

    const [outcome] = await Promise.all([holdResult, closePromise]);
    assert.equal(outcome.ok, false, "hold() must reject when closed in flight");
    assert.ok(outcome.err instanceof TingError && outcome.err.code === "closed");
    assert.equal(onLostCalled, false);

    // A fresh client with the same identity must be able to hold immediately (no 409 Already connected).
    const client2 = createClient({
      transport: signedTransport({ url: daemon.url, token, identity, keys }),
      retries: 0,
    });
    const lease2 = await client2.connection.hold({ renewIntervalMs: 5000 });
    assert.equal(lease2.active, true);
    await client2.close();
  });

  it("client.close() cancels in-flight requests and preserves idempotencyKey on interrupted writes", async () => {
    const ephemeral = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:files-close-inflight",
        keys: generateKeys(),
      }),
      retries: 0,
    });
    await ephemeral.me.update({ name: "Inflight Close" });
    await ephemeral.in(tingId).join();

    const startedAt = Date.now();
    const pollPromise = ephemeral.feed.poll({ wait: 3 });
    await new Promise((r) => setTimeout(r, 40));

    await ephemeral.close();
    await assert.rejects(
      () => pollPromise,
      (err: unknown) => err instanceof TingError && err.code === "closed",
    );
    const elapsedMs = Date.now() - startedAt;
    assert.ok(
      elapsedMs < 1500,
      `Expected long poll to cancel quickly on close(), took ${elapsedMs}ms`,
    );

    // Also verify an in-flight receipt-backed write receives the abort signal and keeps idempotencyKey.
    let observedSignal: AbortSignal | undefined;
    let writeInFlight!: () => void;
    const writeInFlightPromise = new Promise<void>((resolve) => {
      writeInFlight = resolve;
    });
    const synthetic = createClient({
      transport: {
        live: () => Promise.reject(new Error("unused")),
        request(req) {
          observedSignal = req.signal;
          writeInFlight();
          return new Promise((_resolve, reject) => {
            req.signal?.addEventListener("abort", () => {
              reject(req.signal?.reason ?? new Error("aborted"));
            });
          });
        },
      },
      retries: 0,
    });

    const writePromise = synthetic.in(tingId).messages.send(
      { to: ["/"], tldr: "interrupted" },
      { idempotencyKey: "close-interrupt-key-1" },
    );
    await writeInFlightPromise;
    await synthetic.close();

    assert.equal(observedSignal?.aborted, true);
    await assert.rejects(
      () => writePromise,
      (err: unknown) =>
        err instanceof TingError &&
        err.code === "closed" &&
        err.idempotencyKey === "close-interrupt-key-1",
    );
  });

  it("tings.get/update/archive and messages.get reject asynchronously on '.' or '..' IDs", async () => {
    for (const bad of [".", ".."]) {
      await assert.rejects(
        () => alice.tings.get(bad),
        (err: unknown) => err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
      await assert.rejects(
        () => alice.tings.update(bad, { title: "x" }),
        (err: unknown) => err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
      await assert.rejects(
        () => alice.tings.archive(bad),
        (err: unknown) => err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
      await assert.rejects(
        () => alice.in(tingId).messages.get(bad),
        (err: unknown) => err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
    }
  });

  it("rejects '.' and '..' path segments before sending any request", async () => {
    let fetchCalls = 0;
    const guarded = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "test:files-guard",
        keys: generateKeys(),
        fetch: async (...args) => {
          fetchCalls += 1;
          return globalThis.fetch(...args);
        },
      }),
      retries: 0,
    });
    const t = guarded.in(tingId);

    const badPaths = [
      "../../other-ting/files/victim.txt",
      "/x/../../../other-ting/files/planted.txt",
      "/../../other-ting/files/victim.txt",
      "/docs/./note.txt",
      "..",
      ".",
    ];

    for (const p of badPaths) {
      await assert.rejects(
        () => t.files.get(p),
        (err: unknown) =>
          err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
      await assert.rejects(
        () => t.files.put(p, "nope"),
        (err: unknown) =>
          err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
      await assert.rejects(
        () => t.files.delete(p),
        (err: unknown) =>
          err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
    }

    assert.throws(
      () => guarded.in(".."),
      (err: unknown) =>
        err instanceof TingError && err.status === 422 && err.code === "invalid_input",
    );
    assert.throws(
      () => guarded.in("."),
      (err: unknown) =>
        err instanceof TingError && err.status === 422 && err.code === "invalid_input",
    );
    assert.equal(fetchCalls, 0, "Traversal paths must be rejected before calling fetch");
  });

  it("runs examples/follow-ting.mjs twice against real tingd while editing the ting", async () => {
    const examplePath = resolve("examples/follow-ting.mjs");
    const t = alice.in(tingId);

    const runOnce = async (runIndex: number) => {
      const child = spawn(process.execPath, [examplePath], {
        env: {
          ...process.env,
          TING_URL: daemon.url,
          TING_TOKEN: token,
          TING_ID: tingId,
        },
        stdio: ["ignore", "pipe", "pipe"],
      });

      let stdout = "";
      let stderr = "";
      child.stdout.on("data", (chunk: Buffer) => {
        stdout += chunk.toString("utf8");
      });
      child.stderr.on("data", (chunk: Buffer) => {
        stderr += chunk.toString("utf8");
      });

      const waitForOutput = async (needle: string, timeoutMs = 5000) => {
        const deadline = Date.now() + timeoutMs;
        while (!stdout.includes(needle) && Date.now() < deadline) {
          if (child.exitCode !== null) {
            throw new Error(
              `follow-ting.mjs exited early (${child.exitCode}) waiting for "${needle}". stdout:\n${stdout}\nstderr:\n${stderr}`,
            );
          }
          await new Promise((r) => setTimeout(r, 25));
        }
        assert.ok(
          stdout.includes(needle),
          `Expected stdout to include "${needle}". stdout:\n${stdout}\nstderr:\n${stderr}`,
        );
      };

      try {
        await waitForOutput("[resources:live]");
        const path = `/example/run-${runIndex}.txt`;
        await t.files.put(path, `hello ${runIndex}\n`, { createOnly: true });
        await t.messages.send({ to: [path], tldr: `example msg ${runIndex}` });

        await waitForOutput(path);
        await waitForOutput(`example msg ${runIndex}`);
        assert.ok(stdout.includes("[event #"), `Expected event line in stdout:\n${stdout}`);
        assert.ok(!stdout.includes("undefined"), `Output must not contain undefined:\n${stdout}`);
        assert.equal(stderr, "", `Expected empty stderr, got:\n${stderr}`);
      } finally {
        child.kill("SIGINT");
        await new Promise<void>((resolveExit) => {
          if (child.exitCode !== null) return resolveExit();
          child.once("exit", () => resolveExit());
        });
      }
    };

    await runOnce(1);
    await runOnce(2);
  });
});

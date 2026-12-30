import assert from "node:assert/strict";
import { after, before, describe, it } from "node:test";
import { createClient, TingError, type TingClient } from "ting-core";
import { generateKeys, signedTransport } from "ting-core/node";
import { startDaemon, type TestDaemon } from "./harness.js";

function extractNonce(sigInput: string | null): string {
  assert.ok(sigInput, "Expected Signature-Input header");
  const match = /nonce="([0-9a-f]+)"/.exec(sigInput);
  assert.ok(match?.[1], `Expected nonce in Signature-Input: ${sigInput}`);
  return match[1];
}

describe("ting-core errors, aborts, idempotency, and retries", () => {
  let daemon: TestDaemon;
  let token: string;
  let keys: Uint8Array;
  let client: TingClient;
  let peer: TingClient;
  let tingId: string;

  before(async () => {
    daemon = await startDaemon("ting-core-retries-");
    token = await daemon.issueToken("retries-suite");
    keys = generateKeys();

    client = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
      }),
      retries: 3,
      retryDelayMs: 10,
    });
    peer = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:bob",
        keys: generateKeys(),
      }),
    });

    await client.me.update({ name: "Retry Alice" });
    await peer.me.update({ name: "Retry Bob" });
    const created = await client.tings.create({ title: "Retry Ting" });
    tingId = created.id;
    await client.in(tingId).join();
    await peer.in(tingId).join();
    await client.in(tingId).exec("printf 'initial\\n' > /doc.md");
  });

  after(async () => {
    await daemon.stop();
  });

  it("maps 401, 403 identity_proof, and 404 errors to TingError", async () => {
    const badToken = createClient({
      transport: signedTransport({
        url: daemon.url,
        token: "not-a-valid-token",
        identity: "retry:alice",
        keys,
      }),
    });
    await assert.rejects(
      () => badToken.me.get(),
      (err: unknown) => err instanceof TingError && err.status === 401 && err.code === "unauthorized",
    );

    const wrongKeys = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys: generateKeys(), // different keypair for existing bound identity
      }),
    });
    await assert.rejects(
      () => wrongKeys.me.get(),
      (err: unknown) =>
        err instanceof TingError && err.status === 403 && err.code === "identity_proof",
    );

    await assert.rejects(
      () => client.tings.get("t-zzzzz"),
      (err: unknown) => err instanceof TingError && err.status === 404 && err.code === "not_found",
    );
  });

  it("maps real edit_conflict (409) with conflicts array", async () => {
    // Two concurrent writers read /doc.md from the same snapshot and write /doc.md;
    // whichever commits second must receive a real 409 edit_conflict with conflicts[].
    const spin = [
      "cat /doc.md > /dev/null",
      "monty -c 'x = 0\nfor i in range(80000):\n  x += i'",
      "printf 'alice edit\\n' > /doc.md",
    ].join("\n");
    const peerSpin = [
      "cat /doc.md > /dev/null",
      "monty -c 'x = 0\nfor i in range(20000):\n  x += i'",
      "printf 'bob concurrent edit\\n' > /doc.md",
    ].join("\n");

    const results = await Promise.allSettled([
      client.in(tingId).exec(spin),
      peer.in(tingId).exec(peerSpin),
    ]);

    const rejected = results.find(
      (r): r is PromiseRejectedResult => r.status === "rejected",
    );
    assert.ok(rejected, "Expected one of the concurrent writes to fail with edit_conflict");
    const caught = rejected.reason;
    assert.ok(caught instanceof TingError, `Expected TingError, got ${String(caught)}`);
    assert.equal(caught.status, 409);
    assert.equal(caught.code, "edit_conflict");
    assert.ok(Array.isArray(caught.conflicts) && caught.conflicts.length >= 1);
    assert.equal(caught.conflicts[0]?.path, "/doc.md");
    assert.equal(typeof caught.conflicts[0]?.revision, "number");
  });

  it("maps structure rejection (422) with findings, committed=false, stdout, and stderr", async () => {
    const t = client.in(tingId);
    const strictRoot = [
      "$purpose: Strict root",
      "doc.md: {$format: markdown, $addressable: true}",
    ].join("\n");

    await t.exec({
      script: [
        "mkdir -p /.config/structure",
        `cat <<'EOF' > /.config/structure/root.yaml\n${strictRoot}\nEOF`,
      ].join("\n"),
    });

    let caught: unknown;
    try {
      await t.exec("echo 'hello stdout'; echo 'hello stderr' >&2; printf 'nope' > /forbidden.txt");
    } catch (err) {
      caught = err;
    }
    assert.ok(caught instanceof TingError);
    assert.equal(caught.status, 422);
    assert.equal(caught.code, "structure");
    assert.equal(caught.committed, false);
    assert.equal(caught.stdout, "hello stdout\n");
    assert.equal(caught.stderr, "hello stderr\n");
    assert.ok(Array.isArray(caught.findings) && caught.findings.length >= 1);
    assert.equal(caught.findings[0]?.path, "/forbidden.txt");
    assert.equal(caught.findings[0]?.severity, "error");
  });

  it("supports AbortSignal before request and mid-flight", async () => {
    const alreadyAborted = new AbortController();
    alreadyAborted.abort(new Error("cancelled early"));

    await assert.rejects(
      () => client.me.get({}, { signal: alreadyAborted.signal }),
      (err: unknown) =>
        err instanceof TingError &&
        err.code === "aborted" &&
        err.message.includes("cancelled early"),
    );

    await assert.rejects(
      () => client.feed.get(1, {}, { signal: alreadyAborted.signal }),
      (err: unknown) => err instanceof TingError && err.code === "aborted",
    );

    await assert.rejects(
      () => client.in(tingId).history.versions("/doc.md", {}, { signal: alreadyAborted.signal }),
      (err: unknown) => err instanceof TingError && err.code === "aborted",
    );

    const midFlight = new AbortController();
    const timer = setTimeout(() => midFlight.abort("stop long poll"), 80);
    try {
      await assert.rejects(
        () => client.feed.poll({ wait: 5 }, { signal: midFlight.signal }),
        (err: unknown) => err instanceof TingError && err.code === "aborted",
      );
    } finally {
      clearTimeout(timer);
    }
  });

  it("retries a lost response after commit with same Idempotency-Key and fresh nonce, producing ONE commit", async () => {
    const t = client.in(tingId);
    const beforeEvents = (await client.query({ type: "events", ting: tingId })).items.length;
    const beforeHistoryCommits = (await client.query({ type: "history", ting: tingId })).items.length;
    const beforeTreeVersion = (await t.history.current()).current;

    const makeDropFirstClient = () => {
      const seenKeys: string[] = [];
      const seenNonces: string[] = [];
      const seenSigs: string[] = [];
      let attempt = 0;

      const dropFirstResponseFetch: typeof globalThis.fetch = async (input, init) => {
        attempt += 1;
        const headers = new Headers(init?.headers);
        seenKeys.push(headers.get("idempotency-key") ?? "");
        seenNonces.push(extractNonce(headers.get("signature-input")));
        seenSigs.push(headers.get("signature") ?? "");

        // Forward to real tingd so attempt 1 ACTUALLY COMMITS!
        const realResponse = await globalThis.fetch(input, init);
        if (attempt === 1) {
          assert.equal(realResponse.status, 200, "First attempt should commit on tingd");
          await realResponse.text();
          throw new TypeError("Simulated dropped TCP connection after commit");
        }
        return realResponse;
      };

      const flaky = createClient({
        transport: signedTransport({
          url: daemon.url,
          token,
          identity: "retry:alice",
          keys,
          fetch: dropFirstResponseFetch,
        }),
        retries: 3,
        retryDelayMs: 5,
      });

      return { flaky, seenKeys, seenNonces, seenSigs, getAttempts: () => attempt };
    };

    // 1) Lost response on messages.send -> single message, single commit.
    const msgCase = makeDropFirstClient();
    const sent = await msgCase.flaky.in(tingId).messages.send({
      to: ["/doc.md"],
      tldr: "Delivered once despite lost response",
    });

    assert.equal(msgCase.getAttempts(), 2);
    assert.ok(msgCase.seenKeys[0]!.length > 0);
    assert.equal(
      msgCase.seenKeys[0],
      msgCase.seenKeys[1],
      "Retry must reuse the exact same Idempotency-Key",
    );
    assert.notEqual(msgCase.seenNonces[0], msgCase.seenNonces[1], "Retry must use a fresh nonce");
    assert.notEqual(msgCase.seenSigs[0], msgCase.seenSigs[1], "Retry must use a fresh signature");
    assert.match(sent.id, /^msg-/);

    const afterEvents = (await client.query({ type: "events", ting: tingId })).items.length;
    assert.equal(
      afterEvents,
      beforeEvents + 1,
      "Lost response on messages.send must create exactly ONE event",
    );
    assert.ok(sent.commit);
    const messages = await t.messages.list({ search: "Delivered once despite lost response" });
    assert.equal(messages.items.length, 1);
    assert.equal(messages.items[0]?.id, sent.id);

    // 2) Lost response on mutating exec -> single file commit (commit seq +1, file versions +1, history +1).
    const beforeDocVersions = (await t.history.versions("/doc.md")).items.length;
    const execCase = makeDropFirstClient();
    const execRes = await execCase.flaky
      .in(tingId)
      .exec({ script: "printf 'written once\\n' > /doc.md", message: "Atomic once" });

    assert.equal(execCase.getAttempts(), 2);
    assert.equal(execCase.seenKeys[0], execCase.seenKeys[1]);
    assert.notEqual(execCase.seenNonces[0], execCase.seenNonces[1]);
    assert.equal(execRes.exit_code, 0);
    assert.ok(execRes.commit);

    // commits.seq advanced by 1 for messages.send and 1 for exec (total +2, never +3 or +4).
    const afterTreeVersion = (await t.history.current()).current;
    assert.equal(
      afterTreeVersion,
      beforeTreeVersion + 2,
      "Expected exactly one commit for messages.send and one commit for exec",
    );
    const afterDocVersions = (await t.history.versions("/doc.md")).items.length;
    assert.equal(afterDocVersions, beforeDocVersions + 1);
    const afterHistoryCommits = (await client.query({ type: "history", ting: tingId })).items;
    assert.equal(afterHistoryCommits.length, beforeHistoryCommits + 1);
    assert.equal(afterHistoryCommits[afterHistoryCommits.length - 1]?.id, execRes.commit);
  });

  it("retries HTTP 503 on reads and receipt-backed writes with fresh signatures", async () => {
    const seenNonces: string[] = [];
    const seenKeys: string[] = [];
    let readAttempts = 0;
    let writeAttempts = 0;

    const flaky503Fetch: typeof globalThis.fetch = async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      const headers = new Headers(init?.headers);
      seenNonces.push(extractNonce(headers.get("signature-input")));

      if (url.endsWith("/v1/status")) {
        readAttempts += 1;
        if (readAttempts <= 2) {
          return new Response(
            JSON.stringify({ error: "unavailable", message: "Storage unavailable. Retry shortly." }),
            { status: 503, headers: { "content-type": "application/json" } },
          );
        }
      } else if (url.endsWith("/messages")) {
        writeAttempts += 1;
        seenKeys.push(headers.get("idempotency-key") ?? "");
        if (writeAttempts <= 2) {
          return new Response(
            JSON.stringify({ error: "unavailable", message: "Storage unavailable. Retry shortly." }),
            { status: 503, headers: { "content-type": "application/json" } },
          );
        }
      }
      return globalThis.fetch(input, init);
    };

    const flakyClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
        fetch: flaky503Fetch,
      }),
      retries: 3,
      retryDelayMs: 5,
    });

    const status = await flakyClient.me.get();
    assert.equal(readAttempts, 3);
    assert.equal(status.name, "Retry Alice");

    const customKey = "caller-supplied-503-key";
    const sent = await flakyClient.in(tingId).messages.send(
      { to: ["/doc.md"], tldr: "Succeeded after two 503s" },
      { idempotencyKey: customKey },
    );
    assert.equal(writeAttempts, 3);
    assert.deepEqual(seenKeys, [customKey, customKey, customKey]);
    assert.equal(new Set(seenNonces).size, seenNonces.length, "Every attempt must have a unique nonce");
    assert.match(sent.id, /^msg-/);
  });

  it("includes idempotencyKey on error when a receipt-backed write outcome stays unknown", async () => {
    let attempts = 0;
    const always503Fetch: typeof globalThis.fetch = async () => {
      attempts += 1;
      return new Response(
        JSON.stringify({ error: "unavailable", message: "Down" }),
        { status: 503, headers: { "content-type": "application/json" } },
      );
    };

    const brokenClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
        fetch: always503Fetch,
      }),
      retries: 2,
      retryDelayMs: 5,
    });

    let caught: unknown;
    try {
      await brokenClient.in(tingId).messages.send(
        { to: ["/doc.md"], tldr: "Unknown outcome" },
        { idempotencyKey: "unknown-key-1" },
      );
    } catch (err) {
      caught = err;
    }
    assert.equal(attempts, 3); // 1 initial + 2 retries
    assert.ok(caught instanceof TingError);
    assert.equal(caught.status, 503);
    assert.equal(caught.idempotencyKey, "unknown-key-1");

    // Also works with auto-generated key on network failure.
    const alwaysNetworkFail = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
        fetch: async () => {
          throw new TypeError("socket hang up");
        },
      }),
      retries: 1,
      retryDelayMs: 5,
    });

    let netErr: unknown;
    try {
      await alwaysNetworkFail.in(tingId).exec("printf 'x' > /doc.md");
    } catch (err) {
      netErr = err;
    }
    assert.ok(netErr instanceof TingError);
    assert.equal(netErr.code, "network");
    assert.ok(typeof netErr.idempotencyKey === "string" && netErr.idempotencyKey.length > 0);
  });

  it("never retries non-receipt writes on 503 or network errors", async () => {
    let calls = 0;
    const failOnce503: typeof globalThis.fetch = async () => {
      calls += 1;
      return new Response(
        JSON.stringify({ error: "unavailable", message: "Busy" }),
        { status: 503, headers: { "content-type": "application/json" } },
      );
    };

    const nonRetryClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
        fetch: failOnce503,
      }),
      retries: 3,
      retryDelayMs: 5,
    });

    await assert.rejects(
      () => nonRetryClient.tings.create({ title: "Should not retry" }),
      (err: unknown) =>
        err instanceof TingError && err.status === 503 && err.idempotencyKey === undefined,
    );
    assert.equal(calls, 1, "tings.create must not be retried");

    calls = 0;
    await assert.rejects(
      () => nonRetryClient.me.update({ name: "No retry" }),
      (err: unknown) => err instanceof TingError && err.status === 503,
    );
    assert.equal(calls, 1, "me.update must not be retried");

    let netCalls = 0;
    const netFailClient = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
        fetch: async () => {
          netCalls += 1;
          throw new TypeError("connection reset");
        },
      }),
      retries: 3,
      retryDelayMs: 5,
    });

    await assert.rejects(
      () => netFailClient.tings.archive(tingId),
      (err: unknown) =>
        err instanceof TingError && err.code === "network" && err.idempotencyKey === undefined,
    );
    assert.equal(netCalls, 1, "tings.archive must not be retried");
  });

  it("validates token and identity in signedTransport without leaking secrets", () => {
    const cases = [
      { label: "embedded newline", token: "tok-SECRET-1\nxx", identity: "ok:id" },
      { label: "trailing newline", token: "tok-SECRET-2\n", identity: "ok:id" },
      { label: "whitespace token", token: "tok-SECRET-3 value", identity: "ok:id" },
      { label: "empty token", token: "", identity: "ok:id" },
      { label: "wildcard identity", token, identity: "*" },
      { label: "newline identity", token, identity: "bad\nSECRET-4" },
    ];

    for (const c of cases) {
      let caught: unknown;
      try {
        signedTransport({
          url: daemon.url,
          token: c.token,
          identity: c.identity,
          keys,
        });
      } catch (err) {
        caught = err;
      }
      assert.ok(caught instanceof RangeError, `Expected RangeError for ${c.label}`);
      assert.ok(!caught.message.includes("SECRET"), `Error message leaked secret for ${c.label}`);
      assert.ok(
        !String((caught as Error & { cause?: unknown }).cause ?? "").includes("SECRET"),
        `Error cause leaked secret for ${c.label}`,
      );
    }
  });

  it("preserves idempotencyKey on 502/504 and when a lost response is followed by 401", async () => {
    // 1) HTTP 502 from a proxy/relay: not retried, but outcome is unknown -> keeps idempotencyKey.
    let calls502 = 0;
    const proxy502Client = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
        fetch: async () => {
          calls502 += 1;
          return new Response(
            JSON.stringify({ error: "relay_error", message: "Bad gateway" }),
            { status: 502, headers: { "content-type": "application/json" } },
          );
        },
      }),
      retries: 3,
      retryDelayMs: 5,
    });

    let err502: unknown;
    try {
      await proxy502Client.in(tingId).exec("printf 'proxy' > /doc.md");
    } catch (err) {
      err502 = err;
    }
    assert.equal(calls502, 1, "502 should not be retried");
    assert.ok(err502 instanceof TingError);
    assert.equal(err502.status, 502);
    assert.ok(
      typeof err502.idempotencyKey === "string" && err502.idempotencyKey.length > 0,
      "502 must carry the idempotencyKey",
    );

    // 2) Lost response on attempt 1, then definite 401 on attempt 2 -> still carries idempotencyKey!
    let callsLostThen401 = 0;
    const lostThen401Client = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
        fetch: async () => {
          callsLostThen401 += 1;
          if (callsLostThen401 === 1) {
            throw new TypeError("Connection reset after commit");
          }
          return new Response(
            JSON.stringify({ error: "unauthorized", message: "Token revoked" }),
            { status: 401, headers: { "content-type": "application/json" } },
          );
        },
      }),
      retries: 3,
      retryDelayMs: 5,
    });

    let err401: unknown;
    try {
      await lostThen401Client
        .in(tingId)
        .messages.send({ to: ["/doc.md"], tldr: "May have committed" }, { idempotencyKey: "k-lost-401" });
    } catch (err) {
      err401 = err;
    }
    assert.equal(callsLostThen401, 2);
    assert.ok(err401 instanceof TingError);
    assert.equal(err401.status, 401);
    assert.equal(err401.idempotencyKey, "k-lost-401");
  });

  it("rejects blank or whitespace Idempotency-Key before sending any request", async () => {
    let fetchCalls = 0;
    const guarded = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
        fetch: async (...args) => {
          fetchCalls += 1;
          return globalThis.fetch(...args);
        },
      }),
      retries: 3,
      retryDelayMs: 5,
    });

    for (const badKey of ["", "   ", "\t\n"]) {
      await assert.rejects(
        () => guarded.in(tingId).exec("printf 'x' > /doc.md", { idempotencyKey: badKey }),
        (err: unknown) => err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
      await assert.rejects(
        () =>
          guarded.request(
            { method: "POST", path: `/tings/${tingId}/exec`, body: { script: "true" } },
            { idempotencyKey: badKey },
          ),
        (err: unknown) => err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
      await assert.rejects(
        () =>
          guarded.request({
            method: "POST",
            path: `/tings/${tingId}/exec`,
            headers: { "Idempotency-Key": badKey },
            body: { script: "true" },
          }),
        (err: unknown) => err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
    }
    assert.equal(fetchCalls, 0, "Blank idempotency keys must be rejected before calling fetch");
  });

  it("fails immediately without retry when request body is not JSON-serializable", async () => {
    let fetchCalls = 0;
    const c = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
        fetch: async (...args) => {
          fetchCalls += 1;
          return globalThis.fetch(...args);
        },
      }),
      retries: 3,
      retryDelayMs: 5,
    });

    await assert.rejects(
      () => c.request({ method: "POST", path: "/query", body: { big: 1n } }),
      (err: unknown) =>
        err instanceof TingError && err.status === 422 && err.code === "invalid_input",
    );
    assert.equal(fetchCalls, 0);
  });

  it("rejects non-ASCII and whitespace-padded Idempotency-Key values before sending", async () => {
    let fetchCalls = 0;
    const c = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "retry:alice",
        keys,
        fetch: async (...args) => {
          fetchCalls += 1;
          return globalThis.fetch(...args);
        },
      }),
      retries: 2,
      retryDelayMs: 5,
    });

    for (const badKey of ["日本", "trailing ", " leading", "with space"]) {
      await assert.rejects(
        () =>
          c.in(tingId).messages.send(
            { to: ["/doc.md"], tldr: "bad key" },
            { idempotencyKey: badKey },
          ),
        (err: unknown) =>
          err instanceof TingError && err.status === 422 && err.code === "invalid_input",
      );
    }
    assert.equal(fetchCalls, 0);
  });

  it("does not fire onLost when an in-flight renewal returns 409 during release()", async () => {
    let resolveRenew!: (res: Response) => void;
    let renewStarted!: () => void;
    const renewStartedPromise = new Promise<void>((r) => {
      renewStarted = r;
    });

    const c = createClient({
      transport: {
        async request(req) {
          if (req.path === "/connect") {
            return {
              status: 200,
              headers: new Headers(),
              body: {
                identity: "test:race",
                name: "Race",
                connected: true,
                lease: "lease-1",
                tings: [],
              },
            };
          }
          if (req.path === "/connection/renew") {
            renewStarted();
            const res = await new Promise<Response>((r) => {
              resolveRenew = r;
            });
            return {
              status: res.status,
              headers: res.headers,
              body: await res.json(),
            };
          }
          if (req.method === "DELETE" && req.path === "/connection") {
            // Simulate server processing DELETE before the in-flight renew responds with 409.
            resolveRenew(
              new Response(JSON.stringify({ error: "stale_lease", message: "Stale lease" }), {
                status: 409,
                headers: { "content-type": "application/json" },
              }),
            );
            await new Promise((r) => setTimeout(r, 15));
            return {
              status: 200,
              headers: new Headers(),
              body: { identity: "test:race", name: "Race", connected: false, tings: [] },
            };
          }
          throw new Error(`Unexpected request: ${req.method} ${req.path}`);
        },
        async live() {
          throw new Error("unused");
        },
      },
      retries: 0,
    });

    const lostErrors: TingError[] = [];
    const lease = await c.connection.hold({
      renewIntervalMs: 20,
      onLost: (err) => lostErrors.push(err),
    });

    await renewStartedPromise;
    await lease.release();

    assert.equal(lease.active, false);
    assert.equal(lostErrors.length, 0, "onLost must not fire for a renewal 409 during release()");
  });
});

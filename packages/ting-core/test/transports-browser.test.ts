import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { Duplex } from "node:stream";
import { dirname, resolve } from "node:path";
import { after, before, describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { createClient, relayTransport, type LiveSocket } from "ting-core";
import { generateKeys, signedTransport } from "ting-core/node";
import { startDaemon, type TestDaemon } from "./harness.js";

const here = dirname(fileURLToPath(import.meta.url));
const pkgRoot = resolve(here, "..");

function nextFrame(socket: LiveSocket, timeoutMs = 4000): Promise<unknown> {
  return new Promise((resolveFrame, rejectFrame) => {
    const timer = setTimeout(() => {
      off();
      rejectFrame(new Error("Timed out waiting for live socket frame"));
    }, timeoutMs);
    const off = socket.onMessage((frame) => {
      clearTimeout(timer);
      off();
      resolveFrame(frame);
    });
  });
}

describe("transports: signed live socket, minimal relay, and browser bundle", () => {
  let daemon: TestDaemon;
  let token: string;
  let keys: Uint8Array;
  let tingId: string;

  before(async () => {
    daemon = await startDaemon("ting-core-transports-");
    token = await daemon.issueToken("transports-suite");
    keys = generateKeys();

    const setup = createClient({
      transport: signedTransport({
        url: daemon.url,
        token,
        identity: "relay:user",
        keys,
      }),
    });
    await setup.me.update({ name: "Relay User" });
    const created = await setup.tings.create({ title: "Relay Ting", slug: "relay-ting" });
    tingId = created.id;
    await setup.in(tingId).join();
    await setup.in(tingId).exec("printf 'relay content\\n' > /hello.txt");
  });

  after(async () => {
    await daemon.stop();
  });

  it("signedTransport.live() authenticates with a signed login frame and receives live snapshots", async () => {
    const transport = signedTransport({
      url: daemon.url,
      token,
      identity: "relay:user",
      keys,
    });

    const socket1 = await transport.live();
    try {
      socket1.send({
        replace: {
          tings: { type: "tings" },
          files: { type: "resources", ting: tingId, path: "/" },
        },
      });
      const frame = (await nextFrame(socket1)) as {
        changes: Array<{ view: string; snapshot?: Array<{ id: string; path?: string }> }>;
      };
      assert.ok(Array.isArray(frame.changes));
      const tingsChange = frame.changes.find((c) => c.view === "tings");
      assert.ok(tingsChange?.snapshot?.some((row) => row.id === tingId));
    } finally {
      socket1.close();
    }

    // Opening a second socket uses a fresh nonce and also succeeds.
    const socket2 = await transport.live();
    try {
      socket2.send({ replace: { tings: { type: "tings" } } });
      const frame2 = (await nextFrame(socket2)) as { changes: unknown[] };
      assert.ok(Array.isArray(frame2.changes));
    } finally {
      socket2.close();
    }
  });

  it("relayTransport works end-to-end through a minimal credential-adding relay", async () => {
    const upstream = signedTransport({
      url: daemon.url,
      token,
      identity: "relay:user",
      keys,
    });

    // Minimal HTTP relay that receives unauthenticated /v1/* calls from relayTransport
    // and forwards them through signedTransport (which adds token, identity, and signature).
    const relayServer = createServer(async (req: IncomingMessage, res: ServerResponse) => {
      try {
        const chunks: Buffer[] = [];
        for await (const chunk of req) {
          chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
        }
        const rawBody = Buffer.concat(chunks).toString("utf8");
        const parsedBody = rawBody.length > 0 ? JSON.parse(rawBody) : undefined;

        const forwardHeaders: Record<string, string> = {};
        if (typeof req.headers["idempotency-key"] === "string") {
          forwardHeaders["idempotency-key"] = req.headers["idempotency-key"];
        }
        if (typeof req.headers["x-ting-lease"] === "string") {
          forwardHeaders["x-ting-lease"] = req.headers["x-ting-lease"];
        }

        const upstreamRes = await upstream.request({
          method: (req.method ?? "GET") as "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD",
          path: req.url ?? "/v1/status",
          body: parsedBody,
          headers: forwardHeaders,
        });

        res.statusCode = upstreamRes.status;
        res.setHeader("content-type", "application/json");
        res.end(JSON.stringify(upstreamRes.body));
      } catch (err) {
        res.statusCode = 502;
        res.setHeader("content-type", "application/json");
        res.end(JSON.stringify({ error: "relay_error", message: String(err) }));
      }
    });

    // Minimal RFC 6455 text-frame WS bridge for /v1/live -> upstream.live()
    function encodeWsText(text: string): Buffer {
      const payload = Buffer.from(text, "utf8");
      if (payload.length < 126) {
        return Buffer.concat([Buffer.from([0x81, payload.length]), payload]);
      }
      const header = Buffer.alloc(4);
      header[0] = 0x81;
      header[1] = 126;
      header.writeUInt16BE(payload.length, 2);
      return Buffer.concat([header, payload]);
    }

    relayServer.on("upgrade", (req: IncomingMessage, socket: Duplex) => {
      if (req.url !== "/v1/live" || typeof req.headers["sec-websocket-key"] !== "string") {
        socket.destroy();
        return;
      }
      const accept = createHash("sha1")
        .update(`${req.headers["sec-websocket-key"]}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`)
        .digest("base64");
      socket.write(
        "HTTP/1.1 101 Switching Protocols\r\n" +
          "Upgrade: websocket\r\n" +
          "Connection: Upgrade\r\n" +
          `Sec-WebSocket-Accept: ${accept}\r\n\r\n`,
      );

      let buf = Buffer.alloc(0);
      const pendingToUpstream: unknown[] = [];
      let upstreamSocket: LiveSocket | null = null;

      void upstream.live().then((up) => {
        upstreamSocket = up;
        for (const frame of pendingToUpstream.splice(0)) {
          up.send(frame);
        }
        up.onMessage((frame) => {
          if (!socket.destroyed) socket.write(encodeWsText(JSON.stringify(frame)));
        });
        up.onClose(() => {
          if (!socket.destroyed) socket.end();
        });
      });

      socket.on("data", (chunk: Buffer) => {
        buf = Buffer.concat([buf, chunk]);
        while (buf.length >= 2) {
          const opcode = buf[0]! & 0x0f;
          const masked = (buf[1]! & 0x80) !== 0;
          let len = buf[1]! & 0x7f;
          let offset = 2;
          if (len === 126) {
            if (buf.length < 4) return;
            len = buf.readUInt16BE(2);
            offset = 4;
          } else if (len === 127) {
            socket.destroy();
            return;
          }
          const maskLen = masked ? 4 : 0;
          if (buf.length < offset + maskLen + len) return;
          const payload = Buffer.from(buf.subarray(offset + maskLen, offset + maskLen + len));
          if (masked) {
            const mask = buf.subarray(offset, offset + 4);
            for (let i = 0; i < payload.length; i += 1) {
              payload[i] = payload[i]! ^ mask[i % 4]!;
            }
          }
          buf = buf.subarray(offset + maskLen + len);
          if (opcode === 0x8) {
            upstreamSocket?.close();
            socket.end();
            return;
          }
          if (opcode === 0x1) {
            const parsed = JSON.parse(payload.toString("utf8"));
            if (upstreamSocket) upstreamSocket.send(parsed);
            else pendingToUpstream.push(parsed);
          }
        }
      });

      socket.on("close", () => {
        upstreamSocket?.close();
      });
    });

    await new Promise<void>((resolveListen) => {
      relayServer.listen(0, "127.0.0.1", () => resolveListen());
    });

    try {
      const addr = relayServer.address();
      assert.ok(addr && typeof addr === "object");
      const relayUrl = `http://127.0.0.1:${addr.port}`;

      const browserTransport = relayTransport({
        url: relayUrl,
        headers: { "x-app-client": "test-browser" },
      });
      const browserClient = createClient({ transport: browserTransport });

      const me = await browserClient.me.get();
      assert.equal(me.name, "Relay User");

      const t = browserClient.in("relay-ting");
      const meta = await t.resources.meta("/hello.txt");
      assert.equal(meta.path, "/hello.txt");

      const msg = await t.messages.send({
        to: ["/hello.txt"],
        tldr: "Sent via relay",
      });
      assert.match(msg.id, /^msg-/);

      const q = await browserClient.query({
        type: "messages",
        ting: tingId,
      });
      assert.ok(q.items.some((m) => m.id === msg.id));

      // Verify relayTransport.live() also receives live frames through the relay.
      const relayLive = await browserTransport.live();
      try {
        assert.equal(relayLive.readyState, "open");
        relayLive.send({ replace: { tings: { type: "tings" } } });
        const frame = (await nextFrame(relayLive)) as {
          changes: Array<{ view: string; snapshot?: Array<{ id: string }> }>;
        };
        assert.ok(
          frame.changes.some(
            (c) => c.view === "tings" && c.snapshot?.some((row) => row.id === tingId),
          ),
        );
      } finally {
        relayLive.close();
      }
    } finally {
      await new Promise<void>((done) => relayServer.close(() => done()));
    }
  });

  it("main entry bundles cleanly for a browser with no Node modules or Buffer", async () => {
    const result = await build({
      entryPoints: [resolve(pkgRoot, "dist/index.js")],
      bundle: true,
      platform: "browser",
      format: "esm",
      write: false,
      metafile: true,
    });

    assert.equal(result.errors.length, 0);
    assert.equal(result.warnings.length, 0);
    assert.equal(result.outputFiles.length, 1);

    const code = result.outputFiles[0]!.text;
    assert.ok(code.length > 0);
    assert.ok(!/node:[a-z]+/.test(code), "Browser bundle must not reference node:* builtins");
    assert.ok(!/\bBuffer\b/.test(code), "Browser bundle must not reference Node Buffer");

    // Verify all external imports in metafile are empty (fully self-contained, zero runtime deps).
    const inputs = Object.keys(result.metafile.inputs);
    assert.ok(inputs.length > 0);
    assert.ok(
      inputs.every((file) => !file.includes("node_modules")),
      `Unexpected external dependencies in browser bundle: ${inputs.join(", ")}`,
    );
  });

  it("relayTransport.live() with a relative URL rejects asynchronously outside a browser", async () => {
    const t = relayTransport({ url: "/api" });
    const promise = t.live(); // Must return a rejected Promise, not throw synchronously.
    assert.ok(promise instanceof Promise);
    await assert.rejects(promise, /Cannot resolve relative WebSocket URL/);
  });
});

# ting-core

Small, zero-dependency TypeScript client for [ting](../../README.md) in three layers:

- **Transport**: `relayTransport` (browser & Node, main entry `ting-core`) and `signedTransport` (Node, `ting-core/node`).
- **Client**: typed methods for every ting operation (`ting.me`, `ting.tings`, `ting.query`, `t.files`, `t.resources`, `t.messages`, `t.workflows`, `t.history`, `t.structure`, `ting.connection.hold`, etc.).
- **Live views**: shared, auto-reconnecting `ting.live(query)` state and stream views over a single WebSocket.

Requires **Node 22.4+** (built-in `fetch` and `WebSocket`) or a modern browser.

## Actor commands

Use `ting.services.list({ ting: "review" })` for discovery and
`ting.actors.get("github")` for the actor profile and its commands.
A script can declare and publish its own commands using a stable identity.

```ts
await ting.me.joinAll();
await ting.me.declare([{ name: "sync", doc: "Import issues" }]);
await ting.services.publish("github");
```

Another actor can call it using ordinary messages in a shared ting.

```ts
await ting.in("review").messages.send({
  to: ["github"],
  tldr: "/github sync",
  command: { name: "sync", args: {} },
});
```

The recipient reads the `command` field in its feed and can include a
`result` object in `messages.reply`. See [actor commands](../../skills/topics/services.md).

## Install

`ting-core` is currently a workspace package (`private: true`) inside `packages/`:

```bash
cd packages && pnpm install && pnpm -r run build
```

## Quick start (Node -> live view)

```ts
import { randomUUID } from "node:crypto";
import { createClient } from "ting-core";
import { generateKeys, signedTransport } from "ting-core/node";

// 1. Create a signed transport.
//    For a persistent identity, save and reuse the 64-byte `keys` across runs;
//    generating new keys for an existing identity is rejected with 403 identity_proof.
const transport = signedTransport({
  url: process.env.TING_URL ?? "http://127.0.0.1:7744",
  token: process.env.TING_TOKEN!,
  identity: `bot:watcher-${randomUUID().slice(0, 8)}`,
  keys: generateKeys(),
});

const ting = createClient({ transport });

// 2. Join a ting and scope operations to it (no network call on `ting.in`).
const t = ting.in("review");
await t.join();

// 3. Open a live view. Nothing opens on the wire until `subscribe` is called.
const messages = ting.live({
  type: "messages",
  ting: t.ting,
  bodies: true,
});

let loadedOlder = false;
const stop = messages.subscribe(() => {
  console.log(`[${messages.status}] ${messages.rows.length} messages`);
  for (const row of messages.rows) {
    console.log(`  #${row.seq} ${row.sender}: ${row.tldr ?? ""}`);
  }
  // Load older history once the initial snapshot is live and `more` is true:
  if (messages.status === "live" && messages.more && !loadedOlder) {
    loadedOlder = true;
    void messages.loadOlder().catch((err) => {
      console.error("Failed to load older messages:", err);
    });
  }
});

// Close all views, the live socket, and any held leases on shutdown.
process.on("SIGINT", async () => {
  stop();
  await ting.close();
  process.exit(0);
});
```

## Browser usage (via a relay)

The main `ting-core` entry imports nothing from Node and bundles cleanly for browsers:

```ts
import { createClient, relayTransport } from "ting-core";

const ting = createClient({
  transport: relayTransport({ url: "/api/ting" }),
});

const resources = ting.live({ type: "resources", ting: "t-12345", path: "/**" });
const stop = resources.subscribe(() => {
  render(resources.rows, resources.status, resources.error);
});
```

## Direct file CRUD and atomic batches (`t.files`)

```ts
// Create only if absent (If-None-Match: *)
const created = await t.files.put("/docs/notes.md", "# Notes\n", { createOnly: true });

// Conditional read (304 Not Modified when unchanged)
const res = await t.files.get("/docs/notes.md", { ifNoneMatch: created.blake3 });
if (!res.notModified) {
  console.log(res.text());
}

// Optimistic update (If-Match: "<blake3>")
const updated = await t.files.put("/docs/notes.md", "# Notes\nUpdated.\n", {
  ifMatch: created.blake3,
});

// Binary files round-trip as Uint8Array
await t.files.put("/assets/logo.bin", new Uint8Array([0x00, 0xff, 0x42]));

// Atomic multi-file batch commit
await t.files.commit({
  message: "Update config and remove old file",
  changes: [
    { op: "put", path: "/config.json", content: '{"v":2}\n', ifMatch: null },
    { op: "check", path: "/docs/notes.md", ifMatch: updated.blake3 },
    { op: "delete", path: "/assets/logo.bin" },
  ],
});
```

Failed preconditions reject with `TingError` (`status: 412`, `code: "precondition_failed"`) carrying `err.failed` with `{ path, expected, actual, revision }` for every failed path.

## Live view notes

- **Row types** are inferred automatically from `query.type` without casts.
- **`status`** is `"connecting" | "live" | "reconnecting" | "closed"`. Note that a stream view can report `"reconnecting"` during a multi-frame forward catch-up burst even while the socket is healthy; check `view.status === "live"` before treating a stream and state window as fully caught up.
- **`more`** on stream views indicates whether older historical pages remain for `loadOlder()`, not remaining forward catch-up.
- **Long-lived streams**: `view.rows` retains every appended row. To bound memory on a permanent stream, open a replacement view with `after: oldView.through`, wait for `status === "live"`, then unsubscribe from `oldView`.
- **Shutdown**: call `await ting.close()` to close all live views and the WebSocket immediately, stop timers and retries, and release any held connection leases (best-effort). Calling `close()` more than once is safe; subsequent requests and live subscriptions fail with `TingError` (`code: "closed"`).

## Runnable example

See [`examples/follow-ting.mjs`](./examples/follow-ting.mjs) for a script that follows a ting's messages, events, and resources in real time while you edit it with the `ting` CLI:

```bash
TING_URL=http://127.0.0.1:7744 TING_TOKEN=ting_... TING_ID=review \
  node packages/ting-core/examples/follow-ting.mjs
```

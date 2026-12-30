#!/usr/bin/env node
/**
 * Follows a ting's messages, events, and resources in real time while the CLI edits it.
 *
 * Usage:
 *   TING_URL=http://127.0.0.1:7744 TING_TOKEN=ting_... TING_ID=review \
 *     node packages/ting-core/examples/follow-ting.mjs
 *
 * Optional:
 *   TING_IDENTITY=example:follower-1   (uses a fresh identity per run by default)
 */

import { randomUUID } from "node:crypto";
import { createClient } from "../dist/index.js";
import { generateKeys, signedTransport } from "../dist/node.js";

const url = process.env.TING_URL ?? "http://127.0.0.1:7744";
const token = process.env.TING_TOKEN;
const ting = process.env.TING_ID;
const identity = process.env.TING_IDENTITY ?? `example:follower-${randomUUID().slice(0, 8)}`;

if (!token || !ting) {
  console.error("Usage: TING_TOKEN=ting_... TING_ID=<slug-or-id> [TING_URL=...] node follow-ting.mjs");
  process.exit(1);
}

const client = createClient({
  transport: signedTransport({
    url,
    token,
    identity,
    keys: generateKeys(),
  }),
});

await client.me.update({ name: "Live Follower" });
await client.in(ting).join();

const messages = client.live({ type: "messages", ting, bodies: true });
const events = client.live({ type: "events", ting });
const resources = client.live({ type: "resources", ting, path: "/**" });

let seenMessages = 0;
let seenEvents = 0;

const stopMessages = messages.subscribe(() => {
  if (messages.error) {
    console.error(`[messages:${messages.status}] ${messages.error.code}: ${messages.error.message}`);
  }
  while (seenMessages < messages.rows.length) {
    const row = messages.rows[seenMessages++];
    console.log(`[message #${row.seq}] ${row.sender}: ${row.tldr ?? ""}`);
  }
});

const stopEvents = events.subscribe(() => {
  if (events.error) {
    console.error(`[events:${events.status}] ${events.error.code}: ${events.error.message}`);
  }
  while (seenEvents < events.rows.length) {
    const row = events.rows[seenEvents++];
    console.log(`[event #${row.seq}] ${row.type} by ${row.sender}`);
  }
});

const stopResources = resources.subscribe(() => {
  if (resources.error) {
    console.error(
      `[resources:${resources.status}] ${resources.error.code}: ${resources.error.message}`,
    );
  }
  console.log(
    `[resources:${resources.status}] ${resources.rows.length} paths: ${resources.rows
      .map((r) => r.path)
      .join(", ")}`,
  );
});

console.log(`Following ting "${ting}" at ${url}. Edit it with the ting CLI; press Ctrl+C to stop.`);

process.on("SIGINT", () => {
  stopMessages();
  stopEvents();
  stopResources();
  process.exit(0);
});

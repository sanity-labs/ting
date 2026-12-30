import type { IncomingMessage } from "node:http";
import type { Duplex } from "node:stream";
import { TingError, type HttpMethod, type LiveSocket, type Transport } from "ting-core";
import { WebSocketServer, type WebSocket } from "ws";
import type { Session } from "./database.js";
import { HttpError, json, readBody } from "./http.js";
import type { Presence } from "./presence.js";

/**
 * What a browser may reach. Everything else is refused, including admin and
 * token routes, closing an identity, and connector leases, which the server
 * manages itself.
 */
const ROUTES: readonly (readonly [methods: string, path: RegExp])[] = [
  ["GET", /^\/v1\/status$/],
  ["POST", /^\/v1\/iam$/],
  ["POST", /^\/v1\/query$/],
  ["GET", /^\/v1\/actors$/],
  ["GET", /^\/v1\/skills(\/[^/]+)?$/],
  ["GET", /^\/v1\/feed(\/[^/]+)?$/],
  ["GET POST", /^\/v1\/tings$/],
  ["GET PATCH", /^\/v1\/tings\/[^/]+$/],
  ["GET HEAD POST PUT PATCH DELETE", /^\/v1\/tings\/[^/]+\/.+$/],
];

const REQUEST_HEADERS = [
  "content-type",
  "idempotency-key",
  "if-match",
  "if-none-match",
  "range",
  "upload-offset",
];
const RESPONSE_HEADERS = [
  "accept-ranges",
  "content-range",
  "content-type",
  "etag",
  "retry-after",
  "upload-offset",
  "x-ting-warning",
];

const MAX_BODY = 32 * 1024 * 1024;
/** The same limit as ting, so an oversized frame fails here with a clear reason. */
const MAX_FRAME = 128 * 1024;
const MAX_WAITING_FRAMES = 64;
const MAX_BUFFERED = 32 * 1024 * 1024;
const PING_MS = 30_000;
const MAX_TIMER_MS = 2 ** 31 - 1;

/** Close code for a socket whose session has ended or belongs to someone else. */
export const SESSION_ENDED = 4401;

export type OnError = (error: unknown) => void;

export async function relayRequest(
  request: Request,
  path: string,
  search: string,
  transport: Transport,
  onError: OnError,
): Promise<Response> {
  const allowed = ROUTES.some(
    ([methods, pattern]) => methods.split(" ").includes(request.method) && pattern.test(path),
  );
  if (!allowed) {
    throw new HttpError(404, "not_found", `${request.method} ${path} is not available to browsers`);
  }

  const headers: Record<string, string> = {};
  for (const name of REQUEST_HEADERS) {
    const value = request.headers.get(name);
    if (value !== null) headers[name] = value;
  }

  let upstream;
  try {
    upstream = await transport.request({
      method: request.method as HttpMethod,
      path: `${path}${search}`,
      headers,
      body: await readBody(request, MAX_BODY),
      responseType: "bytes",
      signal: request.signal,
    });
  } catch (err) {
    if (!(err instanceof TingError)) throw err;
    if (err.code !== "aborted") onError(err);
    throw new HttpError(503, "unavailable", "Ting cannot be reached right now", { cause: err });
  }

  if (upstream.status === 401) {
    // The browser's own session is fine, so this must not look like a logout.
    const body = upstream.body as { error?: unknown; message?: unknown } | null;
    if (body?.error === "identity_closed") return json(body, 403);
    onError(new Error(`Ting refused the server's credentials: ${String(body?.message)}`));
    throw new HttpError(502, "server_unauthorized", "The app server is not authorized by ting");
  }

  const out = new Headers();
  for (const name of RESPONSE_HEADERS) {
    const value = upstream.headers.get(name);
    if (value !== null) out.set(name, value);
  }
  out.set("cache-control", "no-store");
  out.set("x-content-type-options", "nosniff");
  // File contents are untrusted and share the app's origin.
  out.set("content-security-policy", "sandbox; default-src 'none'");
  const { body } = upstream;
  const payload =
    body === null || request.method === "HEAD"
      ? null
      : body instanceof Uint8Array
        ? new Uint8Array(body)
        : typeof body === "string"
          ? body
          : JSON.stringify(body);
  return new Response(payload, { status: upstream.status, headers: out });
}

/** Pairs each browser socket with its own ting socket, signed as the session's user. */
export class LiveRelay {
  readonly #server = new WebSocketServer({ noServer: true, maxPayload: MAX_FRAME });
  readonly #sessions = new Map<string, Set<WebSocket>>();

  constructor(
    private readonly presence: Presence,
    private readonly onError: OnError,
  ) {}

  /** Accepts and closes at once, because browsers cannot read a refused upgrade's status. */
  refuse(request: IncomingMessage, socket: Duplex, head: Buffer): void {
    this.#server.handleUpgrade(request, socket, head, (ws) => {
      ws.on("error", () => {});
      endSession(ws);
    });
  }

  accept(
    request: IncomingMessage,
    socket: Duplex,
    head: Buffer,
    session: Session,
    transport: Transport,
  ): void {
    this.#server.handleUpgrade(request, socket, head, (ws) => {
      this.#pair(ws, session, transport);
    });
  }

  endSession(hash: string): void {
    for (const ws of this.#sessions.get(hash) ?? []) endSession(ws);
  }

  close(): void {
    for (const sockets of this.#sessions.values()) {
      for (const ws of sockets) ws.terminate();
    }
    this.#server.close();
  }

  #pair(ws: WebSocket, session: Session, transport: Transport): void {
    const connecting = new AbortController();
    const waiting: unknown[] = [];
    let upstream: LiveSocket | undefined;
    let alive = true;

    const sockets = this.#sessions.get(session.hash) ?? new Set();
    this.#sessions.set(session.hash, sockets.add(ws));
    this.presence.enter(session.account.id, transport);

    // Finds dead connections, so a closed laptop does not stay online.
    const ping = setInterval(() => {
      if (Date.now() >= session.expiresMs) return endSession(ws);
      if (!alive) return ws.terminate();
      alive = false;
      ws.ping();
    }, PING_MS);
    // Timers cannot run longer than 24 days. The ping covers sessions that do.
    const remaining = session.expiresMs - Date.now();
    const expiry = remaining < MAX_TIMER_MS ? setTimeout(() => endSession(ws), remaining) : undefined;

    const forward = (up: LiveSocket, frame: unknown) => {
      try {
        if (up.readyState === "open") up.send(frame);
      } catch {
        // Node 22 can parse deeper nesting than it can write.
        ws.close(1008, "Invalid frame");
      }
    };

    ws.on("pong", () => {
      alive = true;
    });
    ws.on("error", () => ws.terminate());
    ws.on("message", (data, binary) => {
      // A closing socket still delivers frames, which may be from an ended session.
      if (ws.readyState !== ws.OPEN) return;
      let frame: unknown;
      try {
        if (binary) throw new Error();
        frame = JSON.parse(data.toString());
      } catch {
        return ws.close(1003, "Expected JSON text");
      }
      if (upstream !== undefined) {
        forward(upstream, frame);
      } else if (waiting.push(frame) > MAX_WAITING_FRAMES) {
        ws.close(1008, "Too many frames before connecting");
      }
    });
    ws.on("close", () => {
      clearInterval(ping);
      clearTimeout(expiry);
      connecting.abort();
      upstream?.close();
      sockets.delete(ws);
      if (sockets.size === 0) this.#sessions.delete(session.hash);
      this.presence.leave(session.account.id);
    });

    transport.live(connecting.signal).then(
      (up) => {
        if (ws.readyState !== ws.OPEN) return up.close();
        upstream = up;
        up.onMessage((frame) => {
          if (ws.readyState !== ws.OPEN) return;
          ws.send(JSON.stringify(frame));
          // A browser that cannot keep up reconnects and gets fresh snapshots.
          if (ws.bufferedAmount > MAX_BUFFERED) ws.terminate();
        });
        up.onClose(() => ws.close(1012, "Ting closed the connection"));
        for (const frame of waiting.splice(0)) forward(up, frame);
      },
      (err: unknown) => {
        if (connecting.signal.aborted) return;
        this.onError(err);
        ws.close(1013, "Ting cannot be reached right now");
      },
    );
  }
}

function endSession(ws: WebSocket): void {
  if (ws.readyState !== ws.OPEN) return;
  // The error frame is ting's own, so ting-core stops instead of reconnecting.
  ws.send(JSON.stringify({ error: "unauthorized", message: "The session has ended" }));
  ws.close(SESSION_ENDED, "session_ended");
  // Browsers answer at once. Do not wait long for a client that does not.
  setTimeout(() => ws.terminate(), 2_000).unref();
}

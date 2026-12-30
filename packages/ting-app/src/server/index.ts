import { randomBytes } from "node:crypto";
import type { IncomingMessage, ServerResponse } from "node:http";
import { Readable, type Duplex } from "node:stream";
import { pipeline } from "node:stream/promises";
import type { ReadableStream } from "node:stream/web";
import { createClient, type Transport } from "ting-core";
import { generateKeys, signedTransport } from "ting-core/node";
import type { PasskeyInfo, User } from "../auth.js";
import { Database, type Account, type Session } from "./database.js";
import { HttpError, json, readCookie, readJson } from "./http.js";
import { Passkeys } from "./passkeys.js";
import { Presence } from "./presence.js";
import { LiveRelay, relayRequest, type OnError } from "./relay.js";

export interface TingAppOptions {
  /** Where `tingd` listens, reachable from this server. */
  tingUrl: string;
  /** A regular ting user token. It never reaches the browser. */
  token: string;
  /** At least 32 random characters. Encrypts users' ting keys, so back it up with the database. */
  secret: string;
  /** The exact origin people open, such as `https://app.example.com`. Passkeys are bound to its hostname. */
  origin: string;
  /** Path of the SQLite file holding accounts, passkeys and sessions. */
  database: string;
  /** Shown by the browser when it creates a passkey, and part of each user's ting identity. */
  name: string;
  /** Where the routes are mounted. Default: `/ting`. */
  basePath?: string;
  /** How long a login lasts. Default: 30 days. */
  sessionDays?: number;
  /** How long someone stays connected in ting after their last tab closes. Default: 5000. */
  presenceGraceMs?: number;
  /** Receives failures that users only see in general terms. Default: `console.error`. */
  onError?: OnError;
}

export interface TingApp {
  /** Answers a request under `basePath`. Returns null for any other path. */
  handle(request: Request): Promise<Response | null>;
  /** The logged-in user, for the app's own routes. */
  user(request: Request | IncomingMessage): User | null;
  /** For `node:http`. Resolves to false, without responding, for paths it does not own. */
  request(req: IncomingMessage, res: ServerResponse): Promise<boolean>;
  /** For the server's `upgrade` event. Returns false for paths it does not own. */
  upgrade(req: IncomingMessage, socket: Duplex, head: Buffer): boolean;
  /** Closes sockets, releases presence and closes the database. Safe to call more than once. */
  close(): Promise<void>;
}

export function createTingApp(options: TingAppOptions): TingApp {
  const origin = checkOrigin(options.origin);
  if (options.secret.length < 32) throw new Error("secret must be at least 32 characters");
  const base = (options.basePath ?? "/ting").replace(/\/+$/, "");
  if (!base.startsWith("/")) throw new Error("basePath must start with / and name a path");
  const sessionMs = (options.sessionDays ?? 30) * 86_400_000;
  const slug = options.name.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "") || "app";
  const secure = origin.startsWith("https:");
  const cookieName = secure ? "__Host-ting" : "ting";
  const onError: OnError = options.onError ?? ((err) => console.error("ting-app:", err));

  const db = new Database(options.database, options.secret);
  const passkeys = new Passkeys(db, origin, options.name);
  const presence = new Presence(options.presenceGraceMs ?? 5_000);
  const live = new LiveRelay(presence, onError);
  const transports = new Map<string, Transport>();
  let closing: Promise<void> | undefined;
  /** Everything done as a person names their account, so a stale tab cannot act as someone else. */
  const accountRoute = /^\/as\/([^/]+)(\/.*)$/;

  function transportFor(account: Account): Transport {
    let transport = transports.get(account.id);
    if (transport === undefined) {
      transport = signedTransport({
        url: options.tingUrl,
        token: options.token,
        identity: account.identity,
        keys: db.keys(account.id),
      });
      transports.set(account.id, transport);
    }
    return transport;
  }

  function findSession(cookie: string | null | undefined): Session | undefined {
    const token = readCookie(cookie, cookieName);
    return token === undefined ? undefined : db.session(token);
  }

  function needSession(request: Request, account: string): Session {
    const session = findSession(request.headers.get("cookie"));
    if (session === undefined || session.account.id !== account) {
      throw new HttpError(401, "session_ended", "Log in to continue");
    }
    return session;
  }

  function sessionCookie(value: string, maxAge: number): string {
    return `${cookieName}=${value}; Path=/; HttpOnly; SameSite=Lax; Max-Age=${maxAge}${secure ? "; Secure" : ""}`;
  }

  /** Enrolls the actor if that has not happened yet, then starts a session in place of any old one. */
  async function startSession(request: Request, accountId: string): Promise<Response> {
    const account = db.account(accountId);
    if (account === undefined) throw new Error(`Account ${accountId} is missing`);
    if (account.actor === null) {
      const client = createClient({ transport: transportFor(account) });
      try {
        const me = await client.me.update({ name: account.name, kind: "human" });
        account.actor = me.actor_id;
        db.setActor(account.id, me.actor_id);
      } catch (err) {
        // The account keeps its keys, so logging in later finishes the same enrollment.
        onError(err);
        throw new HttpError(
          503,
          "enrollment_failed",
          "Your passkey is saved, but ting cannot be reached. Log in to try again.",
          { cause: err },
        );
      } finally {
        await client.close();
      }
    }
    const old = findSession(request.headers.get("cookie"));
    if (old !== undefined) endSession(old);
    const token = db.createSession(account.id, sessionMs);
    return json({ user: toUser(account) }, 200, {
      "set-cookie": sessionCookie(token, Math.floor(sessionMs / 1000)),
    });
  }

  function endSession(session: Session): void {
    db.deleteSession(session.hash);
    live.endSession(session.hash);
  }

  async function auth(request: Request, route: string): Promise<Response> {
    switch (`${request.method} ${route}`) {
      case "GET session": {
        const session = findSession(request.headers.get("cookie"));
        return json({ user: session ? toUser(session.account) : null });
      }
      case "POST register/options":
        return json(await passkeys.registerOptions(checkName((await readJson(request)).name)));
      case "POST register/verify": {
        const body = await readJson(request);
        const { account, name, passkey } = await passkeys.verifyRegister(body.ceremony, body.response);
        const identity = `web:${slug}:${randomBytes(12).toString("hex")}`;
        db.createAccount({ id: account, name, identity }, generateKeys(), passkey);
        return startSession(request, account);
      }
      case "POST login/options":
        return json(await passkeys.loginOptions());
      case "POST login/verify": {
        const body = await readJson(request);
        return startSession(request, await passkeys.verifyLogin(body.ceremony, body.response));
      }
      case "POST logout": {
        const session = findSession(request.headers.get("cookie"));
        if (session !== undefined) endSession(session);
        return json({}, 200, { "set-cookie": sessionCookie("", 0) });
      }
      default:
        throw new HttpError(404, "not_found", "No such route");
    }
  }

  async function managePasskeys(request: Request, session: Session, route: string): Promise<Response> {
    const { account } = session;
    switch (`${request.method} ${route}`) {
      case "GET /passkeys":
        return json({ passkeys: listPasskeys(account) });
      case "POST /passkeys/options":
        return json(await passkeys.addOptions(account));
      case "POST /passkeys/verify": {
        const body = await readJson(request);
        await passkeys.verifyAdd(account, body.ceremony, body.response);
        return json({ passkeys: listPasskeys(account) });
      }
      case "POST /passkeys/remove": {
        const result = db.removePasskey(account.id, String((await readJson(request)).id));
        if (result === "missing") throw new HttpError(404, "not_found", "No such passkey");
        if (result === "last") {
          throw new HttpError(409, "last_passkey", "Add another passkey before removing this one");
        }
        // The passkey may have been on a lost device that is still logged in.
        for (const hash of db.deleteOtherSessions(account.id, session.hash)) live.endSession(hash);
        return json({ passkeys: listPasskeys(account) });
      }
      default:
        throw new HttpError(404, "not_found", "No such route");
    }
  }

  function listPasskeys(account: Account): PasskeyInfo[] {
    return db.passkeys(account.id).map((p) => ({
      id: p.id,
      created_ms: p.createdMs,
      last_used_ms: p.lastUsedMs,
    }));
  }

  /** The request's URL if it is under `basePath`. Uses the configured origin, since clients control Host. */
  function ownUrl(req: IncomingMessage): URL | undefined {
    // Checked first, because a malformed path such as `//` makes URL throw.
    if (!(req.url ?? "").startsWith(`${base}/`)) return undefined;
    const url = new URL(req.url as string, origin);
    return url.pathname.startsWith(`${base}/`) ? url : undefined;
  }

  function toUser(account: Account): User {
    return { id: account.id, name: account.name, actor: account.actor as string };
  }

  async function handle(request: Request): Promise<Response | null> {
    const url = new URL(request.url);
    if (!url.pathname.startsWith(`${base}/`)) return null;
    const path = url.pathname.slice(base.length);
    try {
      checkSameOrigin(request, origin);
      if (path.startsWith("/auth/")) return await auth(request, path.slice(6));
      const match = accountRoute.exec(path);
      if (match === null) throw new HttpError(404, "not_found", "No such route");
      const session = needSession(request, match[1] as string);
      const route = match[2] as string;
      if (!route.startsWith("/v1/")) return await managePasskeys(request, session, route);
      const transport = transportFor(session.account);
      return await relayRequest(request, route, url.search, transport, onError);
    } catch (err) {
      // The client hung up, so nobody will read this and nothing is wrong here.
      if (request.signal.aborted) return new Response(null, { status: 499 });
      if (err instanceof HttpError) {
        return json({ error: err.code, message: err.message }, err.status);
      }
      onError(err);
      return json({ error: "internal", message: "Something went wrong" }, 500);
    }
  }

  return {
    handle,

    user(request) {
      const cookie =
        request instanceof Request ? request.headers.get("cookie") : request.headers.cookie;
      const session = findSession(cookie);
      return session ? toUser(session.account) : null;
    },

    async request(req, res) {
      const url = ownUrl(req);
      if (url === undefined) return false;
      const abort = new AbortController();
      res.on("close", () => abort.abort());
      const headers = new Headers();
      for (const [name, value] of Object.entries(req.headers)) {
        if (value !== undefined) headers.set(name, Array.isArray(value) ? value.join(", ") : value);
      }
      if (!/^(GET|HEAD|POST|PUT|PATCH|DELETE)$/.test(req.method ?? "")) {
        res.writeHead(405).end();
        return true;
      }
      const hasBody = req.method !== "GET" && req.method !== "HEAD";
      const response = await handle(
        new Request(url, {
          method: req.method,
          headers,
          signal: abort.signal,
          ...(hasBody ? { body: Readable.toWeb(req) as globalThis.ReadableStream, duplex: "half" } : {}),
        } as RequestInit),
      );
      if (response === null) return false;
      res.writeHead(response.status, {
        ...Object.fromEntries(response.headers),
        // Unread upload data would otherwise be taken for this connection's next request.
        ...(req.complete ? {} : { connection: "close" }),
      });
      if (response.body === null) {
        res.end();
      } else {
        await pipeline(Readable.fromWeb(response.body as ReadableStream), res).catch(() => {});
      }
      return true;
    },

    upgrade(req, socket, head) {
      const url = ownUrl(req);
      if (url === undefined) return false;
      // Node stops handling this socket's errors before the upgrade event.
      const drop = () => socket.destroy();
      socket.on("error", drop);
      try {
        const match = accountRoute.exec(url.pathname.slice(base.length));
        const found = match?.[2] === "/v1/live";
        if (!found || req.headers.origin !== origin) {
          socket.once("finish", drop);
          socket.end(`HTTP/1.1 ${found ? "403 Forbidden" : "404 Not Found"}\r\nConnection: close\r\n\r\n`);
          return true;
        }
        const session = findSession(req.headers.cookie);
        if (session === undefined || session.account.id !== match[1]) {
          live.refuse(req, socket, head);
        } else {
          live.accept(req, socket, head, session, transportFor(session.account));
        }
      } catch (err) {
        onError(err);
        drop();
      }
      return true;
    },

    close() {
      closing ??= (async () => {
        live.close();
        await presence.close();
        db.close();
      })();
      return closing;
    },
  };
}

/**
 * Cookies alone would let another site act as the user. Browsers always send
 * Origin on writes. Reads can move a feed's read mark, so they are checked too.
 */
function checkSameOrigin(request: Request, origin: string): void {
  const sent = request.headers.get("origin");
  const site = request.headers.get("sec-fetch-site");
  const read = request.method === "GET" || request.method === "HEAD";
  const ok = read
    ? (sent === null || sent === origin) && (site === null || site === "same-origin" || site === "none")
    : sent === origin;
  if (!ok) throw new HttpError(403, "wrong_origin", "This request came from another site");
}

function checkOrigin(value: string): string {
  const url = new URL(value);
  const local = url.hostname === "localhost" || url.hostname.endsWith(".localhost");
  if (url.protocol !== "https:" && !(url.protocol === "http:" && local)) {
    throw new Error("origin must use https, except on localhost, because browsers require it for passkeys");
  }
  if (url.origin !== value.replace(/\/$/, "")) {
    throw new Error(`origin must have no path, such as ${url.origin}`);
  }
  return url.origin;
}

function checkName(value: unknown): string {
  const name = typeof value === "string" ? value.trim() : "";
  if (name.length === 0 || name.length > 100 || /[\p{Cc}\p{Zl}\p{Zp}]/u.test(name)) {
    throw new HttpError(422, "invalid_name", "Enter a name of up to 100 characters");
  }
  return name;
}

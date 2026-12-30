import assert from "node:assert/strict";
import { readFileSync, statSync } from "node:fs";
import { Agent, request as httpRequest } from "node:http";
import { connect } from "node:net";
import { after, before, describe, it } from "node:test";
import type { TingClient } from "ting-core";
import { createTingApp } from "ting-app/server";
import WebSocket from "ws";
import { SoftPasskey } from "./passkey.js";
import { agent, SECRET, startApp, startDaemon, until, type TestApp, type TestDaemon } from "./harness.js";

interface Person {
  user: { id: string; name: string; actor: string };
  cookie: string;
  passkey: SoftPasskey;
}

let daemon: TestDaemon;
let site: TestApp;
let bot: TingClient;
let ting: string;

before(async () => {
  daemon = await startDaemon("ting-app-server-");
  site = await startApp(daemon);
  bot = await agent(daemon, "Bot");
  ting = (await bot.tings.create({ title: "Shared", slug: "shared" })).id;
  await bot.in(ting).join();
});

after(async () => {
  await site?.stop();
  await daemon?.stop();
});

async function post(path: string, body: unknown, headers: Record<string, string> = {}, at = site) {
  const res = await fetch(`${at.origin}/ting${path}`, {
    method: "POST",
    headers: { "content-type": "application/json", origin: at.origin, ...headers },
    body: JSON.stringify(body),
  });
  return { status: res.status, body: (await res.json()) as any, cookie: res.headers.get("set-cookie") };
}

async function get(path: string, headers: Record<string, string> = {}) {
  const res = await fetch(`${site.origin}/ting${path}`, { headers });
  return { status: res.status, headers: res.headers, text: await res.text() };
}

const cookieOf = (header: string | null) => (header ?? "").split(";")[0] as string;

async function register(name: string, at = site): Promise<Person> {
  const passkey = new SoftPasskey(at.origin);
  const start = await post("/auth/register/options", { name }, {}, at);
  const res = await post(
    "/auth/register/verify",
    { ceremony: start.body.ceremony, response: passkey.create(start.body.options) },
    {},
    at,
  );
  assert.equal(res.status, 200, JSON.stringify(res.body));
  return { user: res.body.user, cookie: cookieOf(res.cookie), passkey };
}

async function login(passkey: SoftPasskey, headers = {}, at = site) {
  const start = await post("/auth/login/options", {}, {}, at);
  return post(
    "/auth/login/verify",
    { ceremony: start.body.ceremony, response: passkey.get(start.body.options) },
    headers,
    at,
  );
}

const join = async (p: Person, id = ting) => {
  const res = await fetch(`${site.origin}/ting${as(p, `/v1/tings/${id}/join`)}`, {
    method: "PUT",
    headers: { cookie: p.cookie, origin: site.origin, "content-type": "application/json" },
    body: "{}",
  });
  assert.equal(res.status, 200, await res.text());
};

const as = (p: Person, path: string) => `/as/${p.user.id}${path}`;

function socket(p: Person, options: { cookie?: string; origin?: string } = {}) {
  const ws = new WebSocket(`${site.origin.replace("http", "ws")}/ting${as(p, "/v1/live")}`, {
    headers: { cookie: options.cookie ?? p.cookie, origin: options.origin ?? site.origin },
  });
  const frames: any[] = [];
  ws.on("message", (data) => frames.push(JSON.parse(data.toString())));
  const closed = new Promise<number>((done) => ws.on("close", done));
  const failed = new Promise<string>((done) => ws.on("error", (err) => done(err.message)));
  return { ws, frames, closed, failed };
}

/** Ting leaves people who have never connected out of the list. */
const connected = async (p: Person, id = ting) =>
  (await bot.actors.list({ ting: id, filter: "connected" })).items.some((a) => a.id === p.user.actor);

describe("passkeys and sessions", () => {
  it("registers a human actor and logs back in as the same one", async () => {
    const ada = await register("Ada");
    assert.match(ada.user.actor, /^iam-/);
    const me = JSON.parse((await get(as(ada, "/v1/status"), { cookie: ada.cookie })).text);
    assert.equal(me.actor_id, ada.user.actor);
    assert.equal(me.kind, "human");
    assert.equal(me.name, "Ada");

    await post("/auth/logout", {}, { cookie: ada.cookie });
    assert.equal((await get(as(ada, "/v1/status"), { cookie: ada.cookie })).status, 401);
    const again = await login(ada.passkey);
    assert.deepEqual(again.body.user, ada.user);
    assert.notEqual(cookieOf(again.cookie), ada.cookie);
  });

  it("sets a cookie that scripts and other sites cannot use", async () => {
    const start = await post("/auth/register/options", { name: "Cookie" });
    const response = new SoftPasskey(site.origin).create(start.body.options);
    const res = await post("/auth/register/verify", { ceremony: start.body.ceremony, response });
    assert.match(res.cookie ?? "", /^ting=[\w-]{43}; Path=\/; HttpOnly; SameSite=Lax; Max-Age=2592000$/);
  });

  it("uses a __Host- Secure cookie over https", async () => {
    const origin = "https://app.example.com";
    const app = createTingApp({
      tingUrl: daemon.url, token: await daemon.issueToken("https"), secret: SECRET, origin,
      database: ":memory:", name: "Secure",
    });
    try {
      const send = async (path: string, body: unknown) =>
        (await app.handle(
          new Request(`${origin}/ting/auth/${path}`, {
            method: "POST", headers: { origin }, body: JSON.stringify(body),
          }),
        )) as Response;
      const start = (await (await send("register/options", { name: "Eve" })).json()) as any;
      const passkey = new SoftPasskey(origin);
      const res = await send("register/verify", {
        ceremony: start.ceremony, response: passkey.create(start.options),
      });
      assert.equal(res.status, 200);
      assert.match(res.headers.get("set-cookie") ?? "", /^__Host-ting=.*; Path=\/; .*; Secure$/);
    } finally {
      await app.close();
    }
  });

  it("uses each challenge once and only for its own purpose", async () => {
    const ada = await register("Once");
    const start = await post("/auth/login/options", {});
    const answer = { ceremony: start.body.ceremony, response: ada.passkey.get(start.body.options) };
    assert.equal((await post("/auth/login/verify", answer)).status, 200);
    assert.equal((await post("/auth/login/verify", answer)).body.error, "ceremony_expired");

    const other = await post("/auth/register/options", { name: "Mixed" });
    const mixed = { ceremony: other.body.ceremony, response: ada.passkey.get(other.body.options) };
    assert.equal((await post("/auth/login/verify", mixed)).body.error, "ceremony_expired");
  });

  it("rejects a wrong origin, a wrong challenge, a copied passkey and an unknown one", async () => {
    const ada = await register("Strict");
    const attempt = async (answer: (options: { challenge: string }) => unknown) => {
      const start = await post("/auth/login/options", {});
      return (await post("/auth/login/verify", {
        ceremony: start.body.ceremony, response: answer(start.body.options),
      })).body.error;
    };
    assert.equal(await attempt((o) => ada.passkey.get(o, "https://evil.example")), "passkey_rejected");
    assert.equal(await attempt(() => ada.passkey.get({ challenge: "AAAA" })), "passkey_rejected");
    assert.equal(await attempt((o) => new SoftPasskey(site.origin).get(o)), "unknown_passkey");
    assert.equal(await attempt(() => null), "unknown_passkey");
    assert.equal((await login(ada.passkey)).status, 200);
    ada.passkey.counter = 0;
    assert.equal((await login(ada.passkey)).body.error, "passkey_rejected");
  });

  it("adds a second passkey to the same actor and keeps the last one", async () => {
    const ada = await register("Two Keys");
    const headers = { cookie: ada.cookie };
    const second = new SoftPasskey(site.origin);
    const start = await post(as(ada, "/passkeys/options"), {}, headers);
    const answer = { ceremony: start.body.ceremony, response: second.create(start.body.options) };
    assert.equal((await post(as(ada, "/passkeys/verify"), answer, headers)).body.passkeys.length, 2);
    const other = await login(second);
    assert.equal(other.body.user.actor, ada.user.actor);

    const [first] = JSON.parse((await get(as(ada, "/passkeys"), headers)).text).passkeys;
    const removed = await post(as(ada, "/passkeys/remove"), { id: first.id }, headers);
    assert.equal(removed.body.passkeys.length, 1);
    // Removing a passkey logs out everywhere else, in case that device was lost.
    assert.equal((await get(as(ada, "/v1/status"), { cookie: cookieOf(other.cookie) })).status, 401);
    assert.equal((await get(as(ada, "/v1/status"), headers)).status, 200);
    const last = await post(as(ada, "/passkeys/remove"), { id: removed.body.passkeys[0].id }, headers);
    assert.equal(last.body.error, "last_passkey");
    assert.equal((await login(ada.passkey)).body.error, "unknown_passkey");
  });

  it("does not let one account reach another's passkeys or finish its request", async () => {
    const ada = await register("Owner");
    const eve = await register("Intruder");
    const cookie = { cookie: eve.cookie };
    assert.equal((await get(as(ada, "/passkeys"), cookie)).status, 401);
    for (const path of ["/passkeys/options", "/passkeys/verify", "/passkeys/remove"]) {
      assert.equal((await post(as(ada, path), {}, cookie)).status, 401, path);
    }
    const start = await post(as(ada, "/passkeys/options"), {}, { cookie: ada.cookie });
    const response = new SoftPasskey(site.origin).create(start.body.options);
    const answer = { ceremony: start.body.ceremony, response };
    assert.equal((await post(as(eve, "/passkeys/verify"), answer, cookie)).body.error, "passkey_rejected");
    const [key] = JSON.parse((await get(as(ada, "/passkeys"), { cookie: ada.cookie })).text).passkeys;
    assert.equal((await post(as(eve, "/passkeys/remove"), { id: key.id }, cookie)).status, 404);
  });

  it("finishes enrollment at the next login when ting was down", async () => {
    const down = await startApp(daemon, { tingUrl: "http://127.0.0.1:1" });
    const passkey = new SoftPasskey(down.origin);
    const start = await post("/auth/register/options", { name: "Late" }, {}, down);
    const res = await post(
      "/auth/register/verify",
      { ceremony: start.body.ceremony, response: passkey.create(start.body.options) },
      {},
      down,
    );
    assert.equal(res.body.error, "enrollment_failed");
    assert.equal(res.cookie, null);
    assert.equal(down.errors.length, 1);

    await down.restart({ tingUrl: daemon.url });
    const later = await login(passkey, {}, down);
    assert.equal(later.status, 200);
    assert.match(later.body.user.actor, /^iam-/);
    await down.stop();
  });

  it("keeps logins across a restart, encrypts keys and refuses another secret", async () => {
    const ada = await register("Durable");
    await site.restart();
    assert.equal((await get(as(ada, "/v1/status"), { cookie: ada.cookie })).status, 200);
    assert.equal(statSync(site.database).mode & 0o777, 0o600);
    assert.ok(!readFileSync(site.database).includes(ada.cookie.split("=")[1] as string));
    assert.throws(
      () => createTingApp({
        tingUrl: daemon.url, token: "x", secret: "another-secret-that-is-long-enough-000",
        origin: site.origin, database: site.database, name: "Test App",
      }),
      /secret does not match/,
    );
  });

  it("ends expired sessions, including open sockets", async () => {
    const brief = await startApp(daemon, { sessionDays: 1.5 / 86_400 });
    const ada = await register("Brief", brief);
    const ws = new WebSocket(`${brief.origin.replace("http", "ws")}/ting${as(ada, "/v1/live")}`, {
      headers: { cookie: ada.cookie, origin: brief.origin },
    });
    assert.equal(await new Promise((done) => ws.on("close", done)), 4401);
    const res = await fetch(`${brief.origin}/ting${as(ada, "/v1/status")}`, { headers: { cookie: ada.cookie } });
    assert.equal(res.status, 401);
    await brief.stop();
  });
});

describe("relay", () => {
  it("refuses other sites, other accounts and people who are not logged in", async () => {
    const ada = await register("Ada R");
    const bea = await register("Bea R");
    const exec = `/v1/tings/${ting}/exec`;
    const evil = { cookie: ada.cookie, origin: "https://evil.example" };
    assert.equal((await post(as(ada, exec), { script: "true" }, evil)).status, 403);
    const noOrigin = await fetch(`${site.origin}/ting${as(ada, exec)}`, {
      method: "POST", headers: { cookie: ada.cookie }, body: "{}",
    });
    assert.equal(noOrigin.status, 403);
    // fetch cannot set Sec-Fetch-Site, so this one uses node:http.
    const crossRead = await new Promise<number | undefined>((done) => {
      httpRequest(`${site.origin}/ting${as(ada, "/v1/feed/poll")}`, {
        headers: { cookie: ada.cookie, "sec-fetch-site": "same-site" },
      }, (res) => { res.resume(); done(res.statusCode); }).end();
    });
    assert.equal(crossRead, 403);
    assert.equal((await get(as(ada, "/v1/status"))).status, 401);
    assert.equal((await get(as(ada, "/v1/status"), { cookie: bea.cookie })).status, 401);
    assert.match(await socket(ada, { origin: "https://evil.example" }).failed, /403/);
    assert.equal(await socket(ada, { cookie: bea.cookie }).closed, 4401);
  });

  it("ignores ting credentials sent by the browser", async () => {
    const ada = await register("Ada H");
    const res = await get(as(ada, "/v1/status"), {
      cookie: ada.cookie,
      authorization: `Bearer ${daemon.adminToken}`,
      "x-ting-identity": "agent:Bot",
      "x-ting-session": "x",
      "x-ting-keys": "x y",
    });
    assert.equal(JSON.parse(res.text).actor_id, ada.user.actor);
  });

  it("forwards only listed routes", async () => {
    const ada = await register("Ada L");
    const headers = { cookie: ada.cookie };
    for (const path of [
      "/v1/admin/tokens", "/v1/iam/close", "/v1/tokens/restrict", "/v1/connect",
      "/v1/connection/events", "/v1/%69am/close",
    ]) {
      const res = await post(as(ada, path), {}, headers);
      assert.equal(res.status, 404, path);
    }
    assert.equal((await get(as(ada, "/v1/tings/../admin/tokens"), headers)).status, 404);
    assert.equal((await get(as(ada, "/v1/tings/%2e%2e/admin/tokens"), headers)).status, 404);
  });

  it("carries files, conditions and bytes unchanged", async () => {
    const ada = await register("Ada F");
    const headers = { cookie: ada.cookie, origin: site.origin };
    await join(ada);
    const url = `${site.origin}/ting${as(ada, `/v1/tings/${ting}/files/a%20b.bin`)}`;
    const bytes = new Uint8Array([0, 255, 254, 10, 13, 128]);
    const put = await fetch(url, { method: "PUT", headers: { ...headers, "if-none-match": "*" }, body: bytes });
    assert.equal(put.status, 200, await put.clone().text());
    const got = await fetch(url, { headers });
    assert.deepEqual(new Uint8Array(await got.arrayBuffer()), bytes);
    assert.equal(got.headers.get("x-content-type-options"), "nosniff");
    assert.match(got.headers.get("content-security-policy") ?? "", /sandbox/);
    const etag = got.headers.get("etag") as string;
    assert.equal((await fetch(url, { headers: { ...headers, "if-none-match": etag } })).status, 304);
    const stale = await fetch(url, { method: "PUT", headers: { ...headers, "if-match": `"${"0".repeat(64)}"` }, body: "x" });
    assert.equal(stale.status, 412);
    assert.equal(((await stale.json()) as any).error, "precondition_failed");
  });

  it("reports a revoked server token as a server fault, not a logout", async () => {
    const token = await daemon.issueToken("revoked");
    const other = await startApp(daemon, { token });
    const ada = await register("Ada T", other);
    await daemon.revokeToken(token);
    const res = await fetch(`${other.origin}/ting${as(ada, "/v1/status")}`, { headers: { cookie: ada.cookie } });
    assert.equal(res.status, 502);
    assert.equal(((await res.json()) as any).error, "server_unauthorized");
    await other.stop();
  });

  it("survives malformed upgrades and methods", async () => {
    for (const path of ["//", "/ting/", "/ting/as/x/v1/live", "/nope"]) {
      await new Promise<void>((done) => {
        const req = httpRequest({
          host: "127.0.0.1", port: new URL(site.origin).port, path,
          headers: { connection: "Upgrade", upgrade: "websocket" },
        });
        req.on("error", () => done());
        req.on("response", (res) => { res.resume(); done(); });
        req.end();
      });
    }
    assert.equal((await get("/auth/session")).status, 200);
  });
});

describe("hostile clients", () => {
  const port = () => Number(new URL(site.origin).port);

  it("survives reset upgrades and closes refused ones", async () => {
    const upgrade = (path: string) =>
      `GET ${path} HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n`;
    for (const path of ["/ting/nope", "/ting/as/x/v1/live"]) {
      for (let i = 0; i < 40; i++) {
        await new Promise<void>((done) => {
          const raw = connect(port(), "127.0.0.1", () => {
            raw.write(upgrade(path), () => raw.resetAndDestroy());
          });
          raw.on("error", () => {});
          raw.on("close", () => done());
        });
      }
      // This client never closes its own side.
      await new Promise<void>((done, fail) => {
        const raw = connect({ port: port(), host: "127.0.0.1", allowHalfOpen: true });
        raw.write(upgrade(path));
        raw.resume();
        raw.on("end", () => done());
        setTimeout(() => fail(new Error("still open")), 3_000).unref();
      });
    }
    assert.equal((await get("/auth/session")).status, 200);
  });

  it("closes a socket that sends absurdly nested or oversized frames", async () => {
    const ada = await register("Ada N");
    for (const frame of ["[".repeat(20_000) + "]".repeat(20_000), JSON.stringify("x".repeat(200_000))]) {
      for (const waitMs of [0, 200]) {
        const open = socket(ada);
        await new Promise((done) => open.ws.on("open", done));
        await new Promise((done) => setTimeout(done, waitMs));
        open.ws.send(frame);
        setTimeout(() => open.ws.close(), 500).unref();
        await open.closed;
      }
    }
    assert.equal((await get(as(ada, "/v1/status"), { cookie: ada.cookie })).status, 200);
  });

  it("does not let a refused upload disturb the next request on the connection", async () => {
    const pool = new Agent({ keepAlive: true, maxSockets: 1 });
    const send = (method: string, path: string, body?: Buffer) =>
      new Promise<number | undefined>((done, fail) => {
        const req = httpRequest(`${site.origin}/ting${path}`, { method, agent: pool }, (res) => {
          res.resume();
          res.on("end", () => done(res.statusCode));
        });
        // The server may hang up while the refused body is still being sent.
        req.on("error", (err) => (body ? done(undefined) : fail(err)));
        req.end(body);
      });
    for (const size of [1_000, 300_000, 3_000_000]) {
      await send("POST", "/auth/logout", Buffer.alloc(size));
      const started = Date.now();
      assert.equal(await send("GET", "/auth/session"), 200, `${size}`);
      assert.ok(Date.now() - started < 1_000, `${size} was slow`);
    }
    pool.destroy();
  });

  it("refuses upgrades after closing instead of crashing", async () => {
    const other = await startApp(daemon);
    await other.app.close();
    const ws = new WebSocket(`${other.origin.replace("http", "ws")}/ting/as/x/v1/live`, {
      headers: { origin: other.origin, cookie: "ting=x" },
    });
    await new Promise((done) => ws.on("error", done));
    assert.equal(other.errors.length, 1);
    await other.stop();
  });
});

describe("live sockets and presence", () => {
  it("shows one person as connected across tabs, and closes only their session on logout", async () => {
    const ada = await register("Ada P");
    await join(ada);
    assert.equal(await connected(ada), false);

    const second = cookieOf((await login(ada.passkey)).cookie);
    const one = socket(ada);
    const two = socket(ada, { cookie: second });
    const query = JSON.stringify({ replace: { tings: { type: "tings" } } });
    one.ws.on("open", () => one.ws.send(query));
    two.ws.on("open", () => two.ws.send(query));
    await until(() => one.frames.length > 0 && two.frames.length > 0, Boolean, "snapshots");
    await until(() => connected(ada), (v) => v === true, "presence");

    await post("/auth/logout", {}, { cookie: ada.cookie });
    assert.equal(await one.closed, 4401);
    assert.equal(one.frames.at(-1).error, "unauthorized");
    await new Promise((done) => setTimeout(done, 300));
    assert.equal(two.ws.readyState, WebSocket.OPEN);
    assert.equal(await connected(ada), true);

    two.ws.close();
    await until(() => connected(ada), (v) => v === false, "going offline", 3_000);
  });

  it("shows someone as connected in a ting they join while the app is open", async () => {
    const ada = await register("Ada J");
    const open = socket(ada);
    await new Promise((done) => open.ws.on("open", done));
    await join(ada);
    await until(() => connected(ada), Boolean, "presence in the first ting");
    const later = (await bot.tings.create({ title: "Later" })).id;
    await join(ada, later);
    await until(() => connected(ada, later), Boolean, "presence in the later ting", 15_000);
    open.ws.close();
  });

  it("replaces the browser's old session at login", async () => {
    const ada = await register("Ada S");
    const open = socket(ada);
    await new Promise((done) => open.ws.on("open", done));
    assert.equal((await login(ada.passkey, { cookie: ada.cookie })).status, 200);
    assert.equal(await open.closed, 4401);
    assert.equal((await get(as(ada, "/v1/status"), { cookie: ada.cookie })).status, 401);
  });
});

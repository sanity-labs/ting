import assert from "node:assert/strict";
import { after, before, describe, it } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import { chromium, type Browser, type Page } from "playwright-core";
import type { TingClient } from "ting-core";
import type { Auth } from "ting-app";
import { agent, startApp, startDaemon, until, type TestApp, type TestDaemon } from "./harness.js";

declare global {
  interface Window {
    auth: Auth;
    app: typeof import("ting-app");
    seen: string[];
    texts: () => string[];
  }
}

let daemon: TestDaemon;
let site: TestApp;
let browser: Browser;
let bot: TingClient;
let ting: string;

before(async () => {
  daemon = await startDaemon("ting-app-browser-");
  // Bundling for the browser fails if anything reachable needs Node.
  const bundle = await build({
    stdin: {
      contents: `import * as app from "ting-app"; window.app = app; window.auth = app.createAuth();
        window.seen = []; window.auth.subscribe((s) => window.seen.push(s.status));`,
      resolveDir: fileURLToPath(new URL("..", import.meta.url)),
    },
    bundle: true,
    format: "esm",
    platform: "browser",
    write: false,
  });
  const script = bundle.outputFiles[0]?.text as string;
  site = await startApp(daemon, {}, (path) =>
    path === "/app.js"
      ? { type: "text/javascript", body: script }
      : { type: "text/html", body: "<!doctype html><script type=module src=/app.js></script>" },
  );
  browser = await chromium.launch(
    process.env.CHROME_BIN ? { executablePath: process.env.CHROME_BIN } : { channel: "chrome" },
  );
  bot = await agent(daemon, "Bot");
  ting = (await bot.tings.create({ title: "Chat", slug: "chat" })).id;
  await bot.in(ting).join();
});

after(async () => {
  await browser?.close();
  await site?.stop();
  await daemon?.stop();
});

/** A separate browser profile with its own passkeys. */
async function person(): Promise<Page> {
  const context = await browser.newContext();
  const page = await context.newPage();
  await authenticator(page);
  await open(page);
  return page;
}

async function authenticator(page: Page): Promise<void> {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("WebAuthn.enable");
  await cdp.send("WebAuthn.addVirtualAuthenticator", {
    options: {
      protocol: "ctap2",
      transport: "internal",
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      automaticPresenceSimulation: true,
    },
  });
}

async function open(page: Page): Promise<void> {
  await page.goto(site.origin);
  await page.waitForFunction(() => window.auth && window.auth.state.status !== "loading");
}

const status = (page: Page) => page.evaluate(() => window.auth.state.status);

/** Joins the ting and keeps the texts of its live messages in `window.texts`. */
const watch = (page: Page) =>
  page.evaluate(async (id) => {
    const { state } = window.auth;
    if (state.status !== "signed-in") throw new Error(state.status);
    await state.client.in(id).join();
    const view = state.client.live({ type: "messages", ting: id, limit: 50 });
    view.subscribe(() => {});
    window.texts = () => view.rows.map((row) => row.tldr ?? "");
  }, ting);

const send = (page: Page, tldr: string, to: string) =>
  page.evaluate(
    async ([id, text, target]) => {
      const { state } = window.auth;
      if (state.status !== "signed-in") throw new Error(state.status);
      await state.client.in(id).messages.send({ to: [target], tldr: text });
    },
    [ting, tldr, to] as const,
  );

const texts = (page: Page) => page.evaluate(() => window.texts());

describe("in Chrome", () => {
  it("lets two people log in, talk live with each other and an agent, and log out", async () => {
    const [ada, bea] = await Promise.all([person(), person()]);
    assert.equal(await status(ada), "signed-out");
    const adaUser = await ada.evaluate(() => window.auth.register({ name: "Ada" }));
    const beaUser = await bea.evaluate(() => window.auth.register({ name: "Bea" }));
    assert.notEqual(adaUser.actor, beaUser.actor);
    await Promise.all([watch(ada), watch(bea)]);

    await send(ada, "Hi Bea", beaUser.actor);
    await until(() => texts(bea), (t) => t.includes("Hi Bea"), "Ada's message");
    await send(bea, "Hi Ada", adaUser.actor);
    await until(() => texts(ada), (t) => t.includes("Hi Ada"), "Bea's message");
    await bot.in(ting).messages.send({ to: [adaUser.actor, beaUser.actor], tldr: "Build passed" });
    for (const page of [ada, bea]) {
      await until(() => texts(page), (t) => t.includes("Build passed"), "the agent's message");
    }

    const online = async () =>
      (await bot.actors.list({ ting, filter: "connected" })).items.map((a) => a.id);
    await until(online, (ids) => ids.includes(adaUser.actor) && ids.includes(beaUser.actor), "both online");

    await ada.evaluate(() => window.auth.logout());
    assert.equal(await status(ada), "signed-out");
    await until(online, (ids) => !ids.includes(adaUser.actor) && ids.includes(beaUser.actor), "Ada offline");

    // A reload keeps Bea logged in, and Ada comes back as the same actor.
    await open(bea);
    assert.equal(await status(bea), "signed-in");
    assert.equal((await ada.evaluate(() => window.auth.login())).actor, adaUser.actor);
  });

  it("recovers live views after ting and the app server restart", async () => {
    const page = await person();
    const user = await page.evaluate(() => window.auth.register({ name: "Steady" }));
    await watch(page);
    await daemon.restart();
    await bot.in(ting).messages.send({ to: [user.actor], tldr: "After ting restarted" });
    await until(() => texts(page), (t) => t.includes("After ting restarted"), "recovery from ting", 25_000);
    await site.restart();
    await bot.in(ting).messages.send({ to: [user.actor], tldr: "After the app restarted" });
    await until(() => texts(page), (t) => t.includes("After the app restarted"), "recovery from the app", 25_000);
    assert.equal(await status(page), "signed-in");
  });

  it("moves other tabs along when someone logs out or changes user", async () => {
    const first = await person();
    const ada = await first.evaluate(() => window.auth.register({ name: "Tabs Ada" }));
    await watch(first);

    // Headless Chrome only lets the newest tab use a passkey, so that one switches user.
    const second = await first.context().newPage();
    await authenticator(second);
    await open(second);
    assert.equal(await second.evaluate(() => (window.auth.state as any).user.id), ada.id);
    const bea = await second.evaluate(() => window.auth.register({ name: "Tabs Bea" }));
    await until(
      () => first.evaluate(() => (window.auth.state as any).user?.id),
      (id) => id === bea.id,
      "the first tab to follow",
    );
    await watch(first);
    await second.evaluate(() => window.auth.logout());
    await until(() => status(first), (s) => s === "signed-out", "the first tab to log out");
  });

  it("does not add a stale tab's passkey to whoever logged in since", async () => {
    const page = await person();
    await page.evaluate(() => window.auth.register({ name: "Stale Ada" }));
    // A second Auth stands in for another tab. Neither has a live view, so the first is not told.
    const result = await page.evaluate(async () => {
      const other = window.app.createAuth();
      await other.logout();
      const bea = await other.register({ name: "Stale Bea" });
      const code = await window.auth.addPasskey().then(() => "added", (err) => err.code as string);
      return { code, bea: bea.id, keys: (await other.passkeys()).length };
    });
    assert.equal(result.code, "session_ended");
    assert.equal(result.keys, 1);
    await until(
      () => page.evaluate(() => (window.auth.state as any).user?.id),
      (id) => id === result.bea,
      "the stale tab to catch up",
    );
  });

  it("explains a canceled prompt and a duplicate passkey, and stays usable", async () => {
    const page = await person();
    const code = (run: string) =>
      page.evaluate((name) => {
        const auth = window.auth as unknown as Record<string, () => Promise<unknown>>;
        return (auth[name] as () => Promise<unknown>)().then(() => "ok", (err) => err.code as string);
      }, run);
    assert.equal(await code("login"), "passkey_canceled");
    assert.equal(await status(page), "signed-out");
    await page.evaluate(() => window.auth.register({ name: "Solo" }));
    assert.equal(await code("addPasskey"), "passkey_exists");
    assert.equal(await status(page), "signed-in");
  });
});

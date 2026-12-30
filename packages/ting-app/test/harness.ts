import { createServer, type Server } from "node:http";
import { mkdtempSync, rmSync } from "node:fs";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createClient, type TingClient } from "ting-core";
import { generateKeys, signedTransport } from "ting-core/node";
import { createTingApp, type TingApp, type TingAppOptions } from "ting-app/server";
// The daemon harness is test-only, so it is read from ting-core's compiled tests.
import { startDaemon, type TestDaemon } from "../../ting-core/dist-test/harness.js";

export { startDaemon, type TestDaemon };

export const SECRET = "test-secret-that-is-long-enough-0123456789";

export interface TestApp {
  readonly origin: string;
  readonly database: string;
  readonly app: TingApp;
  readonly errors: unknown[];
  /** Closes the app and starts it again on the same port and database. */
  restart(changes?: Partial<TingAppOptions>): Promise<void>;
  stop(): Promise<void>;
}

/** `page` answers every path the app does not own. */
export async function startApp(
  daemon: TestDaemon,
  options: Partial<TingAppOptions> = {},
  page: (path: string) => { type: string; body: string } | undefined = () => undefined,
): Promise<TestApp> {
  const token = options.token ?? (await daemon.issueToken("app"));
  const dir = mkdtempSync(join(tmpdir(), "ting-app-test-"));
  const database = join(dir, "app.sqlite");
  const errors: unknown[] = [];
  let app: TingApp;
  const server: Server = createServer((req, res) => {
    void app.request(req, res).then((handled) => {
      if (handled) return;
      const found = page(req.url ?? "/");
      res.writeHead(found ? 200 : 404, { "content-type": found?.type ?? "text/plain" });
      res.end(found?.body);
    });
  });
  server.on("upgrade", (req, socket, head) => {
    if (!app.upgrade(req, socket, head)) socket.destroy();
  });
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  const origin = `http://localhost:${(server.address() as AddressInfo).port}`;
  const open = (changes: Partial<TingAppOptions> = {}) =>
    createTingApp({
      tingUrl: daemon.url,
      token,
      secret: SECRET,
      origin,
      database,
      name: "Test App",
      presenceGraceMs: 100,
      onError: (err) => errors.push(err),
      ...options,
      ...changes,
    });
  app = open();
  return {
    origin,
    database,
    errors,
    get app() {
      return app;
    },
    async restart(changes) {
      await app.close();
      app = open(changes);
    },
    async stop() {
      await app.close();
      server.closeAllConnections();
      await new Promise((done) => server.close(done));
      rmSync(dir, { recursive: true, force: true });
    },
  };
}

/** An actor outside the app, like an agent using the CLI. */
export async function agent(daemon: TestDaemon, name: string): Promise<TingClient> {
  const client = createClient({
    transport: signedTransport({
      url: daemon.url,
      token: await daemon.issueToken(name),
      identity: `agent:${name}`,
      keys: generateKeys(),
    }),
  });
  await client.me.update({ name });
  return client;
}

export async function until<T>(
  read: () => T | Promise<T>,
  ok: (value: T) => boolean,
  what: string,
  ms = 8_000,
): Promise<T> {
  const deadline = Date.now() + ms;
  for (;;) {
    const value = await read();
    if (ok(value)) return value;
    if (Date.now() > deadline) throw new Error(`Timed out waiting for ${what}: ${JSON.stringify(value)}`);
    await new Promise((done) => setTimeout(done, 40));
  }
}

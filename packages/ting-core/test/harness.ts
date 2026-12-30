import { spawn, type ChildProcess } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
// dist-test/harness.js -> packages/ting-core -> packages -> repo root
const repoRoot = resolve(here, "../../..");

function findTingdBinary(): string {
  const candidates = [
    process.env.TINGD_BIN,
    join(repoRoot, "target/debug/tingd"),
    join(repoRoot, "target/release/tingd"),
  ].filter((p): p is string => Boolean(p));

  for (const candidate of candidates) {
    if (existsSync(candidate)) {
      return candidate;
    }
  }
  throw new Error(
    `Could not find tingd binary (checked: ${candidates.join(", ")}). Run \`cargo build --locked --bin tingd\` first.`,
  );
}

function cleanEnv(extra: Record<string, string>): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (!key.startsWith("TING_") && value !== undefined) {
      env[key] = value;
    }
  }
  return { ...env, ...extra };
}

export interface TestDaemon {
  readonly url: string;
  readonly adminToken: string;
  readonly dataDir: string;
  readonly configDir: string;
  issueToken(label?: string): Promise<string>;
  revokeToken(token: string): Promise<void>;
  restart(signal?: NodeJS.Signals): Promise<void>;
  stop(): Promise<void>;
}

export async function startDaemon(prefix = "ting-core-test-"): Promise<TestDaemon> {
  // Clear inherited TING_* variables in this test process too so nothing can reach a remote server.
  for (const key of Object.keys(process.env)) {
    if (key.startsWith("TING_") && key !== "TINGD_BIN") {
      delete process.env[key];
    }
  }

  const bin = findTingdBinary();
  const rootDir = mkdtempSync(join(tmpdir(), prefix));
  const dataDir = join(rootDir, "data");
  const configDir = join(rootDir, "config");
  const adminToken = `adm-${randomBytes(16).toString("hex")}`;

  async function spawnTingd(listenAddr: string): Promise<{ child: ChildProcess; url: string }> {
    const proc: ChildProcess = spawn(bin, ["--listen", listenAddr, "--data-dir", dataDir], {
      env: cleanEnv({
        TING_ADMIN_TOKEN: adminToken,
        TING_CONFIG_DIR: configDir,
      }),
      stdio: ["ignore", "pipe", "pipe"],
    });

    let stderrBuf = "";
    const boundUrl = await new Promise<string>((resolveUrl, rejectUrl) => {
      const timeout = setTimeout(() => {
        rejectUrl(new Error(`Timed out waiting for tingd to listen. stderr:\n${stderrBuf}`));
      }, 10_000);

      proc.on("error", (err) => {
        clearTimeout(timeout);
        rejectUrl(err);
      });
      proc.on("exit", (code, signal) => {
        clearTimeout(timeout);
        rejectUrl(
          new Error(
            `tingd exited before listening (code=${code}, signal=${signal}). stderr:\n${stderrBuf}`,
          ),
        );
      });
      proc.stderr?.on("data", (chunk: Buffer) => {
        stderrBuf += chunk.toString("utf8");
        const match = /tingd listening on (http:\/\/127\.0\.0\.1:\d+)/.exec(stderrBuf);
        if (match?.[1]) {
          clearTimeout(timeout);
          resolveUrl(match[1]);
        }
      });
    });

    return { child: proc, url: boundUrl };
  }

  async function killProcess(proc: ChildProcess, signal: NodeJS.Signals): Promise<void> {
    if (proc.exitCode !== null || proc.signalCode !== null) return;
    await new Promise<void>((done) => {
      const force = setTimeout(() => {
        proc.kill("SIGKILL");
      }, 3_000);
      proc.once("exit", () => {
        clearTimeout(force);
        done();
      });
      proc.kill(signal);
    });
  }

  const initial = await spawnTingd("127.0.0.1:0");
  let child = initial.child;
  const url = initial.url;
  const hostPort = new URL(url).host;

  async function issueToken(label = "test-token"): Promise<string> {
    const res = await fetch(`${url}/v1/admin/tokens`, {
      method: "POST",
      headers: {
        authorization: `Bearer ${adminToken}`,
        "content-type": "application/json",
      },
      body: JSON.stringify({ label }),
    });
    const body = (await res.json()) as { token?: string; message?: string };
    if (!res.ok || typeof body.token !== "string") {
      throw new Error(`Failed to issue token (${res.status}): ${JSON.stringify(body)}`);
    }
    return body.token;
  }

  async function revokeToken(token: string): Promise<void> {
    const tokenId = token.split(".")[0];
    const res = await fetch(`${url}/v1/admin/tokens/${tokenId}`, {
      method: "DELETE",
      headers: {
        authorization: `Bearer ${adminToken}`,
      },
    });
    if (!res.ok) {
      const body = await res.text();
      throw new Error(`Failed to revoke token (${res.status}): ${body}`);
    }
  }

  async function restart(signal: NodeJS.Signals = "SIGKILL"): Promise<void> {
    await killProcess(child, signal);
    const respawned = await spawnTingd(hostPort);
    child = respawned.child;
  }

  let stopped = false;
  async function stop(): Promise<void> {
    if (stopped) return;
    stopped = true;
    await killProcess(child, "SIGTERM");
    rmSync(rootDir, { recursive: true, force: true });
  }

  return {
    url,
    adminToken,
    dataDir,
    configDir,
    issueToken,
    revokeToken,
    restart,
    stop,
  };
}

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

  const child: ChildProcess = spawn(bin, ["--listen", "127.0.0.1:0", "--data-dir", dataDir], {
    env: cleanEnv({
      TING_ADMIN_TOKEN: adminToken,
      TING_CONFIG_DIR: configDir,
    }),
    stdio: ["ignore", "pipe", "pipe"],
  });

  let stderrBuf = "";
  const url = await new Promise<string>((resolveUrl, rejectUrl) => {
    const timeout = setTimeout(() => {
      rejectUrl(new Error(`Timed out waiting for tingd to listen. stderr:\n${stderrBuf}`));
    }, 10_000);

    child.on("error", (err) => {
      clearTimeout(timeout);
      rejectUrl(err);
    });
    child.on("exit", (code, signal) => {
      clearTimeout(timeout);
      rejectUrl(
        new Error(
          `tingd exited before listening (code=${code}, signal=${signal}). stderr:\n${stderrBuf}`,
        ),
      );
    });
    child.stderr?.on("data", (chunk: Buffer) => {
      stderrBuf += chunk.toString("utf8");
      const match = /tingd listening on (http:\/\/127\.0\.0\.1:\d+)/.exec(stderrBuf);
      if (match?.[1]) {
        clearTimeout(timeout);
        resolveUrl(match[1]);
      }
    });
  });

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

  let stopped = false;
  async function stop(): Promise<void> {
    if (stopped) return;
    stopped = true;
    if (child.exitCode === null && child.signalCode === null) {
      await new Promise<void>((done) => {
        const force = setTimeout(() => {
          child.kill("SIGKILL");
        }, 3_000);
        child.once("exit", () => {
          clearTimeout(force);
          done();
        });
        child.kill("SIGTERM");
      });
    }
    rmSync(rootDir, { recursive: true, force: true });
  }

  return {
    url,
    adminToken,
    dataDir,
    configDir,
    issueToken,
    stop,
  };
}

import {
  createCipheriv,
  createDecipheriv,
  createHash,
  hkdfSync,
  randomBytes,
} from "node:crypto";
import { chmodSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";

export interface Account {
  id: string;
  name: string;
  identity: string;
  /** The ting actor, or null until enrollment succeeds. */
  actor: string | null;
}

export interface Passkey {
  id: string;
  account: string;
  publicKey: Uint8Array<ArrayBuffer>;
  counter: number;
  transports: string[];
  createdMs: number;
  lastUsedMs: number | null;
}

export interface Session {
  /** SHA-256 of the cookie value. The cookie itself is never stored. */
  hash: string;
  account: Account;
  expiresMs: number;
}

type Row = Record<string, string | number | bigint | Uint8Array | null>;

const SCHEMA = `
CREATE TABLE meta(key TEXT PRIMARY KEY, value BLOB NOT NULL) STRICT;
CREATE TABLE accounts(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, identity TEXT NOT NULL UNIQUE,
  keys BLOB NOT NULL, actor TEXT, created_ms INTEGER NOT NULL
) STRICT;
CREATE TABLE passkeys(
  id TEXT PRIMARY KEY, account TEXT NOT NULL REFERENCES accounts(id),
  public_key BLOB NOT NULL, counter INTEGER NOT NULL, transports TEXT NOT NULL,
  created_ms INTEGER NOT NULL, last_used_ms INTEGER
) STRICT;
CREATE INDEX passkeys_by_account ON passkeys(account);
CREATE TABLE sessions(
  hash TEXT PRIMARY KEY, account TEXT NOT NULL REFERENCES accounts(id),
  created_ms INTEGER NOT NULL, expires_ms INTEGER NOT NULL
) STRICT;
PRAGMA user_version = 1;
`;

export function hashToken(token: string): string {
  return createHash("sha256").update(token).digest("hex");
}

/** Accounts, passkeys and sessions in one SQLite file. Ting keys are encrypted at rest. */
export class Database {
  readonly #db: DatabaseSync;
  readonly #key: Buffer;

  constructor(path: string, secret: string) {
    this.#key = Buffer.from(hkdfSync("sha256", secret, "", "ting-app identity keys v1", 32));
    this.#db = new DatabaseSync(path);
    if (path !== ":memory:") chmodSync(path, 0o600);
    this.#db.exec("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;");
    try {
      const version = (this.#db.prepare("PRAGMA user_version").get() as Row).user_version;
      if (version === 0) {
        this.#transaction(() => {
          this.#db.exec(SCHEMA);
          this.#db
            .prepare("INSERT INTO meta VALUES('secret_check', ?)")
            .run(this.#seal(Buffer.from("ok"), "secret_check"));
        });
      } else if (version !== 1) {
        throw new Error(`${path} was written by a newer version of ting-app`);
      }
      const check = this.#db.prepare("SELECT value FROM meta WHERE key='secret_check'").get() as Row;
      try {
        this.#open(check.value as Uint8Array, "secret_check");
      } catch {
        throw new Error(`The secret does not match the one ${path} was created with`);
      }
    } catch (err) {
      this.#db.close();
      throw err;
    }
  }

  close(): void {
    this.#db.close();
  }

  createAccount(
    account: Omit<Account, "actor">,
    keys: Uint8Array,
    passkey: Omit<Passkey, "account" | "createdMs" | "lastUsedMs">,
  ): void {
    this.#transaction(() => {
      this.#db
        .prepare("INSERT INTO accounts VALUES(?,?,?,?,NULL,?)")
        .run(account.id, account.name, account.identity, this.#seal(keys, account.id), Date.now());
      this.addPasskey(account.id, passkey);
    });
  }

  setActor(account: string, actor: string): void {
    this.#db.prepare("UPDATE accounts SET actor=? WHERE id=?").run(actor, account);
  }

  account(id: string): Account | undefined {
    const row = this.#db
      .prepare("SELECT id,name,identity,actor FROM accounts WHERE id=?")
      .get(id) as Row | undefined;
    return row && toAccount(row);
  }

  keys(account: string): Uint8Array {
    const row = this.#db.prepare("SELECT keys FROM accounts WHERE id=?").get(account) as Row;
    return this.#open(row.keys as Uint8Array, account);
  }

  addPasskey(account: string, passkey: Omit<Passkey, "account" | "createdMs" | "lastUsedMs">): void {
    this.#db
      .prepare("INSERT INTO passkeys VALUES(?,?,?,?,?,?,NULL)")
      .run(
        passkey.id,
        account,
        passkey.publicKey,
        passkey.counter,
        JSON.stringify(passkey.transports),
        Date.now(),
      );
  }

  passkey(id: string): Passkey | undefined {
    const row = this.#db.prepare("SELECT * FROM passkeys WHERE id=?").get(id) as Row | undefined;
    return row && toPasskey(row);
  }

  passkeys(account: string): Passkey[] {
    const rows = this.#db
      .prepare("SELECT * FROM passkeys WHERE account=? ORDER BY created_ms, rowid")
      .all(account) as Row[];
    return rows.map(toPasskey);
  }

  usedPasskey(id: string, counter: number): void {
    this.#db
      .prepare("UPDATE passkeys SET counter=?, last_used_ms=? WHERE id=?")
      .run(counter, Date.now(), id);
  }

  /** Removes a passkey unless it is the account's last one. */
  removePasskey(account: string, id: string): "removed" | "missing" | "last" {
    return this.#transaction(() => {
      const all = this.passkeys(account);
      if (!all.some((p) => p.id === id)) return "missing";
      if (all.length === 1) return "last";
      this.#db.prepare("DELETE FROM passkeys WHERE id=?").run(id);
      return "removed";
    });
  }

  /** Returns the cookie value for a new session. */
  createSession(account: string, ttlMs: number): string {
    const token = randomBytes(32).toString("base64url");
    const now = Date.now();
    this.#db.prepare("DELETE FROM sessions WHERE expires_ms<=?").run(now);
    this.#db
      .prepare("INSERT INTO sessions VALUES(?,?,?,?)")
      .run(hashToken(token), account, now, now + ttlMs);
    return token;
  }

  session(token: string): Session | undefined {
    const row = this.#db
      .prepare(
        `SELECT s.hash,s.expires_ms,a.id,a.name,a.identity,a.actor
         FROM sessions s JOIN accounts a ON a.id=s.account WHERE s.hash=? AND s.expires_ms>?`,
      )
      .get(hashToken(token), Date.now()) as Row | undefined;
    return (
      row && {
        hash: row.hash as string,
        expiresMs: Number(row.expires_ms),
        account: toAccount(row),
      }
    );
  }

  deleteSession(hash: string): void {
    this.#db.prepare("DELETE FROM sessions WHERE hash=?").run(hash);
  }

  /** Returns the hashes of the sessions it ended. */
  deleteOtherSessions(account: string, keep: string): string[] {
    const rows = this.#db
      .prepare("DELETE FROM sessions WHERE account=? AND hash<>? RETURNING hash")
      .all(account, keep) as Row[];
    return rows.map((row) => row.hash as string);
  }

  #transaction<T>(run: () => T): T {
    this.#db.exec("BEGIN IMMEDIATE");
    try {
      const result = run();
      this.#db.exec("COMMIT");
      return result;
    } catch (err) {
      this.#db.exec("ROLLBACK");
      throw err;
    }
  }

  /** AES-256-GCM as nonce, tag, ciphertext. `context` binds the value to its row. */
  #seal(plain: Uint8Array, context: string): Uint8Array {
    const nonce = randomBytes(12);
    const cipher = createCipheriv("aes-256-gcm", this.#key, nonce).setAAD(Buffer.from(context));
    const body = Buffer.concat([cipher.update(plain), cipher.final()]);
    return Buffer.concat([nonce, cipher.getAuthTag(), body]);
  }

  #open(sealed: Uint8Array, context: string): Uint8Array {
    const bytes = Buffer.from(sealed);
    const decipher = createDecipheriv("aes-256-gcm", this.#key, bytes.subarray(0, 12))
      .setAAD(Buffer.from(context))
      .setAuthTag(bytes.subarray(12, 28));
    return new Uint8Array(Buffer.concat([decipher.update(bytes.subarray(28)), decipher.final()]));
  }
}

function toAccount(row: Row): Account {
  return {
    id: row.id as string,
    name: row.name as string,
    identity: row.identity as string,
    actor: row.actor as string | null,
  };
}

function toPasskey(row: Row): Passkey {
  return {
    id: row.id as string,
    account: row.account as string,
    publicKey: new Uint8Array(row.public_key as Uint8Array),
    counter: Number(row.counter),
    transports: JSON.parse(row.transports as string) as string[],
    createdMs: Number(row.created_ms),
    lastUsedMs: row.last_used_ms === null ? null : Number(row.last_used_ms),
  };
}

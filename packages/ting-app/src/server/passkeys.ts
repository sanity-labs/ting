import { randomBytes } from "node:crypto";
import {
  generateAuthenticationOptions,
  generateRegistrationOptions,
  verifyAuthenticationResponse,
  verifyRegistrationResponse,
} from "@simplewebauthn/server";
import type { Account, Database, Passkey } from "./database.js";
import { HttpError } from "./http.js";

const CEREMONY_TTL_MS = 5 * 60_000;
const MAX_CEREMONIES = 10_000;

type Ceremony = { challenge: string; expiresMs: number } & (
  | { kind: "register"; account: string; name: string }
  | { kind: "login" }
  | { kind: "add"; account: string }
);

type NewPasskey = Omit<Passkey, "account" | "createdMs" | "lastUsedMs">;

/** WebAuthn ceremonies. Challenges live in memory, work once and expire after five minutes. */
export class Passkeys {
  readonly #ceremonies = new Map<string, Ceremony>();
  readonly #rpID: string;

  constructor(
    private readonly db: Database,
    private readonly origin: string,
    private readonly appName: string,
  ) {
    this.#rpID = new URL(origin).hostname;
  }

  async registerOptions(name: string) {
    const account = `acc-${randomBytes(12).toString("hex")}`;
    const options = await this.#creationOptions(account, name, []);
    return {
      ceremony: this.#start({ kind: "register", challenge: options.challenge, account, name }),
      options,
    };
  }

  async addOptions(account: Account) {
    const options = await this.#creationOptions(
      account.id,
      account.name,
      this.db.passkeys(account.id),
    );
    return {
      ceremony: this.#start({ kind: "add", challenge: options.challenge, account: account.id }),
      options,
    };
  }

  async loginOptions() {
    const options = await generateAuthenticationOptions({
      rpID: this.#rpID,
      userVerification: "required",
    });
    return { ceremony: this.#start({ kind: "login", challenge: options.challenge }), options };
  }

  async verifyRegister(
    ceremonyId: unknown,
    response: unknown,
  ): Promise<{ account: string; name: string; passkey: NewPasskey }> {
    const ceremony = this.#take(ceremonyId, "register");
    const passkey = await this.#verifyCreation(ceremony.challenge, response);
    return { account: ceremony.account, name: ceremony.name, passkey };
  }

  async verifyAdd(account: Account, ceremonyId: unknown, response: unknown): Promise<void> {
    const ceremony = this.#take(ceremonyId, "add");
    if (ceremony.account !== account.id) throw rejected();
    const passkey = await this.#verifyCreation(ceremony.challenge, response);
    this.db.addPasskey(account.id, passkey);
  }

  /** Returns the ID of the account that owns the passkey. */
  async verifyLogin(ceremonyId: unknown, response: unknown): Promise<string> {
    const ceremony = this.#take(ceremonyId, "login");
    const id = (response as { id?: unknown } | null)?.id;
    const passkey = typeof id === "string" ? this.db.passkey(id) : undefined;
    if (passkey === undefined) {
      throw new HttpError(401, "unknown_passkey", "This passkey is not registered here");
    }
    const result = await verifyAuthenticationResponse({
      response: response as Parameters<typeof verifyAuthenticationResponse>[0]["response"],
      expectedChallenge: ceremony.challenge,
      expectedOrigin: this.origin,
      expectedRPID: this.#rpID,
      requireUserVerification: true,
      credential: passkey,
    }).catch((cause: unknown) => {
      throw rejected(cause);
    });
    if (!result.verified) throw rejected();
    this.db.usedPasskey(passkey.id, result.authenticationInfo.newCounter);
    return passkey.account;
  }

  #creationOptions(account: string, name: string, existing: Passkey[]) {
    return generateRegistrationOptions({
      rpName: this.appName,
      rpID: this.#rpID,
      userID: new TextEncoder().encode(account),
      userName: name,
      userDisplayName: name,
      attestationType: "none",
      excludeCredentials: existing.map(({ id, transports }) => ({ id, transports })),
      authenticatorSelection: { residentKey: "required", userVerification: "required" },
    });
  }

  async #verifyCreation(challenge: string, response: unknown): Promise<NewPasskey> {
    const typed = response as Parameters<typeof verifyRegistrationResponse>[0]["response"];
    const result = await verifyRegistrationResponse({
      response: typed,
      expectedChallenge: challenge,
      expectedOrigin: this.origin,
      expectedRPID: this.#rpID,
      requireUserVerification: true,
    }).catch((cause: unknown) => {
      throw rejected(cause);
    });
    if (!result.verified) throw rejected();
    const { credential } = result.registrationInfo;
    if (this.db.passkey(credential.id) !== undefined) {
      throw new HttpError(409, "conflict", "This passkey is already registered");
    }
    return {
      id: credential.id,
      publicKey: new Uint8Array(credential.publicKey),
      counter: credential.counter,
      transports: Array.isArray(credential.transports)
        ? credential.transports.filter((t) => typeof t === "string")
        : [],
    };
  }

  #start(ceremony: DistributiveOmit<Ceremony, "expiresMs">): string {
    const now = Date.now();
    // Insertion order is expiry order, so expired ceremonies are always first.
    for (const [id, old] of this.#ceremonies) {
      if (old.expiresMs > now && this.#ceremonies.size < MAX_CEREMONIES) break;
      this.#ceremonies.delete(id);
    }
    const id = randomBytes(24).toString("base64url");
    this.#ceremonies.set(id, { ...ceremony, expiresMs: now + CEREMONY_TTL_MS });
    return id;
  }

  #take<K extends Ceremony["kind"]>(id: unknown, kind: K): Extract<Ceremony, { kind: K }> {
    const ceremony = typeof id === "string" ? this.#ceremonies.get(id) : undefined;
    if (typeof id === "string") this.#ceremonies.delete(id);
    if (ceremony === undefined || ceremony.kind !== kind || ceremony.expiresMs <= Date.now()) {
      throw new HttpError(422, "ceremony_expired", "This passkey request has expired. Try again.");
    }
    return ceremony as Extract<Ceremony, { kind: K }>;
  }
}

type DistributiveOmit<T, K extends PropertyKey> = T extends unknown ? Omit<T, K> : never;

function rejected(cause?: unknown): HttpError {
  return new HttpError(401, "passkey_rejected", "The passkey could not be verified", { cause });
}

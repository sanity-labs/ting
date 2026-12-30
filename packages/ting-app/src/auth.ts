import { startAuthentication, startRegistration } from "@simplewebauthn/browser";
import {
  createClient,
  relayTransport,
  TingError,
  type TingClient,
  type Transport,
} from "ting-core";
import { createStore, type Readable } from "./store.js";

export interface User {
  /** The account in this app. */
  id: string;
  name: string;
  /** The person's ting actor, `iam-…`. */
  actor: string;
}

export interface PasskeyInfo {
  id: string;
  created_ms: number;
  last_used_ms: number | null;
}

export type AuthState =
  | { status: "loading" }
  | { status: "signed-out" }
  /** `client` acts as `user` and closes when their session ends. */
  | { status: "signed-in"; user: User; client: TingClient }
  /** The app server did not answer. Call `refresh` to try again. */
  | { status: "unavailable"; error: TingError };

export interface Auth extends Readable<AuthState> {
  /** Asks the server who is logged in. Runs once when created. */
  refresh(): Promise<AuthState>;
  /** Creates a passkey, an account and a ting actor, then logs in. */
  register(params: { name: string }): Promise<User>;
  /** Lets the person choose one of their passkeys and logs in. */
  login(): Promise<User>;
  logout(): Promise<void>;
  passkeys(): Promise<PasskeyInfo[]>;
  /** Adds a passkey to the logged-in account, for another device. */
  addPasskey(): Promise<PasskeyInfo[]>;
  removePasskey(id: string): Promise<PasskeyInfo[]>;
  /** Stops everything without logging out. */
  close(): void;
}

export interface AuthOptions {
  /** Where the server mounted ting-app. Default: `/ting`. */
  url?: string;
  /** Receives ting's own warnings, such as use of a deprecated slug. */
  onWarning?: (warning: string) => void;
}

const SESSION_ENDED = 4401;

export function createAuth(options: AuthOptions = {}): Auth {
  const base = (options.url ?? "/ting").replace(/\/+$/, "");
  const store = createStore<AuthState>({ status: "loading" });
  let closed = false;
  /** Increases whenever a newer answer about the session replaces older ones. */
  let version = 0;

  function set(next: AuthState): AuthState {
    version += 1;
    const old = store.state;
    if (old.status === "signed-in" && (next.status !== "signed-in" || next.client !== old.client)) {
      void old.client.close();
    }
    store.set(next);
    return next;
  }

  function signIn(user: User): User {
    if (closed) throw new TingError({ status: 0, code: "closed", message: "Auth is closed" });
    const client: TingClient = createClient({
      transport: watchSession(relayTransport({ url: `${base}/as/${user.id}` }), () => ended(client)),
      onWarning: options.onWarning,
    });
    set({ status: "signed-in", user, client });
    return user;
  }

  function ended(client: TingClient): void {
    const now = store.state;
    if (closed || now.status !== "signed-in" || now.client !== client) return;
    set({ status: "loading" });
    // Another tab may have logged in as someone else.
    void refresh();
  }

  async function refresh(): Promise<AuthState> {
    const started = version;
    let user: User | null;
    try {
      ({ user } = await call<{ user: User | null }>("GET", "auth/session"));
    } catch (error) {
      if (closed || version !== started || store.state.status === "signed-in") return store.state;
      return set({ status: "unavailable", error: error as TingError });
    }
    // A login or logout that finished meanwhile knows better.
    if (closed || version !== started) return store.state;
    const now = store.state;
    if (user === null) return set({ status: "signed-out" });
    if (now.status === "signed-in" && now.user.id === user.id) return now;
    signIn(user);
    return store.state;
  }

  async function call<T>(method: "GET" | "POST", path: string, body?: unknown): Promise<T> {
    const before = store.state;
    let response: Response;
    let result: unknown;
    try {
      response = await fetch(`${base}/${path}`, {
        method,
        ...(body !== undefined
          ? { body: JSON.stringify(body), headers: { "content-type": "application/json" } }
          : {}),
      });
      result = await response.json();
    } catch (cause) {
      throw new TingError({
        status: 0,
        code: "network",
        message: "The app server cannot be reached",
        cause,
      });
    }
    if (!response.ok) {
      const failure = result as { error: string; message: string };
      const error = new TingError({
        status: response.status,
        code: failure.error,
        message: failure.message,
      });
      if (error.code === "session_ended" && before.status === "signed-in") ended(before.client);
      throw error;
    }
    return result as T;
  }

  /** Gets options from the server, asks the browser for a passkey and sends back the answer. */
  async function ceremony<T>(
    path: string,
    body: unknown,
    prompt: (options: never) => Promise<unknown>,
  ): Promise<T> {
    const start = await call<{ ceremony: string; options: never }>("POST", `${path}/options`, body);
    let response: unknown;
    try {
      response = await prompt(start.options);
    } catch (cause) {
      throw passkeyError(cause);
    }
    return call<T>("POST", `${path}/verify`, { ceremony: start.ceremony, response });
  }

  /** Names the person this tab shows, so the server refuses if someone else has logged in since. */
  function mine(path: string): string {
    if (store.state.status !== "signed-in") {
      throw new TingError({ status: 401, code: "session_ended", message: "Log in to continue" });
    }
    return `as/${store.state.user.id}/${path}`;
  }

  const create = (optionsJSON: never) => startRegistration({ optionsJSON });

  void refresh();

  return {
    get state() {
      return store.state;
    },
    subscribe: store.subscribe,
    refresh,

    async register({ name }) {
      return signIn((await ceremony<{ user: User }>("auth/register", { name }, create)).user);
    },

    async login() {
      const prompt = (optionsJSON: never) => startAuthentication({ optionsJSON });
      return signIn((await ceremony<{ user: User }>("auth/login", {}, prompt)).user);
    },

    async logout() {
      await call("POST", "auth/logout", {});
      set({ status: "signed-out" });
    },

    async passkeys() {
      return (await call<{ passkeys: PasskeyInfo[] }>("GET", mine("passkeys"))).passkeys;
    },

    async addPasskey() {
      return (await ceremony<{ passkeys: PasskeyInfo[] }>(mine("passkeys"), {}, create)).passkeys;
    },

    async removePasskey(id) {
      return (await call<{ passkeys: PasskeyInfo[] }>("POST", mine("passkeys/remove"), { id })).passkeys;
    },

    close() {
      closed = true;
      if (store.state.status === "signed-in") void store.state.client.close();
    },
  };
}

/** Calls `ended` when the server says the session is over, on a request or a live socket. */
function watchSession(inner: Transport, ended: () => void): Transport {
  return {
    async request(req) {
      const response = await inner.request(req);
      if (
        response.status === 401 &&
        (response.body as { error?: unknown } | null)?.error === "session_ended"
      ) {
        ended();
      }
      return response;
    },
    async live(signal) {
      const socket = await inner.live(signal);
      socket.onClose((event) => {
        if (event.code === SESSION_ENDED) ended();
      });
      return socket;
    },
  };
}

function passkeyError(cause: unknown): TingError {
  const { name, code } = cause as { name?: string; code?: string };
  if (code === "ERROR_AUTHENTICATOR_PREVIOUSLY_REGISTERED") {
    return new TingError({
      status: 0,
      code: "passkey_exists",
      message: "This device already has a passkey for this account",
      cause,
    });
  }
  if (name === "NotAllowedError" || name === "AbortError") {
    // Browsers do not say whether the person canceled, waited too long or had no passkey.
    return new TingError({
      status: 0,
      code: "passkey_canceled",
      message: "No passkey was used",
      cause,
    });
  }
  return new TingError({
    status: 0,
    code: "passkey_failed",
    message: cause instanceof Error ? cause.message : "The browser could not use a passkey",
    cause,
  });
}

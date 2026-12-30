import {
  createHash,
  createPrivateKey,
  createPublicKey,
  randomBytes,
  sign,
  type KeyObject,
} from "node:crypto";
import { TingError, abortError, networkError } from "./error.js";
import {
  buildTarget,
  isAbortFailure,
  normalizeBaseUrl,
  normalizeHeaders,
  openWebSocket,
  parseResponseBody,
} from "./http.js";
import type { LiveSocket, TingRequest, TingResponse, Transport } from "./transport.js";

const ED25519_PKCS8_PREFIX = Buffer.from("302e020100300506032b657004220420", "hex");
const X25519_PKCS8_PREFIX = Buffer.from("302e020100300506032b656e04220420", "hex");
const EMPTY_BYTES = Buffer.alloc(0);

const SIGNED_HEADERS = [
  "authorization",
  "x-ting-identity",
  "x-ting-session",
  "x-ting-harness",
  "x-ting-external",
  "x-ting-lease",
  "idempotency-key",
  "range",
  "upload-offset",
  "if-match",
  "if-none-match",
  "x-ting-keys",
  "content-digest",
] as const;

export function generateKeys(): Uint8Array {
  return new Uint8Array(randomBytes(64));
}

interface ParsedKeyPair {
  signingKey: KeyObject;
  publicHeader: string;
}

function parseKeys(keys: Uint8Array): ParsedKeyPair {
  if (keys.byteLength !== 64) {
    throw new RangeError(`Ting keys must be 64 bytes (got ${keys.byteLength})`);
  }
  const seed = Buffer.from(keys.buffer, keys.byteOffset, 32);
  const encSeed = Buffer.from(keys.buffer, keys.byteOffset + 32, 32);

  const signingKey = createPrivateKey({
    format: "der",
    type: "pkcs8",
    key: Buffer.concat([ED25519_PKCS8_PREFIX, seed]),
  });
  const encryptionKey = createPrivateKey({
    format: "der",
    type: "pkcs8",
    key: Buffer.concat([X25519_PKCS8_PREFIX, encSeed]),
  });

  const edPub = createPublicKey(signingKey)
    .export({ format: "der", type: "spki" })
    .subarray(-32)
    .toString("base64");
  const xPub = createPublicKey(encryptionKey)
    .export({ format: "der", type: "spki" })
    .subarray(-32)
    .toString("base64");

  return {
    signingKey,
    publicHeader: `${edPub} ${xPub}`,
  };
}

function signProof(
  pair: ParsedKeyPair,
  method: string,
  fullUrl: string,
  headers: Record<string, string>,
  body: Buffer,
): Record<string, string> {
  const parsed = new URL(fullUrl);
  const authority = parsed.host.toLowerCase();
  const target = `${parsed.pathname}${parsed.search}`;

  const proof: Record<string, string> = {
    "x-ting-keys": pair.publicHeader,
  };

  const isRawUploadPatch =
    method === "PATCH" &&
    parsed.pathname.endsWith("/data") &&
    parsed.pathname.includes("/transfers/");
  if (!isRawUploadPatch) {
    const digest = createHash("sha256").update(body).digest("base64");
    proof["content-digest"] = `sha-256=:${digest}:`;
  }

  const all: Record<string, string> = { ...headers, ...proof };
  const components: [string, string][] = [
    ["@method", method],
    ["@authority", authority],
    ["@request-target", target],
  ];

  for (const name of SIGNED_HEADERS) {
    const value = all[name];
    if (value !== undefined) {
      components.push([name, value]);
    }
  }

  const names = components.map(([name]) => `"${name}"`).join(" ");
  const created = Math.floor(Date.now() / 1000);
  const nonce = randomBytes(16).toString("hex");
  const params = `(${names});created=${created};nonce="${nonce}";alg="ed25519";tag="ting-v1"`;

  const lines = components.map(([name, value]) => `"${name}": ${value}`);
  lines.push(`"@signature-params": ${params}`);
  const base = lines.join("\n");

  const signature = sign(null, Buffer.from(base, "utf8"), pair.signingKey).toString("base64");

  proof["signature-input"] = `ting=${params}`;
  proof.signature = `ting=:${signature}:`;
  return proof;
}

export interface SignedTransportOptions {
  url: string;
  token: string;
  identity?: string;
  keys?: Uint8Array;
  fetch?: typeof globalThis.fetch;
  WebSocket?: typeof globalThis.WebSocket;
}

const VISIBLE_ASCII_RE = /^[\x21-\x7e]+$/;

function validateToken(token: string): void {
  if (typeof token !== "string" || !VISIBLE_ASCII_RE.test(token)) {
    throw new RangeError("Ting token must be non-empty visible ASCII without whitespace");
  }
}

function validateIdentity(identity: string): void {
  if (
    typeof identity !== "string" ||
    identity === "*" ||
    identity.length > 1024 ||
    !VISIBLE_ASCII_RE.test(identity)
  ) {
    throw new RangeError(
      "Ting identity must be 1–1024 visible ASCII characters other than *",
    );
  }
}

export function signedTransport(options: SignedTransportOptions): Transport {
  const baseUrl = normalizeBaseUrl(options.url);
  const parsedBase = new URL(baseUrl);
  if (parsedBase.protocol !== "http:" && parsedBase.protocol !== "https:") {
    throw new Error(`signedTransport requires an http:// or https:// URL (got "${options.url}")`);
  }

  validateToken(options.token);
  if (options.identity !== undefined) {
    validateIdentity(options.identity);
  }

  const pair = options.keys !== undefined ? parseKeys(options.keys) : undefined;
  const fetchImpl = options.fetch ?? globalThis.fetch;
  const authHeader = `Bearer ${options.token}`;

  return {
    async request(req: TingRequest): Promise<TingResponse> {
      if (req.signal?.aborted) {
        throw abortError(req.signal.reason);
      }

      const target = buildTarget(req.path, req.query);
      const url = `${baseUrl}${target}`;

      const baseHeaders: Record<string, string> = {
        authorization: authHeader,
      };
      if (options.identity !== undefined) {
        baseHeaders["x-ting-identity"] = options.identity;
      }

      const headers = normalizeHeaders(baseHeaders, req.headers);

      let payload: BodyInit | undefined;
      let bodyBytes: Buffer = EMPTY_BYTES;
      if (req.body instanceof Uint8Array) {
        bodyBytes = Buffer.from(req.body.buffer, req.body.byteOffset, req.body.byteLength);
        const copy = new Uint8Array(req.body.byteLength);
        copy.set(req.body);
        payload = copy;
        if (!("content-type" in headers)) {
          headers["content-type"] = "application/octet-stream";
        }
      } else if (req.body !== undefined) {
        try {
          payload = JSON.stringify(req.body);
        } catch (err) {
          throw new TingError({
            status: 422,
            code: "invalid_input",
            message: err instanceof Error ? err.message : "Request body is not JSON-serializable",
            cause: err,
          });
        }
        if (payload === undefined) {
          throw new TingError({
            status: 422,
            code: "invalid_input",
            message: "Request body is not JSON-serializable",
          });
        }
        bodyBytes = Buffer.from(payload, "utf8");
        if (!("content-type" in headers)) {
          headers["content-type"] = "application/json";
        }
      }

      if (pair !== undefined) {
        Object.assign(headers, signProof(pair, req.method, url, headers, bodyBytes));
      }

      const init: RequestInit = {
        method: req.method,
        headers,
        signal: req.signal,
      };
      if (payload !== undefined) {
        init.body = payload;
      }

      try {
        const res = await fetchImpl(url, init);
        const body = await parseResponseBody(res, req.responseType);
        return { status: res.status, headers: res.headers, body };
      } catch (err) {
        if (isAbortFailure(err, req.signal)) {
          throw abortError(req.signal?.reason ?? err);
        }
        throw networkError(err);
      }
    },

    live(signal?: AbortSignal): Promise<LiveSocket> {
      const httpLiveUrl = `${baseUrl}/v1/live`;
      const wsLiveUrl = httpLiveUrl.replace(/^http/i, "ws");

      return openWebSocket(wsLiveUrl, {
        WebSocket: options.WebSocket,
        signal,
        onOpen(ws) {
          const authHeaders: Record<string, string> = {
            authorization: authHeader,
          };
          if (options.identity !== undefined) {
            authHeaders["x-ting-identity"] = options.identity;
          }

          const login: Record<string, unknown> = {
            token: options.token,
          };
          if (options.identity !== undefined) {
            login.identity = options.identity;
          }
          if (pair !== undefined) {
            login.proof = signProof(pair, "GET", httpLiveUrl, authHeaders, EMPTY_BYTES);
          }
          ws.send(JSON.stringify(login));
        },
      });
    },
  };
}

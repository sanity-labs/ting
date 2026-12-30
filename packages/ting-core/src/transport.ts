import { TingError, abortError, networkError } from "./error.js";
import {
  buildTarget,
  isAbortFailure,
  normalizeBaseUrl,
  normalizeHeaders,
  openWebSocket,
  parseResponseBody,
  resolveLiveWsUrl,
  type QueryParams,
} from "./http.js";

export type HttpMethod = "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD";

export interface TingRequest {
  method: HttpMethod;
  path: string;
  query?: QueryParams;
  body?: unknown;
  headers?: Record<string, string>;
  responseType?: "json" | "bytes";
  signal?: AbortSignal;
}

export interface TingResponse {
  status: number;
  headers: Headers;
  body: unknown;
}

export interface LiveSocketCloseEvent {
  code: number;
  reason: string;
}

export interface LiveSocket {
  send(frame: unknown): void;
  close(code?: number, reason?: string): void;
  onMessage(listener: (frame: unknown) => void): () => void;
  onClose(listener: (event: LiveSocketCloseEvent) => void): () => void;
  readonly readyState: "open" | "closing" | "closed";
}

export interface Transport {
  request(req: TingRequest): Promise<TingResponse>;
  live(signal?: AbortSignal): Promise<LiveSocket>;
}

export interface RelayTransportOptions {
  url: string;
  headers?: Record<string, string>;
  credentials?: RequestCredentials;
  fetch?: typeof globalThis.fetch;
  WebSocket?: typeof globalThis.WebSocket;
}

export function relayTransport(options: RelayTransportOptions): Transport {
  const baseUrl = normalizeBaseUrl(options.url);
  const defaultHeaders = normalizeHeaders(options.headers);
  const fetchImpl = options.fetch ?? globalThis.fetch;

  return {
    async request(req: TingRequest): Promise<TingResponse> {
      if (req.signal?.aborted) {
        throw abortError(req.signal.reason);
      }

      const target = buildTarget(req.path, req.query);
      const url = `${baseUrl}${target}`;
      const headers = normalizeHeaders(defaultHeaders, req.headers);

      let payload: BodyInit | undefined;
      if (req.body instanceof Uint8Array) {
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
        if (!("content-type" in headers)) {
          headers["content-type"] = "application/json";
        }
      }

      const init: RequestInit = {
        method: req.method,
        headers,
        signal: req.signal,
      };
      if (payload !== undefined) {
        init.body = payload;
      }
      if (options.credentials !== undefined) {
        init.credentials = options.credentials;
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

    async live(signal?: AbortSignal): Promise<LiveSocket> {
      const wsUrl = resolveLiveWsUrl(baseUrl);
      return openWebSocket(wsUrl, {
        WebSocket: options.WebSocket,
        signal,
      });
    },
  };
}

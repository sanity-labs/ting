import { abortError, networkError } from "./error.js";
import type { LiveSocket, LiveSocketCloseEvent } from "./transport.js";

export type QueryParams = Record<string, string | number | boolean | undefined>;

export function normalizeBaseUrl(url: string): string {
  return url.replace(/\/+$/, "");
}

export function normalizeV1Path(path: string): string {
  const trimmed = path.replace(/^\/+/, "");
  return trimmed.startsWith("v1/") ? `/${trimmed}` : `/v1/${trimmed}`;
}

export function buildTarget(path: string, query?: QueryParams): string {
  const qIndex = path.indexOf("?");
  const rawPath = qIndex === -1 ? path : path.slice(0, qIndex);
  const existingSearch = qIndex === -1 ? "" : path.slice(qIndex + 1);
  const normalizedPath = normalizeV1Path(rawPath);

  const params = new URLSearchParams(existingSearch);
  if (query !== undefined) {
    for (const [key, value] of Object.entries(query)) {
      if (value !== undefined) {
        params.set(key, String(value));
      }
    }
  }
  const search = params.toString();
  return search.length > 0 ? `${normalizedPath}?${search}` : normalizedPath;
}

export function normalizeHeaders(
  ...sources: (Record<string, string> | undefined)[]
): Record<string, string> {
  const out: Record<string, string> = {};
  for (const source of sources) {
    if (source === undefined) continue;
    for (const [key, value] of Object.entries(source)) {
      out[key.toLowerCase()] = value;
    }
  }
  return out;
}

export function resolveLiveWsUrl(baseUrl: string): string {
  const normalized = normalizeBaseUrl(baseUrl);
  if (/^(https?|wss?):\/\//i.test(normalized)) {
    return `${normalized.replace(/^http/i, "ws")}/v1/live`;
  }
  const origin =
    typeof globalThis.location?.href === "string" ? globalThis.location.href : undefined;
  if (origin === undefined) {
    throw new Error(`Cannot resolve relative WebSocket URL "${baseUrl}" without globalThis.location`);
  }
  const resolved = new URL(`${normalized}/v1/live`, origin);
  resolved.protocol = resolved.protocol === "https:" ? "wss:" : "ws:";
  return resolved.href;
}

export function randomId(): string {
  const c = globalThis.crypto;
  if (typeof c?.randomUUID === "function") {
    return c.randomUUID();
  }
  const bytes = new Uint8Array(16);
  c.getRandomValues(bytes);
  let hex = "";
  for (const b of bytes) {
    hex += b.toString(16).padStart(2, "0");
  }
  return hex;
}

export async function parseResponseBody(
  res: Response,
  responseType: "json" | "bytes" = "json",
): Promise<unknown> {
  if (res.status === 304 || res.status === 204) {
    return null;
  }
  if (responseType === "bytes" && res.status >= 200 && res.status < 300) {
    return new Uint8Array(await res.arrayBuffer());
  }
  const text = await res.text();
  if (text.length === 0) return null;
  try {
    return JSON.parse(text);
  } catch {
    return text;
  }
}

export function isAbortFailure(err: unknown, signal?: AbortSignal): boolean {
  if (signal?.aborted) return true;
  return err instanceof DOMException && err.name === "AbortError";
}

export interface OpenWebSocketOptions {
  WebSocket?: typeof globalThis.WebSocket;
  signal?: AbortSignal;
  onOpen?: (ws: WebSocket) => void | Promise<void>;
}

export function openWebSocket(url: string, options: OpenWebSocketOptions = {}): Promise<LiveSocket> {
  const { signal, onOpen } = options;
  if (signal?.aborted) {
    return Promise.reject(abortError(signal.reason));
  }

  const WS = options.WebSocket ?? globalThis.WebSocket;
  if (typeof WS !== "function") {
    return Promise.reject(
      networkError(new Error("WebSocket is not available in this runtime")),
    );
  }

  return new Promise<LiveSocket>((resolve, reject) => {
    const ws = new WS(url);
    const messageListeners = new Set<(frame: unknown) => void>();
    const closeListeners = new Set<(event: LiveSocketCloseEvent) => void>();
    const buffered: unknown[] = [];
    let settled = false;
    let closedEvent: LiveSocketCloseEvent | null = null;
    let state: "open" | "closing" | "closed" = "open";

    const cleanupSignal = () => {
      if (signal !== undefined) {
        signal.removeEventListener("abort", handleAbort);
      }
    };

    const handleAbort = () => {
      if (settled) return;
      settled = true;
      state = "closed";
      cleanupSignal();
      try {
        ws.close(1000, "aborted");
      } catch {
        // ignore close errors during abort
      }
      reject(abortError(signal?.reason));
    };

    if (signal !== undefined) {
      signal.addEventListener("abort", handleAbort, { once: true });
    }

    const handleMessage = (event: MessageEvent) => {
      let frame: unknown;
      if (typeof event.data === "string") {
        try {
          frame = JSON.parse(event.data);
        } catch {
          frame = event.data;
        }
      } else {
        frame = event.data;
      }
      if (messageListeners.size === 0) {
        buffered.push(frame);
        return;
      }
      for (const listener of [...messageListeners]) {
        try {
          listener(frame);
        } catch {
          // Isolate throwing listeners from other subscribers.
        }
      }
    };

    const handleClose = (event: CloseEvent) => {
      state = "closed";
      const info: LiveSocketCloseEvent = {
        code: typeof event.code === "number" ? event.code : 1006,
        reason: typeof event.reason === "string" ? event.reason : "",
      };
      closedEvent = info;
      if (!settled) {
        settled = true;
        cleanupSignal();
        reject(networkError(new Error(`WebSocket closed before open (${info.code})`)));
        return;
      }
      for (const listener of [...closeListeners]) {
        try {
          listener(info);
        } catch {
          // Isolate throwing listeners.
        }
      }
    };

    const handleError = () => {
      if (!settled) {
        settled = true;
        state = "closed";
        cleanupSignal();
        try {
          ws.close();
        } catch {
          // ignore
        }
        reject(networkError(new Error("WebSocket connection failed")));
      }
    };

    ws.addEventListener("message", handleMessage);
    ws.addEventListener("close", handleClose);
    ws.addEventListener("error", handleError);

    ws.addEventListener(
      "open",
      () => {
        if (settled) return;
        Promise.resolve()
          .then(() => onOpen?.(ws))
          .then(
            () => {
              if (settled) return;
              settled = true;
              cleanupSignal();
              const socket: LiveSocket = {
                send(frame: unknown) {
                  ws.send(JSON.stringify(frame));
                },
                close(code?: number, reason?: string) {
                  if (state === "closed") return;
                  state = "closing";
                  ws.close(code, reason);
                },
                onMessage(listener: (frame: unknown) => void) {
                  messageListeners.add(listener);
                  if (buffered.length > 0) {
                    const pending = buffered.splice(0, buffered.length);
                    for (const item of pending) {
                      try {
                        listener(item);
                      } catch {
                        // Isolate throwing listeners.
                      }
                    }
                  }
                  return () => {
                    messageListeners.delete(listener);
                  };
                },
                onClose(listener: (event: LiveSocketCloseEvent) => void) {
                  if (closedEvent !== null) {
                    try {
                      listener(closedEvent);
                    } catch {
                      // Isolate throwing listeners.
                    }
                    return () => {};
                  }
                  closeListeners.add(listener);
                  return () => {
                    closeListeners.delete(listener);
                  };
                },
                get readyState() {
                  return state;
                },
              };
              resolve(socket);
            },
            (err) => {
              if (settled) return;
              settled = true;
              state = "closed";
              cleanupSignal();
              try {
                ws.close(1000, "auth_error");
              } catch {
                // ignore
              }
              reject(err);
            },
          );
      },
      { once: true },
    );
  });
}

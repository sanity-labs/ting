import { TingError, networkError } from "./error.js";
import type { LiveSocket, Transport } from "./transport.js";
import type {
  EventsQuery,
  FeedQuery,
  HistoryQuery,
  MessagesQuery,
  QueryResult,
  QueryRow,
  RequestOptions,
  TingQuery,
} from "./types.js";

export type LiveViewStatus = "connecting" | "live" | "reconnecting" | "closed";

export type StreamQuery = MessagesQuery | EventsQuery | HistoryQuery | FeedQuery;
export type StateQuery = Exclude<TingQuery, StreamQuery>;

export interface LiveStateView<Row> {
  readonly rows: readonly Row[];
  readonly status: LiveViewStatus;
  readonly error: TingError | null;
  readonly more: boolean;
  subscribe(listener: () => void): () => void;
}

export interface LiveStreamView<Row> extends LiveStateView<Row> {
  readonly through: number | null;
  loadOlder(options?: RequestOptions): Promise<void>;
}

export type LiveView<Q extends TingQuery> = Q extends StreamQuery
  ? LiveStreamView<QueryRow<Q>>
  : LiveStateView<QueryRow<Q>>;

export interface LiveOptions {
  /** Delay in ms before closing a view after its last subscriber leaves. Default: 3_000. */
  closeDelayMs?: number;
  /** Base reconnect backoff delay in ms. Default: 500. */
  reconnectBaseMs?: number;
  /** Maximum reconnect backoff delay in ms. Default: 30_000. */
  reconnectMaxMs?: number;
  /**
   * Idle time in ms before sending a lightweight liveness probe on an idle socket.
   * Default: 30_000. Set to 0 to disable idle probes.
   */
  heartbeatIntervalMs?: number;
  /** Time in ms to wait for a response to a liveness probe before reconnecting. Default: 10_000. */
  heartbeatTimeoutMs?: number;
}

export interface LiveScheduler {
  now(): number;
  random(): number;
  setTimeout(fn: () => void, ms: number): unknown;
  clearTimeout(handle: unknown): void;
  queueMicrotask(fn: () => void): void;
}

export interface CreateLiveManagerOptions {
  transport: Transport;
  query: <Q extends TingQuery>(
    q: Q,
    options?: RequestOptions,
  ) => Promise<QueryResult<QueryRow<Q>>>;
  options?: LiveOptions;
  scheduler?: LiveScheduler;
}

export const MAX_LIVE_VIEWS = 64;
export const MAX_INCOMING_FRAME_BYTES = 128 * 1024;

const DEFAULT_CLOSE_DELAY_MS = 3_000;
const DEFAULT_RECONNECT_BASE_MS = 500;
const DEFAULT_RECONNECT_MAX_MS = 30_000;
const DEFAULT_HEARTBEAT_INTERVAL_MS = 30_000;
const DEFAULT_HEARTBEAT_TIMEOUT_MS = 10_000;

const HEARTBEAT_ERROR_MESSAGE = "Send replace or open/close";
const TEXT_ENCODER = new TextEncoder();

const DEFAULT_SCHEDULER: LiveScheduler = {
  now: () => Date.now(),
  random: () => Math.random(),
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
  queueMicrotask: (fn) => queueMicrotask(fn),
};

const EMPTY_ROWS: readonly never[] = Object.freeze([]);

function utf8ByteLength(text: string): number {
  return TEXT_ENCODER.encode(text).length;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function isStreamQuery(query: TingQuery): query is StreamQuery {
  return (
    query.type === "messages" ||
    query.type === "events" ||
    query.type === "history" ||
    query.type === "feed"
  );
}

function sanitizeValue(value: unknown): unknown {
  if (Array.isArray(value)) {
    return value.map(sanitizeValue);
  }
  if (isRecord(value)) {
    const out: Record<string, unknown> = {};
    for (const key of Object.keys(value).sort()) {
      const v = value[key];
      if (v !== undefined) {
        out[key] = sanitizeValue(v);
      }
    }
    return out;
  }
  return value;
}

export function sanitizeQuery<Q extends TingQuery>(query: Q): Q {
  const cleaned = sanitizeValue(query) as Record<string, unknown>;
  if (
    (cleaned.type === "resource" || cleaned.type === "resources") &&
    Array.isArray(cleaned.include)
  ) {
    const unique = Array.from(new Set(cleaned.include.map((item) => String(item)))).sort();
    cleaned.include = unique;
  }
  return cleaned as unknown as Q;
}

export function canonicalQueryKey(query: TingQuery): string {
  return JSON.stringify(sanitizeQuery(query));
}

function deepEqual(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true;
  if (typeof a !== typeof b || a === null || b === null || typeof a !== "object") {
    return false;
  }
  if (Array.isArray(a)) {
    if (!Array.isArray(b) || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i += 1) {
      if (!deepEqual(a[i], b[i])) return false;
    }
    return true;
  }
  if (Array.isArray(b)) return false;
  const objA = a as Record<string, unknown>;
  const objB = b as Record<string, unknown>;
  const keysA = Object.keys(objA);
  const keysB = Object.keys(objB);
  if (keysA.length !== keysB.length) return false;
  for (const key of keysA) {
    if (!Object.prototype.hasOwnProperty.call(objB, key)) return false;
    if (!deepEqual(objA[key], objB[key])) return false;
  }
  return true;
}

function statusForLiveErrorCode(code: string): number {
  switch (code) {
    case "unauthorized":
      return 401;
    case "forbidden":
    case "identity_proof":
      return 403;
    case "not_found":
      return 404;
    case "conflict":
      return 409;
    case "identity_closed":
      return 410;
    case "payload_too_large":
      return 413;
    case "invalid_input":
      return 422;
    case "busy":
      return 429;
    case "unavailable":
      return 503;
    default:
      return 500;
  }
}

function isAuthErrorCode(code: string): boolean {
  return code === "unauthorized" || code === "identity_proof" || code === "identity_closed";
}

function isTemporaryErrorCode(code: string): boolean {
  return code === "unavailable" || code === "busy" || code === "network";
}

function isFatalSizeLimitError(code: string, message: string): boolean {
  return code === "invalid_input" && /\b(?:32|64)\s*MiB\b/i.test(message);
}

function liveFrameError(code: string, message: string): TingError {
  return new TingError({
    status: statusForLiveErrorCode(code),
    code,
    message: message.length > 0 ? message : code,
  });
}

function stateRowId(row: unknown): string | undefined {
  if (isRecord(row) && typeof row.id === "string") {
    return row.id;
  }
  return undefined;
}

function streamRowPosition(type: StreamQuery["type"], row: unknown): number {
  if (!isRecord(row)) return 0;
  if (type === "history") {
    return typeof row.version === "number" ? row.version : 0;
  }
  if (type === "feed") {
    return typeof row.ordinal === "number" ? row.ordinal : 0;
  }
  return typeof row.seq === "number" ? row.seq : 0;
}

function streamRowKey(
  type: StreamQuery["type"],
  row: unknown,
  fallbackTing?: string,
): string {
  const pos = streamRowPosition(type, row);
  if (type === "feed") {
    return String(pos);
  }
  const rowTing = isRecord(row) && typeof row.ting === "string" ? row.ting : undefined;
  const ting = rowTing ?? fallbackTing ?? "";
  return `${ting}:${pos}`;
}

function queryGroupHint(query: TingQuery, resolvedTing?: string): string {
  if (query.type === "tings" || query.type === "actors") return "registry";
  if (query.type === "feed") return "feed";
  if (resolvedTing !== undefined) return resolvedTing;
  const ting = (query as { ting?: string }).ting;
  return ting ?? "";
}

interface PendingEdit {
  generation: number;
  kind: "replace" | "open";
  opened: string[];
  closed: string[];
}

interface InternalView {
  readonly key: string;
  readonly query: TingQuery;
  readonly isStream: boolean;
  wireId: string | null;
  sentOnWire: boolean;
  lifecycle: "idle" | "active" | "closed";
  status: LiveViewStatus;
  error: TingError | null;
  rows: readonly unknown[];
  more: boolean;
  through: number | null;
  resolvedTing: string | undefined;
  hasSynced: boolean;
  subscribers: Set<() => void>;
  closeTimer: unknown;
  reopenTimer: unknown;
  reopenAttempts: number;
  loadOlderInFlight: Promise<void> | null;
  readonly handle: LiveStateView<unknown> | LiveStreamView<unknown>;
}

export function createLiveManager(config: CreateLiveManagerOptions): {
  live<Q extends TingQuery>(query: Q): LiveView<Q>;
} {
  const { transport, query: runHttpQuery } = config;
  const scheduler = config.scheduler ?? DEFAULT_SCHEDULER;
  const closeDelayMs = Math.max(0, config.options?.closeDelayMs ?? DEFAULT_CLOSE_DELAY_MS);
  const reconnectBaseMs = Math.max(1, config.options?.reconnectBaseMs ?? DEFAULT_RECONNECT_BASE_MS);
  const reconnectMaxMs = Math.max(
    reconnectBaseMs,
    config.options?.reconnectMaxMs ?? DEFAULT_RECONNECT_MAX_MS,
  );
  const heartbeatIntervalMs = Math.max(
    0,
    config.options?.heartbeatIntervalMs ?? DEFAULT_HEARTBEAT_INTERVAL_MS,
  );
  const heartbeatTimeoutMs = Math.max(
    1,
    config.options?.heartbeatTimeoutMs ?? DEFAULT_HEARTBEAT_TIMEOUT_MS,
  );

  // Strong references to currently open (active or close-delay) views, keyed by canonical query key.
  const activeByKey = new Map<string, InternalView>();
  // Weak references to created-but-not-yet-subscribed views so equal queries share one handle without leaking.
  const idleByKey = new Map<string, WeakRef<InternalView>>();
  // Active views indexed by their current wire ID.
  const viewsByWireId = new Map<string, InternalView>();

  let nextWireSeq = 0;
  let generation = 0;

  let socketState: "idle" | "connecting" | "open" | "waiting_reconnect" = "idle";
  let activeSocket: LiveSocket | null = null;
  let connectAbort: AbortController | null = null;
  let reconnectTimer: unknown = null;
  let reconnectAttempts = 0;
  let idleTimer: unknown = null;
  let heartbeatTimeoutTimer: unknown = null;
  let pendingHeartbeats = 0;
  let socketReceivedBatch = false;
  let lastTopLevelError: TingError | null = null;

  let pendingEdits: PendingEdit[] = [];
  let queuedOpenIds = new Set<string>();
  let queuedCloseIds = new Set<string>();
  let editFlushScheduled = false;

  function allocateWireId(): string {
    nextWireSeq += 1;
    return `v${nextWireSeq}`;
  }

  function clearTimer(handle: unknown): null {
    if (handle !== null && handle !== undefined) {
      scheduler.clearTimeout(handle);
    }
    return null;
  }

  function clearSocketTimers(): void {
    idleTimer = clearTimer(idleTimer);
    heartbeatTimeoutTimer = clearTimer(heartbeatTimeoutTimer);
    pendingHeartbeats = 0;
  }

  function resetIdleTimer(socket: LiveSocket): void {
    idleTimer = clearTimer(idleTimer);
    if (heartbeatIntervalMs <= 0) return;
    if (socket !== activeSocket || socketState !== "open") return;
    idleTimer = scheduler.setTimeout(() => {
      idleTimer = null;
      if (socket !== activeSocket || socketState !== "open") return;
      sendHeartbeatProbe(socket);
    }, heartbeatIntervalMs);
  }

  function sendHeartbeatProbe(socket: LiveSocket): void {
    if (socket !== activeSocket || socketState !== "open") return;
    try {
      // tingd's /v1/live does not emit WebSocket pings and browsers cannot send
      // control Ping frames. Sending `{}` triggers a deterministic, side-effect-free
      // invalid_input reply without mutating views or counting against the 64-view limit.
      pendingHeartbeats += 1;
      socket.send({});
    } catch (err) {
      handleSocketDisconnect(socket, networkError(err));
      return;
    }

    heartbeatTimeoutTimer = clearTimer(heartbeatTimeoutTimer);
    heartbeatTimeoutTimer = scheduler.setTimeout(() => {
      heartbeatTimeoutTimer = null;
      if (socket !== activeSocket || socketState !== "open") return;
      const err = networkError(new Error("Live socket liveness probe timed out"));
      handleSocketDisconnect(socket, err);
    }, heartbeatTimeoutMs);
  }

  function notifyViews(views: InternalView[]): void {
    const notified = new Set<() => void>();
    const snapshots: { view: InternalView; listeners: (() => void)[] }[] = [];
    for (const view of views) {
      if (view.subscribers.size > 0) {
        snapshots.push({ view, listeners: [...view.subscribers] });
      }
    }
    for (const { view, listeners } of snapshots) {
      for (const listener of listeners) {
        if (notified.has(listener)) continue;
        // Skip listeners that were unsubscribed by an earlier callback in this batch.
        if (!view.subscribers.has(listener)) continue;
        notified.add(listener);
        try {
          listener();
        } catch {
          // One throwing callback must not affect other subscribers.
        }
      }
    }
  }

  function buildWireQuery(view: InternalView): Record<string, unknown> {
    const out: Record<string, unknown> = { ...(view.query as unknown as Record<string, unknown>) };
    if (view.resolvedTing !== undefined && typeof out.ting === "string") {
      out.ting = view.resolvedTing;
    }
    if (view.isStream && view.through !== null) {
      out.after = view.through;
      delete out.before;
    }
    return out;
  }

  function estimateOpenFrameBytes(wireId: string, wireQuery: Record<string, unknown>): number {
    return utf8ByteLength(
      JSON.stringify({
        generation: generation + 1,
        open: { [wireId]: wireQuery },
      }),
    );
  }

  function closeViewCleanly(view: InternalView, sendWireClose: boolean): void {
    view.closeTimer = clearTimer(view.closeTimer);
    view.reopenTimer = clearTimer(view.reopenTimer);
    const wireId = view.wireId;
    view.lifecycle = "closed";
    view.status = "closed";
    view.error = null;
    const wasSent = view.sentOnWire;
    view.rows = EMPTY_ROWS;
    view.more = false;
    view.wireId = null;
    view.sentOnWire = false;
    view.subscribers.clear();

    if (activeByKey.get(view.key) === view) {
      activeByKey.delete(view.key);
    }
    if (idleByKey.get(view.key)?.deref() === view) {
      idleByKey.delete(view.key);
    }
    if (wireId !== null) {
      viewsByWireId.delete(wireId);
      queuedOpenIds.delete(wireId);
      if (sendWireClose && wasSent && socketState === "open" && activeSocket !== null) {
        queuedCloseIds.add(wireId);
        scheduleEditFlush();
      }
    }

    if (activeByKey.size === 0) {
      shutdownSocketCleanly();
    }
  }

  function closeViewTerminally(view: InternalView, err: TingError, notify: boolean): void {
    view.closeTimer = clearTimer(view.closeTimer);
    view.reopenTimer = clearTimer(view.reopenTimer);
    const wireId = view.wireId;
    view.lifecycle = "closed";
    view.status = "closed";
    view.error = err;
    view.rows = EMPTY_ROWS;
    view.more = false;
    view.wireId = null;
    view.sentOnWire = false;

    if (activeByKey.get(view.key) === view) {
      activeByKey.delete(view.key);
    }
    if (idleByKey.get(view.key)?.deref() === view) {
      idleByKey.delete(view.key);
    }
    if (wireId !== null) {
      viewsByWireId.delete(wireId);
      queuedOpenIds.delete(wireId);
      queuedCloseIds.delete(wireId);
    }

    if (notify) {
      notifyViews([view]);
      view.subscribers.clear();
    }

    if (activeByKey.size === 0) {
      shutdownSocketCleanly();
    }
  }

  function closeAllViewsTerminally(err: TingError): void {
    const victims = [...activeByKey.values()];
    shutdownSocketCleanly();
    for (const view of victims) {
      view.closeTimer = clearTimer(view.closeTimer);
      view.reopenTimer = clearTimer(view.reopenTimer);
      const wireId = view.wireId;
      view.lifecycle = "closed";
      view.status = "closed";
      view.error = err;
      view.rows = EMPTY_ROWS;
      view.more = false;
      view.wireId = null;
      view.sentOnWire = false;
      if (activeByKey.get(view.key) === view) {
        activeByKey.delete(view.key);
      }
      if (idleByKey.get(view.key)?.deref() === view) {
        idleByKey.delete(view.key);
      }
      if (wireId !== null) {
        viewsByWireId.delete(wireId);
      }
    }
    notifyViews(victims);
    for (const view of victims) {
      view.subscribers.clear();
    }
  }

  function shutdownSocketCleanly(): void {
    clearSocketTimers();
    reconnectTimer = clearTimer(reconnectTimer);
    reconnectAttempts = 0;
    pendingEdits = [];
    queuedOpenIds.clear();
    queuedCloseIds.clear();
    editFlushScheduled = false;
    lastTopLevelError = null;
    socketReceivedBatch = false;

    if (connectAbort !== null) {
      const ac = connectAbort;
      connectAbort = null;
      ac.abort();
    }
    if (activeSocket !== null) {
      const sock = activeSocket;
      activeSocket = null;
      try {
        sock.close(1000, "closed");
      } catch {
        // ignore close errors
      }
    }
    socketState = "idle";
  }

  function evictOneClosingView(): boolean {
    for (const existing of activeByKey.values()) {
      if (existing.subscribers.size === 0 && existing.closeTimer !== null) {
        closeViewCleanly(existing, true);
        return true;
      }
    }
    return false;
  }

  function computeReconnectDelay(attempt: number): number {
    const exp = Math.min(reconnectMaxMs, reconnectBaseMs * Math.pow(2, attempt));
    const jitter = 0.5 + scheduler.random() * 0.5;
    return Math.round(exp * jitter);
  }

  function scheduleReconnect(): void {
    if (activeByKey.size === 0) {
      shutdownSocketCleanly();
      return;
    }
    if (socketState === "connecting" || socketState === "open") return;
    reconnectTimer = clearTimer(reconnectTimer);
    socketState = "waiting_reconnect";
    const delay = computeReconnectDelay(reconnectAttempts);
    reconnectAttempts += 1;
    reconnectTimer = scheduler.setTimeout(() => {
      reconnectTimer = null;
      if (activeByKey.size === 0) {
        socketState = "idle";
        return;
      }
      connectSocket();
    }, delay);
  }

  function transitionOpenViewsToReconnecting(err: TingError): void {
    const changed: InternalView[] = [];
    for (const view of activeByKey.values()) {
      if (view.lifecycle !== "active") continue;
      if (view.status !== "reconnecting" || view.error !== err) {
        view.status = "reconnecting";
        view.error = err;
        changed.push(view);
      }
    }
    if (changed.length > 0) {
      notifyViews(changed);
    }
  }

  function handleSocketDisconnect(socket: LiveSocket, causeError?: TingError): void {
    if (socket !== activeSocket) return;
    activeSocket = null;
    clearSocketTimers();
    pendingEdits = [];
    queuedOpenIds.clear();
    queuedCloseIds.clear();
    editFlushScheduled = false;

    try {
      socket.close(1000, "reconnect");
    } catch {
      // ignore close errors on already-closed or half-open sockets
    }

    const fatalErr = lastTopLevelError;
    lastTopLevelError = null;
    const hadBatch = socketReceivedBatch;
    socketReceivedBatch = false;
    socketState = "idle";

    if (activeByKey.size === 0) {
      return;
    }

    if (fatalErr !== null) {
      if (
        isAuthErrorCode(fatalErr.code) ||
        isFatalSizeLimitError(fatalErr.code, fatalErr.message) ||
        (!hadBatch && fatalErr.code === "forbidden")
      ) {
        closeAllViewsTerminally(fatalErr);
        return;
      }
    }

    const err =
      causeError ??
      fatalErr ??
      networkError(new Error("Live WebSocket connection closed"));
    transitionOpenViewsToReconnecting(err);
    scheduleReconnect();
  }

  function sendChunkedViews(
    socket: LiveSocket,
    mode: "replace" | "open",
    views: InternalView[],
    closeIds: string[] = [],
  ): void {
    if (socket !== activeSocket || socketState !== "open") return;

    // Sort by group hint so views of the same ting stay in the same frame whenever possible.
    const sorted = [...views].sort((a, b) =>
      queryGroupHint(a.query, a.resolvedTing).localeCompare(
        queryGroupHint(b.query, b.resolvedTing),
      ),
    );

    const eligible: { view: InternalView; wireId: string; wireQuery: Record<string, unknown> }[] =
      [];
    const oversized: { view: InternalView; err: TingError }[] = [];

    for (const view of sorted) {
      if (view.lifecycle !== "active" || view.wireId === null) continue;
      const wireQuery = buildWireQuery(view);
      if (estimateOpenFrameBytes(view.wireId, wireQuery) > MAX_INCOMING_FRAME_BYTES) {
        oversized.push({
          view,
          err: new TingError({
            status: 413,
            code: "payload_too_large",
            message: "Live view query exceeds 128 KiB frame limit",
          }),
        });
        continue;
      }
      eligible.push({ view, wireId: view.wireId, wireQuery });
    }

    for (const { view, err } of oversized) {
      closeViewTerminally(view, err, true);
    }

    if (socket !== activeSocket || socketState !== "open") return;

    if (eligible.length === 0) {
      if (mode === "open" && closeIds.length > 0) {
        generation += 1;
        try {
          socket.send({ generation, close: closeIds });
        } catch (err) {
          handleSocketDisconnect(socket, networkError(err));
        }
      }
      return;
    }

    const chunks: { wireId: string; wireQuery: Record<string, unknown> }[][] = [];
    let currentChunk: { wireId: string; wireQuery: Record<string, unknown> }[] = [];
    let isFirstChunk = true;

    const buildFrame = (
      kind: "replace" | "open",
      gen: number,
      items: { wireId: string; wireQuery: Record<string, unknown> }[],
      closes: string[],
    ): Record<string, unknown> => {
      const map: Record<string, unknown> = {};
      for (const item of items) {
        map[item.wireId] = item.wireQuery;
      }
      if (kind === "replace") {
        return { generation: gen, replace: map };
      }
      const frame: Record<string, unknown> = { generation: gen };
      if (items.length > 0) frame.open = map;
      if (closes.length > 0) frame.close = closes;
      return frame;
    };

    for (const item of eligible) {
      const candidate = [...currentChunk, item];
      const kind: "replace" | "open" = isFirstChunk ? mode : "open";
      const closes = isFirstChunk && kind === "open" ? closeIds : [];
      const bytes = utf8ByteLength(JSON.stringify(buildFrame(kind, generation + 1, candidate, closes)));
      if (bytes > MAX_INCOMING_FRAME_BYTES && currentChunk.length > 0) {
        chunks.push(currentChunk);
        currentChunk = [item];
        isFirstChunk = false;
      } else {
        currentChunk = candidate;
      }
    }
    if (currentChunk.length > 0) {
      chunks.push(currentChunk);
    }

    for (let i = 0; i < chunks.length; i += 1) {
      const chunk = chunks[i]!;
      const kind: "replace" | "open" = i === 0 ? mode : "open";
      const closes = i === 0 && kind === "open" ? closeIds : [];
      generation += 1;
      const frame = buildFrame(kind, generation, chunk, closes);
      pendingEdits.push({
        generation,
        kind,
        opened: chunk.map((item) => item.wireId),
        closed: closes,
      });
      for (const item of chunk) {
        const v = viewsByWireId.get(item.wireId);
        if (v !== undefined) v.sentOnWire = true;
      }
      try {
        socket.send(frame);
      } catch (err) {
        handleSocketDisconnect(socket, networkError(err));
        return;
      }
    }
  }

  function scheduleEditFlush(): void {
    if (editFlushScheduled) return;
    editFlushScheduled = true;
    scheduler.queueMicrotask(() => {
      editFlushScheduled = false;
      if (socketState !== "open" || activeSocket === null) {
        queuedOpenIds.clear();
        queuedCloseIds.clear();
        return;
      }
      const opens: InternalView[] = [];
      for (const id of queuedOpenIds) {
        const view = viewsByWireId.get(id);
        if (view !== undefined && view.lifecycle === "active") {
          opens.push(view);
        }
      }
      const closes = [...queuedCloseIds].filter((id) => !viewsByWireId.has(id));
      queuedOpenIds.clear();
      queuedCloseIds.clear();

      if (opens.length === 0 && closes.length === 0) return;
      sendChunkedViews(activeSocket, "open", opens, closes);
    });
  }

  function connectSocket(): void {
    if (socketState === "connecting" || socketState === "open") return;
    if (activeByKey.size === 0) {
      socketState = "idle";
      return;
    }

    reconnectTimer = clearTimer(reconnectTimer);
    socketState = "connecting";
    const ac = new AbortController();
    connectAbort = ac;

    transport.live(ac.signal).then(
      (socket) => {
        if (connectAbort !== ac) {
          try {
            socket.close(1000, "superseded");
          } catch {
            // ignore
          }
          return;
        }
        connectAbort = null;

        if (activeByKey.size === 0) {
          socketState = "idle";
          try {
            socket.close(1000, "no views");
          } catch {
            // ignore
          }
          return;
        }

        activeSocket = socket;
        socketState = "open";
        socketReceivedBatch = false;
        lastTopLevelError = null;
        pendingEdits = [];
        queuedOpenIds.clear();
        queuedCloseIds.clear();
        editFlushScheduled = false;

        // Register onMessage BEFORE onClose so buffered auth-error frames are processed first.
        socket.onMessage((frame) => {
          handleSocketMessage(socket, frame);
        });
        socket.onClose(() => {
          handleSocketDisconnect(socket);
        });

        // If the socket already closed synchronously during listener registration (e.g. buffered auth error),
        // do not send any replace frame.
        if (socket !== activeSocket || socketState !== "open") return;

        // Assign fresh wire IDs for this socket session and send all active views atomically.
        viewsByWireId.clear();
        const toOpen: InternalView[] = [];
        for (const view of activeByKey.values()) {
          if (view.lifecycle !== "active") continue;
          view.reopenTimer = clearTimer(view.reopenTimer);
          view.reopenAttempts = 0;
          const wireId = allocateWireId();
          view.wireId = wireId;
          view.sentOnWire = false;
          viewsByWireId.set(wireId, view);
          toOpen.push(view);
        }

        sendChunkedViews(socket, "replace", toOpen);
        resetIdleTimer(socket);
      },
      (rawErr) => {
        if (connectAbort !== ac) return;
        connectAbort = null;
        socketState = "idle";

        if (activeByKey.size === 0) return;

        const err = rawErr instanceof TingError ? rawErr : networkError(rawErr);
        if (
          isAuthErrorCode(err.code) ||
          err.code === "forbidden" ||
          err.status === 401 ||
          err.status === 403 ||
          err.status === 410
        ) {
          closeAllViewsTerminally(err);
          return;
        }

        transitionOpenViewsToReconnecting(err);
        scheduleReconnect();
      },
    );
  }

  function applyStateSnapshot(
    view: InternalView,
    incomingRows: unknown[],
    more: boolean,
  ): boolean {
    const prevRows = view.rows;
    const prevById = new Map<string, unknown>();
    for (const row of prevRows) {
      const id = stateRowId(row);
      if (id !== undefined) prevById.set(id, row);
    }

    const nextList: unknown[] = new Array(incomingRows.length);
    let sameRefs = incomingRows.length === prevRows.length;
    for (let i = 0; i < incomingRows.length; i += 1) {
      const incoming = incomingRows[i];
      const id = stateRowId(incoming);
      const prev = id !== undefined ? prevById.get(id) : undefined;
      const chosen = prev !== undefined && deepEqual(prev, incoming) ? prev : incoming;
      nextList[i] = chosen;
      if (sameRefs && chosen !== prevRows[i]) {
        sameRefs = false;
      }
    }

    const nextRows = sameRefs ? prevRows : Object.freeze(nextList);
    const changed =
      nextRows !== prevRows ||
      view.more !== more ||
      view.status !== "live" ||
      view.error !== null;

    view.rows = nextRows;
    view.more = more;
    view.status = "live";
    view.error = null;
    view.hasSynced = true;
    view.reopenAttempts = 0;
    return changed;
  }

  function applyStateDelta(
    view: InternalView,
    upserts: unknown[],
    removes: string[],
    order: string[] | undefined,
    more: boolean,
  ): boolean {
    const prevRows = view.rows;
    const prevById = new Map<string, unknown>();
    for (const row of prevRows) {
      const id = stateRowId(row);
      if (id !== undefined) prevById.set(id, row);
    }

    const upsertById = new Map<string, unknown>();
    for (const row of upserts) {
      const id = stateRowId(row);
      if (id !== undefined) upsertById.set(id, row);
    }

    let nextList: unknown[];
    if (order !== undefined) {
      nextList = [];
      for (const id of order) {
        if (upsertById.has(id)) {
          const incoming = upsertById.get(id);
          const prev = prevById.get(id);
          nextList.push(prev !== undefined && deepEqual(prev, incoming) ? prev : incoming);
        } else if (prevById.has(id)) {
          nextList.push(prevById.get(id));
        }
      }
    } else {
      const removeSet = new Set(removes);
      nextList = [];
      const seen = new Set<string>();
      for (const row of prevRows) {
        const id = stateRowId(row);
        if (id === undefined || removeSet.has(id)) continue;
        seen.add(id);
        if (upsertById.has(id)) {
          const incoming = upsertById.get(id);
          nextList.push(deepEqual(row, incoming) ? row : incoming);
        } else {
          nextList.push(row);
        }
      }
      for (const row of upserts) {
        const id = stateRowId(row);
        if (id === undefined || seen.has(id)) continue;
        seen.add(id);
        nextList.push(row);
      }
    }

    const sameRefs =
      nextList.length === prevRows.length &&
      nextList.every((row, index) => row === prevRows[index]);
    const nextRows = sameRefs ? prevRows : Object.freeze(nextList);

    const changed =
      nextRows !== prevRows ||
      view.more !== more ||
      view.status !== "live" ||
      view.error !== null;

    view.rows = nextRows;
    view.more = more;
    view.status = "live";
    view.error = null;
    view.hasSynced = true;
    view.reopenAttempts = 0;
    return changed;
  }

  function mergeStreamRows(
    type: StreamQuery["type"],
    existing: readonly unknown[],
    incoming: readonly unknown[],
    fallbackTing: string | undefined,
    preferIncomingOrder: "append" | "prepend",
  ): readonly unknown[] {
    if (incoming.length === 0) return existing;

    const existingKeys = new Set<string>();
    for (const row of existing) {
      existingKeys.add(streamRowKey(type, row, fallbackTing));
    }

    const fresh: unknown[] = [];
    const seenFresh = new Set<string>();
    for (const row of incoming) {
      const key = streamRowKey(type, row, fallbackTing);
      if (existingKeys.has(key) || seenFresh.has(key)) continue;
      seenFresh.add(key);
      fresh.push(row);
    }

    if (fresh.length === 0) return existing;

    if (existing.length === 0) {
      const sorted = isAscending(type, fresh)
        ? fresh
        : [...fresh].sort((a, b) => streamRowPosition(type, a) - streamRowPosition(type, b));
      return Object.freeze(sorted);
    }

    if (preferIncomingOrder === "append") {
      const lastPos = streamRowPosition(type, existing[existing.length - 1]);
      if (streamRowPosition(type, fresh[0]) > lastPos && isAscending(type, fresh)) {
        return Object.freeze([...existing, ...fresh]);
      }
    } else {
      const firstPos = streamRowPosition(type, existing[0]);
      if (
        streamRowPosition(type, fresh[fresh.length - 1]) < firstPos &&
        isAscending(type, fresh)
      ) {
        return Object.freeze([...fresh, ...existing]);
      }
    }

    const combined = [...existing, ...fresh];
    combined.sort((a, b) => streamRowPosition(type, a) - streamRowPosition(type, b));
    return Object.freeze(combined);
  }

  function isAscending(type: StreamQuery["type"], rows: readonly unknown[]): boolean {
    for (let i = 1; i < rows.length; i += 1) {
      if (streamRowPosition(type, rows[i]) < streamRowPosition(type, rows[i - 1])) {
        return false;
      }
    }
    return true;
  }

  function applyStreamSnapshot(
    view: InternalView,
    incomingRows: unknown[],
    through: number | undefined,
    more: boolean,
  ): boolean {
    const streamType = view.query.type as StreamQuery["type"];
    const fallbackTing = view.resolvedTing ?? (view.query as { ting?: string }).ting;
    const prevRows = view.rows;
    const nextRows =
      incomingRows.length === 0
        ? EMPTY_ROWS
        : mergeStreamRows(streamType, EMPTY_ROWS, incomingRows, fallbackTing, "append");

    const nextThrough = typeof through === "number" ? through : view.through;
    const changed =
      nextRows !== prevRows ||
      view.more !== more ||
      view.through !== nextThrough ||
      view.status !== "live" ||
      view.error !== null;

    view.rows = nextRows;
    view.more = more;
    view.through = nextThrough;
    view.status = "live";
    view.error = null;
    view.hasSynced = true;
    view.reopenAttempts = 0;
    return changed;
  }

  function applyStreamAppend(
    view: InternalView,
    incomingRows: unknown[],
    through: number | undefined,
    forwardMore: boolean,
  ): boolean {
    const streamType = view.query.type as StreamQuery["type"];
    const fallbackTing = view.resolvedTing ?? (view.query as { ting?: string }).ting;
    const prevRows = view.rows;
    const nextRows = mergeStreamRows(streamType, prevRows, incomingRows, fallbackTing, "append");

    let nextThrough = view.through;
    if (typeof through === "number") {
      nextThrough = nextThrough === null ? through : Math.max(nextThrough, through);
    }

    // Forward replay `more: true` means newer rows still remain to catch up — NOT older rows!
    // Only become `live` once forwardMore is false.
    const nextStatus: LiveViewStatus = forwardMore
      ? view.status === "live"
        ? "live"
        : view.status
      : "live";
    const nextError = nextStatus === "live" ? null : view.error;

    const changed =
      nextRows !== prevRows ||
      view.through !== nextThrough ||
      view.status !== nextStatus ||
      view.error !== nextError;

    view.rows = nextRows;
    view.through = nextThrough;
    view.status = nextStatus;
    view.error = nextError;
    if (!forwardMore) {
      view.hasSynced = true;
      view.reopenAttempts = 0;
    }
    return changed;
  }

  function scheduleSingleViewReopen(view: InternalView, err: TingError): void {
    const prevWireId = view.wireId;
    if (prevWireId !== null) {
      viewsByWireId.delete(prevWireId);
      queuedOpenIds.delete(prevWireId);
      view.wireId = null;
    }
    view.status = "reconnecting";
    view.error = err;
    view.reopenTimer = clearTimer(view.reopenTimer);
    const delay = computeReconnectDelay(view.reopenAttempts);
    view.reopenAttempts += 1;
    view.reopenTimer = scheduler.setTimeout(() => {
      view.reopenTimer = null;
      if (view.lifecycle !== "active") return;
      if (socketState === "open" && activeSocket !== null) {
        const wireId = allocateWireId();
        view.wireId = wireId;
        view.sentOnWire = false;
        viewsByWireId.set(wireId, view);
        queuedOpenIds.add(wireId);
        scheduleEditFlush();
      } else if (socketState === "idle") {
        connectSocket();
      }
    }, delay);
  }

  function handleTopLevelErrorFrame(socket: LiveSocket, code: string, message: string): void {
    // 1) Heartbeat pong response to our idle `{}` probe.
    if (pendingHeartbeats > 0 && code === "invalid_input" && message === HEARTBEAT_ERROR_MESSAGE) {
      pendingHeartbeats -= 1;
      return;
    }

    const err = liveFrameError(code, message);
    lastTopLevelError = err;

    // 2) Auth errors always close all views immediately and stop reconnecting.
    if (isAuthErrorCode(code)) {
      closeAllViewsTerminally(err);
      return;
    }

    // 3) Fatal server size limits close the socket immediately; let onClose or immediate close handle it.
    if (isFatalSizeLimitError(code, message)) {
      return;
    }

    // 4) Edit validation error (malformed query / unknown slug / etc.) leaves the socket open.
    if (!isTemporaryErrorCode(code) && pendingEdits.length > 0) {
      const failedEdit = pendingEdits.shift()!;
      // Because this was an edit error (socket stays open), do not treat it as a fatal close reason,
      // except keep `forbidden` before the first batch in case a relay is rejecting login and about to close.
      if (code !== "forbidden" || socketReceivedBatch) {
        lastTopLevelError = null;
      }

      // Because the whole edit was rejected atomically by tingd, re-queue any closes it carried.
      if (failedEdit.closed.length > 0) {
        for (const id of failedEdit.closed) {
          if (!viewsByWireId.has(id)) {
            queuedCloseIds.add(id);
          }
        }
        scheduleEditFlush();
      }

      const stillOpen = failedEdit.opened
        .map((id) => viewsByWireId.get(id))
        .filter((v): v is InternalView => v !== undefined && v.lifecycle === "active");

      if (stillOpen.length === 1) {
        closeViewTerminally(stillOpen[0]!, err, true);
        return;
      }

      if (stillOpen.length > 1) {
        // Atomic batch edit failed because one or more views had a bad query.
        // Re-send each view individually so valid views succeed and only bad views fail.
        for (const view of stillOpen) {
          if (socket !== activeSocket || socketState !== "open") return;
          sendChunkedViews(socket, "open", [view]);
        }
        return;
      }
    }
  }

  function handleSocketMessage(socket: LiveSocket, frame: unknown): void {
    if (socket !== activeSocket) return;

    // Any incoming frame proves the connection is alive.
    heartbeatTimeoutTimer = clearTimer(heartbeatTimeoutTimer);
    resetIdleTimer(socket);

    if (!isRecord(frame)) return;

    // Top-level error frame (no `changes` array).
    if (typeof frame.error === "string" && !Array.isArray(frame.changes)) {
      const message = typeof frame.message === "string" ? frame.message : frame.error;
      handleTopLevelErrorFrame(socket, frame.error, message);
      return;
    }

    if (!Array.isArray(frame.changes)) return;

    // Valid batch received: clear any stale top-level error and reset reconnect backoff.
    socketReceivedBatch = true;
    lastTopLevelError = null;
    reconnectAttempts = 0;

    if (typeof frame.generation === "number") {
      const batchGen = frame.generation;
      while (pendingEdits.length > 0 && pendingEdits[0]!.generation <= batchGen) {
        pendingEdits.shift();
      }
    }

    const batchTing =
      typeof frame.ting === "string" && frame.ting.startsWith("t-") ? frame.ting : undefined;

    // Phase 1: apply ALL changes in the batch atomically before notifying any subscriber.
    const changedViews: InternalView[] = [];
    const seenChanged = new Set<InternalView>();
    const markChanged = (view: InternalView) => {
      if (!seenChanged.has(view)) {
        seenChanged.add(view);
        changedViews.push(view);
      }
    };

    for (const rawChange of frame.changes) {
      if (!isRecord(rawChange) || typeof rawChange.view !== "string") continue;
      const view = viewsByWireId.get(rawChange.view);
      if (view === undefined || view.lifecycle !== "active") {
        // Stale frame for a view that was already closed/removed in a newer generation.
        continue;
      }

      if (batchTing !== undefined && view.resolvedTing === undefined) {
        view.resolvedTing = batchTing;
      }

      if (rawChange.closed === true) {
        const code = typeof rawChange.error === "string" ? rawChange.error : "closed";
        const message = typeof rawChange.message === "string" ? rawChange.message : code;
        const err = liveFrameError(code, message);

        if (isAuthErrorCode(code)) {
          closeAllViewsTerminally(err);
          return;
        }
        if (isTemporaryErrorCode(code)) {
          scheduleSingleViewReopen(view, err);
          markChanged(view);
        } else {
          // Terminal per-view closure: clear rows, set error, remove from pool.
          // Defer notification to Phase 2 so the whole batch stays atomic.
          closeViewTerminally(view, err, false);
          markChanged(view);
        }
        continue;
      }

      let didChange = false;
      if (view.isStream) {
        const through = typeof rawChange.through === "number" ? rawChange.through : undefined;
        const more = Boolean(rawChange.more);
        if (Array.isArray(rawChange.snapshot)) {
          didChange = applyStreamSnapshot(view, rawChange.snapshot, through, more);
        } else if (Array.isArray(rawChange.append)) {
          didChange = applyStreamAppend(view, rawChange.append, through, more);
        }
      } else {
        const more = Boolean(rawChange.more);
        if (Array.isArray(rawChange.snapshot)) {
          didChange = applyStateSnapshot(view, rawChange.snapshot, more);
        } else {
          const upserts = Array.isArray(rawChange.upsert) ? rawChange.upsert : [];
          const removes = Array.isArray(rawChange.remove)
            ? rawChange.remove.filter((id): id is string => typeof id === "string")
            : [];
          const order = Array.isArray(rawChange.order)
            ? rawChange.order.filter((id): id is string => typeof id === "string")
            : undefined;
          didChange = applyStateDelta(view, upserts, removes, order, more);
        }
      }

      if (didChange) {
        markChanged(view);
      }
    }

    // Phase 2: notify each affected subscriber at most once for this batch.
    if (changedViews.length > 0) {
      notifyViews(changedViews);
      for (const view of changedViews) {
        if (view.lifecycle === "closed") {
          view.subscribers.clear();
        }
      }
    }

    if (activeByKey.size === 0) {
      shutdownSocketCleanly();
    }
  }

  function loadOlderForView(view: InternalView, options?: RequestOptions): Promise<void> {
    if (view.lifecycle === "closed") {
      return Promise.reject(
        view.error ??
          new TingError({
            status: 409,
            code: "closed",
            message: "Live view is closed",
          }),
      );
    }

    if (!view.more) {
      return Promise.resolve();
    }

    if (view.loadOlderInFlight !== null) {
      const existing = view.loadOlderInFlight;
      if (options?.signal === undefined) return existing;
      if (options.signal.aborted) {
        return Promise.reject(
          new TingError({
            status: 0,
            code: "aborted",
            message: "Request aborted",
            cause: options.signal.reason,
          }),
        );
      }
      return new Promise<void>((resolve, reject) => {
        const sig = options.signal!;
        const onAbort = () => {
          reject(
            new TingError({
              status: 0,
              code: "aborted",
              message: "Request aborted",
              cause: sig.reason,
            }),
          );
        };
        sig.addEventListener("abort", onAbort, { once: true });
        existing.then(
          () => {
            sig.removeEventListener("abort", onAbort);
            resolve();
          },
          (err) => {
            sig.removeEventListener("abort", onAbort);
            reject(err);
          },
        );
      });
    }

    const streamType = view.query.type as StreamQuery["type"];
    const baseQuery = { ...(view.query as unknown as Record<string, unknown>) };
    if (view.resolvedTing !== undefined && typeof baseQuery.ting === "string") {
      baseQuery.ting = view.resolvedTing;
    }

    let before: number | undefined;
    if (view.rows.length > 0) {
      before = streamRowPosition(streamType, view.rows[0]);
    } else if (typeof baseQuery.after === "number" && baseQuery.after > 0) {
      before = baseQuery.after + 1;
    }

    if (before === undefined || before <= 0) {
      view.more = false;
      return Promise.resolve();
    }

    delete baseQuery.after;
    baseQuery.before = before;

    const task = (async () => {
      try {
        const page = await runHttpQuery(baseQuery as unknown as TingQuery, options);
        if (view.lifecycle === "closed") {
          throw (
            view.error ??
            new TingError({
              status: 409,
              code: "closed",
              message: "Live view is closed",
            })
          );
        }

        const fallbackTing = view.resolvedTing ?? (view.query as { ting?: string }).ting;
        const prevRows = view.rows;
        const nextRows = mergeStreamRows(
          streamType,
          prevRows,
          page.items,
          fallbackTing,
          "prepend",
        );
        const nextMore = Boolean(page.more);
        const changed = nextRows !== prevRows || view.more !== nextMore;

        view.rows = nextRows;
        view.more = nextMore;
        if (view.through === null && typeof page.through === "number") {
          view.through = page.through;
        }

        if (changed) {
          notifyViews([view]);
        }
      } finally {
        view.loadOlderInFlight = null;
      }
    })();

    view.loadOlderInFlight = task;
    return task;
  }

  function activateView(view: InternalView): void {
    if (view.lifecycle === "active") {
      view.closeTimer = clearTimer(view.closeTimer);
      return;
    }
    if (view.lifecycle === "closed") return;

    // Enforce the 64-view limit (evicting an idle close-delay view first if possible).
    if (activeByKey.size >= MAX_LIVE_VIEWS && !evictOneClosingView()) {
      const err = new TingError({
        status: 422,
        code: "invalid_input",
        message: `At most ${MAX_LIVE_VIEWS} live views`,
      });
      closeViewTerminally(view, err, false);
      scheduler.queueMicrotask(() => {
        notifyViews([view]);
      });
      return;
    }

    // Validate single-view frame size upfront before touching the socket.
    const provisionalId = allocateWireId();
    const wireQuery = buildWireQuery(view);
    if (estimateOpenFrameBytes(provisionalId, wireQuery) > MAX_INCOMING_FRAME_BYTES) {
      const err = new TingError({
        status: 413,
        code: "payload_too_large",
        message: "Live view query exceeds 128 KiB frame limit",
      });
      closeViewTerminally(view, err, false);
      scheduler.queueMicrotask(() => {
        notifyViews([view]);
      });
      return;
    }

    view.lifecycle = "active";
    view.status = socketState === "waiting_reconnect" ? "reconnecting" : "connecting";
    view.error = null;
    activeByKey.set(view.key, view);
    idleByKey.delete(view.key);

    if (socketState === "open" && activeSocket !== null) {
      view.wireId = provisionalId;
      viewsByWireId.set(provisionalId, view);
      queuedOpenIds.add(provisionalId);
      scheduleEditFlush();
    } else if (socketState === "idle") {
      connectSocket();
    }
    // If socketState === "connecting" or "waiting_reconnect", the view is already in activeByKey
    // and will be included in the initial `replace` frame once the socket opens.
  }

  function onSubscriberLeft(view: InternalView): void {
    if (view.lifecycle !== "active" || view.subscribers.size > 0) return;
    if (view.closeTimer !== null) return;

    if (closeDelayMs === 0) {
      closeViewCleanly(view, true);
      return;
    }

    view.closeTimer = scheduler.setTimeout(() => {
      view.closeTimer = null;
      if (view.lifecycle !== "active" || view.subscribers.size > 0) return;
      closeViewCleanly(view, true);
    }, closeDelayMs);
  }

  function createViewEntry(key: string, sanitized: TingQuery): InternalView {
    const stream = isStreamQuery(sanitized);
    const initialAfter = stream ? (sanitized as StreamQuery).after : undefined;

    const view: InternalView = {
      key,
      query: sanitized,
      isStream: stream,
      wireId: null,
      sentOnWire: false,
      lifecycle: "idle",
      status: "connecting",
      error: null,
      rows: EMPTY_ROWS,
      more: stream && typeof initialAfter === "number" && initialAfter > 0,
      through: null,
      resolvedTing: undefined,
      hasSynced: false,
      subscribers: new Set<() => void>(),
      closeTimer: null,
      reopenTimer: null,
      reopenAttempts: 0,
      loadOlderInFlight: null,
      handle: null as unknown as LiveStateView<unknown>,
    };

    const subscribe = (listener: () => void): (() => void) => {
      if (view.lifecycle === "closed") {
        return () => {};
      }
      view.subscribers.add(listener);
      activateView(view);

      let stopped = false;
      return () => {
        if (stopped) return;
        stopped = true;
        view.subscribers.delete(listener);
        onSubscriberLeft(view);
      };
    };

    if (stream) {
      const handle: LiveStreamView<unknown> = {
        get rows() {
          return view.rows;
        },
        get status() {
          return view.status;
        },
        get error() {
          return view.error;
        },
        get more() {
          return view.more;
        },
        get through() {
          return view.through;
        },
        subscribe,
        loadOlder(opts?: RequestOptions) {
          return loadOlderForView(view, opts);
        },
      };
      (view as { handle: LiveStreamView<unknown> }).handle = handle;
    } else {
      const handle: LiveStateView<unknown> = {
        get rows() {
          return view.rows;
        },
        get status() {
          return view.status;
        },
        get error() {
          return view.error;
        },
        get more() {
          return view.more;
        },
        subscribe,
      };
      (view as { handle: LiveStateView<unknown> }).handle = handle;
    }

    return view;
  }

  return {
    live<Q extends TingQuery>(query: Q): LiveView<Q> {
      const sanitized = sanitizeQuery(query);
      const key = canonicalQueryKey(sanitized);

      const existingActive = activeByKey.get(key);
      if (existingActive !== undefined && existingActive.lifecycle !== "closed") {
        return existingActive.handle as LiveView<Q>;
      }

      const existingIdle = idleByKey.get(key)?.deref();
      if (existingIdle !== undefined && existingIdle.lifecycle === "idle") {
        return existingIdle.handle as LiveView<Q>;
      }

      const created = createViewEntry(key, sanitized);
      idleByKey.set(key, new WeakRef(created));
      return created.handle as LiveView<Q>;
    },
  };
}

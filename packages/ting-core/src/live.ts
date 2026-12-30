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
  /**
   * Time in ms to wait for `transport.live()` to resolve before aborting and retrying with backoff.
   * Default: 30_000. Set to 0 to disable.
   */
  connectTimeoutMs?: number;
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
  onWarning?: (warning: string) => void;
}

export const MAX_LIVE_VIEWS = 64;
export const MAX_INCOMING_FRAME_BYTES = 128 * 1024;

const DEFAULT_CLOSE_DELAY_MS = 3_000;
const DEFAULT_RECONNECT_BASE_MS = 500;
const DEFAULT_RECONNECT_MAX_MS = 30_000;
const DEFAULT_HEARTBEAT_INTERVAL_MS = 30_000;
const DEFAULT_HEARTBEAT_TIMEOUT_MS = 10_000;
const DEFAULT_CONNECT_TIMEOUT_MS = 30_000;

const HEARTBEAT_ERROR_MESSAGE = "Send replace or open/close";
const SERVER_STATE_LIMIT_MESSAGE = "Live state exceeds 32 MiB. Narrow views";
const SERVER_RESPONSE_LIMIT_MESSAGE = "Live response exceeds 64 MiB. Narrow views";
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
  return (
    code === "invalid_input" &&
    (message === SERVER_STATE_LIMIT_MESSAGE || message === SERVER_RESPONSE_LIMIT_MESSAGE)
  );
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

interface SubscriptionEntry {
  readonly fn: () => void;
  active: boolean;
}

interface InFlightLoadOlder {
  readonly promise: Promise<void>;
  readonly controller: AbortController;
  waiters: number;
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
  subscriptions: Set<SubscriptionEntry>;
  closeTimer: unknown;
  reopenTimer: unknown;
  reopenAttempts: number;
  loadOlderInFlight: InFlightLoadOlder | null;
  readonly handle: LiveStateView<unknown> | LiveStreamView<unknown>;
}

export function createLiveManager(config: CreateLiveManagerOptions): {
  live<Q extends TingQuery>(query: Q): LiveView<Q>;
  close(): void;
} {
  let managerClosed = false;
  const closedError = () =>
    new TingError({
      status: 409,
      code: "closed",
      message: "Client is closed",
    });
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
  const connectTimeoutMs = Math.max(
    0,
    config.options?.connectTimeoutMs ?? DEFAULT_CONNECT_TIMEOUT_MS,
  );

  // Strong references to currently open (active or close-delay) views, keyed by canonical query key.
  const activeByKey = new Map<string, InternalView>();
  // Weak references to created-but-not-yet-subscribed views so equal queries share one handle without leaking.
  const idleByKey = new Map<string, WeakRef<InternalView>>();
  const idleRegistry =
    typeof FinalizationRegistry !== "undefined"
      ? new FinalizationRegistry<{ key: string; ref: WeakRef<InternalView> }>(({ key, ref }) => {
          if (idleByKey.get(key) === ref) {
            idleByKey.delete(key);
          }
        })
      : null;
  // Active views indexed by their current wire ID.
  const viewsByWireId = new Map<string, InternalView>();

  let nextWireSeq = 0;
  let generation = 0;

  let socketState: "idle" | "connecting" | "open" | "waiting_reconnect" = "idle";
  let activeSocket: LiveSocket | null = null;
  let connectAbort: AbortController | null = null;
  let connectTimer: unknown = null;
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

  function clearSubscriptions(view: InternalView): void {
    for (const entry of view.subscriptions) {
      entry.active = false;
    }
    view.subscriptions.clear();
  }

  function notifyViews(views: InternalView[]): void {
    const notified = new Set<() => void>();
    const snapshots: SubscriptionEntry[][] = [];
    for (const view of views) {
      if (view.subscriptions.size > 0) {
        snapshots.push([...view.subscriptions]);
      }
    }
    for (const entries of snapshots) {
      for (const entry of entries) {
        // Skip subscriptions that were unsubscribed by an earlier callback in this batch.
        if (!entry.active) continue;
        if (notified.has(entry.fn)) continue;
        notified.add(entry.fn);
        try {
          entry.fn();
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

  function serializedFrameBytes(frame: Record<string, unknown>): number {
    return utf8ByteLength(JSON.stringify(frame));
  }

  function estimateMinOpenFrameBytes(wireId: string, wireQuery: Record<string, unknown>): number {
    return serializedFrameBytes({
      generation: Math.max(1, generation + 1),
      open: { [wireId]: wireQuery },
    });
  }

  function abortLoadOlder(view: InternalView): void {
    if (view.loadOlderInFlight !== null) {
      view.loadOlderInFlight.controller.abort();
    }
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
    abortLoadOlder(view);
    clearSubscriptions(view);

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
    abortLoadOlder(view);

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
      clearSubscriptions(view);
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
      abortLoadOlder(view);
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
      clearSubscriptions(view);
    }
  }

  function shutdownSocketCleanly(): void {
    clearSocketTimers();
    connectTimer = clearTimer(connectTimer);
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
      if (existing.subscriptions.size === 0 && existing.closeTimer !== null) {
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
        fatalErr.code === "conflict" ||
        isFatalSizeLimitError(fatalErr.code, fatalErr.message) ||
        (!hadBatch && !isTemporaryErrorCode(fatalErr.code))
      ) {
        closeAllViewsTerminally(fatalErr);
        return;
      }
    }

    const err =
      causeError ??
      fatalErr ??
      networkError(new Error("Live WebSocket connection closed"));
    // Schedule reconnect BEFORE notifying subscribers so reentrant subscribe() calls
    // see `waiting_reconnect` and respect backoff instead of storm-connecting.
    scheduleReconnect();
    transitionOpenViewsToReconnecting(err);
  }

  function sendCloseFrames(socket: LiveSocket, closeIds: string[]): boolean {
    if (socket !== activeSocket || socketState !== "open" || closeIds.length === 0) {
      return true;
    }

    let idx = 0;
    while (idx < closeIds.length) {
      const nextGen = generation + 1;
      const chunk: string[] = [];
      while (idx < closeIds.length) {
        const candidate = [...chunk, closeIds[idx]!];
        const frame = { generation: nextGen, close: candidate };
        if (serializedFrameBytes(frame) > MAX_INCOMING_FRAME_BYTES && chunk.length > 0) {
          break;
        }
        chunk.push(closeIds[idx]!);
        idx += 1;
      }
      generation = nextGen;
      try {
        socket.send({ generation, close: chunk });
      } catch (err) {
        handleSocketDisconnect(socket, networkError(err));
        return false;
      }
    }
    return true;
  }

  function buildOpenOrReplaceFrame(
    kind: "replace" | "open",
    gen: number,
    items: { wireId: string; wireQuery: Record<string, unknown> }[],
  ): Record<string, unknown> {
    const map: Record<string, unknown> = {};
    for (const item of items) {
      map[item.wireId] = item.wireQuery;
    }
    return kind === "replace" ? { generation: gen, replace: map } : { generation: gen, open: map };
  }

  function payloadTooLargeError(): TingError {
    return new TingError({
      status: 413,
      code: "payload_too_large",
      message: "Live view query exceeds 128 KiB frame limit",
    });
  }

  function sendChunkedViews(
    socket: LiveSocket,
    mode: "replace" | "open",
    views: InternalView[],
  ): void {
    if (socket !== activeSocket || socketState !== "open") return;

    // Sort by group hint so views of the same ting stay in the same frame whenever possible.
    const sorted = [...views].sort((a, b) =>
      queryGroupHint(a.query, a.resolvedTing).localeCompare(
        queryGroupHint(b.query, b.resolvedTing),
      ),
    );

    const items: { view: InternalView; wireId: string; wireQuery: Record<string, unknown> }[] = [];
    for (const view of sorted) {
      if (view.lifecycle !== "active" || view.wireId === null) continue;
      items.push({ view, wireId: view.wireId, wireQuery: buildWireQuery(view) });
    }
    if (items.length === 0) return;

    // Plan exact frames with real generations and exact UTF-8 byte sizes so no emitted frame
    // ever exceeds tingd's 128 KiB limit (even across generation digit boundaries or `replace` vs `open`).
    const plannedFrames: {
      kind: "replace" | "open";
      items: { view: InternalView; wireId: string; wireQuery: Record<string, unknown> }[];
    }[] = [];
    const oversizedViews: InternalView[] = [];

    let currentItems: { view: InternalView; wireId: string; wireQuery: Record<string, unknown> }[] =
      [];
    let currentKind: "replace" | "open" = mode;
    let plannedGen = generation;

    const finalizeCurrent = () => {
      if (currentItems.length === 0) return;
      plannedFrames.push({ kind: currentKind, items: currentItems });
      plannedGen += 1;
      currentItems = [];
      currentKind = "open";
    };

    for (const item of items) {
      if (currentItems.length === 0) {
        const nextGen = plannedGen + 1;
        const preferredKind: "replace" | "open" = plannedFrames.length === 0 ? mode : "open";
        const preferredBytes = serializedFrameBytes(
          buildOpenOrReplaceFrame(preferredKind, nextGen, [item]),
        );
        if (preferredBytes <= MAX_INCOMING_FRAME_BYTES) {
          currentKind = preferredKind;
          currentItems = [item];
          continue;
        }
        // On a freshly connected empty socket (`mode === "replace"`), `open` is semantically identical
        // to `replace` and saves 3 bytes (`"open"` vs `"replace"`).
        if (preferredKind === "replace") {
          const openBytes = serializedFrameBytes(buildOpenOrReplaceFrame("open", nextGen, [item]));
          if (openBytes <= MAX_INCOMING_FRAME_BYTES) {
            currentKind = "open";
            currentItems = [item];
            continue;
          }
        }
        oversizedViews.push(item.view);
        continue;
      }

      const nextGen = plannedGen + 1;
      const candidate = [...currentItems, item];
      const candidateBytes = serializedFrameBytes(
        buildOpenOrReplaceFrame(currentKind, nextGen, candidate),
      );
      if (candidateBytes <= MAX_INCOMING_FRAME_BYTES) {
        currentItems = candidate;
        continue;
      }

      // Close out current chunk and place `item` into a new `open` chunk at the incremented generation.
      finalizeCurrent();
      const newGen = plannedGen + 1;
      const singleOpenBytes = serializedFrameBytes(buildOpenOrReplaceFrame("open", newGen, [item]));
      if (singleOpenBytes <= MAX_INCOMING_FRAME_BYTES) {
        currentKind = "open";
        currentItems = [item];
      } else {
        oversizedViews.push(item.view);
      }
    }
    finalizeCurrent();

    for (const view of oversizedViews) {
      closeViewTerminally(view, payloadTooLargeError(), true);
    }

    if (socket !== activeSocket || socketState !== "open") return;

    for (const planned of plannedFrames) {
      const liveItems = planned.items.filter(
        (item) => item.view.lifecycle === "active" && item.view.wireId === item.wireId,
      );
      if (liveItems.length === 0) continue;

      generation += 1;
      const frame = buildOpenOrReplaceFrame(planned.kind, generation, liveItems);
      pendingEdits.push({
        generation,
        kind: planned.kind,
        opened: liveItems.map((item) => item.wireId),
        closed: [],
      });
      for (const item of liveItems) {
        item.view.sentOnWire = true;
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
      // Always send close-only frames BEFORE open frames so closes are guaranteed applied on tingd
      // and cannot be rolled back by a malformed open or hit the 64-view limit.
      if (closes.length > 0 && !sendCloseFrames(activeSocket, closes)) {
        return;
      }
      if (opens.length > 0) {
        sendChunkedViews(activeSocket, "open", opens);
      }
    });
  }

  function connectSocket(): void {
    if (socketState === "connecting" || socketState === "open") return;
    if (activeByKey.size === 0) {
      socketState = "idle";
      return;
    }

    reconnectTimer = clearTimer(reconnectTimer);
    connectTimer = clearTimer(connectTimer);
    socketState = "connecting";
    const ac = new AbortController();
    connectAbort = ac;

    if (connectTimeoutMs > 0) {
      connectTimer = scheduler.setTimeout(() => {
        connectTimer = null;
        if (connectAbort !== ac) return;
        connectAbort = null;
        ac.abort();
        socketState = "idle";
        if (activeByKey.size === 0) return;
        const err = networkError(new Error("Live WebSocket connection timed out"));
        scheduleReconnect();
        transitionOpenViewsToReconnecting(err);
      }, connectTimeoutMs);
    }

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
        connectTimer = clearTimer(connectTimer);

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
        connectTimer = clearTimer(connectTimer);
        socketState = "idle";

        if (activeByKey.size === 0) return;

        const err = rawErr instanceof TingError ? rawErr : networkError(rawErr);
        if (
          isAuthErrorCode(err.code) ||
          err.code === "forbidden" ||
          err.code === "conflict" ||
          err.status === 401 ||
          err.status === 403 ||
          err.status === 410
        ) {
          closeAllViewsTerminally(err);
          return;
        }

        scheduleReconnect();
        transitionOpenViewsToReconnecting(err);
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

    // Forward `more: true` means newer rows still remain to catch up — NOT older rows!
    // Stay `connecting` (initial `after`) or `reconnecting` (caught-up burst or reconnect replay)
    // until the final append arrives with `more: false`.
    const nextStatus: LiveViewStatus = forwardMore
      ? view.hasSynced || view.status === "reconnecting"
        ? "reconnecting"
        : "connecting"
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

    // 2) Auth errors and deterministic credential/profile conflicts (`sessions::binding`)
    // always close all views immediately and stop reconnecting.
    if (isAuthErrorCode(code) || code === "conflict") {
      closeAllViewsTerminally(err);
      return;
    }

    // 3) Temporary top-level errors (`unavailable` / `busy`, e.g. during slug resolution or refresh):
    // recover via backoff reconnect so stale pending edits are discarded and views are rebuilt cleanly.
    if (isTemporaryErrorCode(code)) {
      handleSocketDisconnect(socket, err);
      return;
    }

    // 4) Fatal server size limits close the socket immediately; let onClose handle terminal closure.
    if (isFatalSizeLimitError(code, message)) {
      return;
    }

    // 5) Edit validation error (malformed query / unknown slug / etc.) leaves the socket open.
    if (pendingEdits.length > 0) {
      const failedEdit = pendingEdits.shift()!;
      // Known edit rejection (not pre-batch `forbidden`, which could also be a relay login rejection
      // immediately followed by socket close): clear `lastTopLevelError` BEFORE sending any close or
      // retry frames so a subsequent socket drop during retries reconnects instead of terminating
      // surviving views with the malformed sibling's error.
      if (socketReceivedBatch || code !== "forbidden") {
        lastTopLevelError = null;
      }

      // Flush any pending closes synchronously BEFORE retrying individual opens so tingd
      // never hits the 64-view limit because of rolled-back closes.
      const closesToFlush: string[] = [];
      for (const id of failedEdit.closed) {
        if (!viewsByWireId.has(id)) {
          closesToFlush.push(id);
          queuedCloseIds.delete(id);
        }
      }
      for (const id of queuedCloseIds) {
        if (!viewsByWireId.has(id)) {
          closesToFlush.push(id);
        }
      }
      queuedCloseIds.clear();
      if (closesToFlush.length > 0 && !sendCloseFrames(socket, closesToFlush)) {
        return;
      }

      const stillOpen = failedEdit.opened
        .map((id) => viewsByWireId.get(id))
        .filter((v): v is InternalView => v !== undefined && v.lifecycle === "active");

      // Only attribute a rejection directly when the ORIGINAL edit opened a single view!
      // If a multi-open edit shrank to 1 remaining view (because the bad sibling unsubscribed),
      // re-send the surviving view individually so it is not falsely blamed.
      if (failedEdit.opened.length === 1 && stillOpen.length === 1) {
        closeViewTerminally(stillOpen[0]!, err, true);
        return;
      }

      if (stillOpen.length > 0) {
        // Atomic batch edit failed because one or more views had a bad query (or a removed bad sibling).
        // Re-send each surviving view individually so valid views succeed and only bad views fail.
        for (const view of stillOpen) {
          if (socket !== activeSocket || socketState !== "open") return;
          sendChunkedViews(socket, "open", [view]);
        }
      }
    }
  }

  function handleSocketMessage(socket: LiveSocket, frame: unknown): void {
    if (socket !== activeSocket) return;

    // Any incoming frame proves the connection is alive.
    heartbeatTimeoutTimer = clearTimer(heartbeatTimeoutTimer);
    resetIdleTimer(socket);

    if (!isRecord(frame)) return;

    if (Array.isArray(frame.warnings) && config.onWarning !== undefined) {
      for (const w of frame.warnings) {
        if (typeof w === "string" && w.length > 0) {
          config.onWarning(w);
        }
      }
    }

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
          clearSubscriptions(view);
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

    const makeAbortedError = (reason: unknown): TingError =>
      new TingError({
        status: 0,
        code: "aborted",
        message: "Request aborted",
        cause: reason,
      });

    const attachWaiter = (inFlight: InFlightLoadOlder, signal?: AbortSignal): Promise<void> => {
      if (signal?.aborted) {
        return Promise.reject(makeAbortedError(signal.reason));
      }
      inFlight.waiters += 1;
      if (signal === undefined) {
        return inFlight.promise.finally(() => {
          inFlight.waiters = Math.max(0, inFlight.waiters - 1);
        });
      }
      return new Promise<void>((resolve, reject) => {
        let settled = false;
        const onAbort = () => {
          if (settled) return;
          settled = true;
          inFlight.waiters = Math.max(0, inFlight.waiters - 1);
          if (inFlight.waiters === 0) {
            if (view.loadOlderInFlight === inFlight) {
              view.loadOlderInFlight = null;
            }
            inFlight.controller.abort();
          }
          reject(makeAbortedError(signal.reason));
        };
        signal.addEventListener("abort", onAbort, { once: true });
        inFlight.promise.then(
          () => {
            if (settled) return;
            settled = true;
            signal.removeEventListener("abort", onAbort);
            inFlight.waiters = Math.max(0, inFlight.waiters - 1);
            resolve();
          },
          (err) => {
            if (settled) return;
            settled = true;
            signal.removeEventListener("abort", onAbort);
            inFlight.waiters = Math.max(0, inFlight.waiters - 1);
            reject(err);
          },
        );
      });
    };

    if (view.loadOlderInFlight !== null && !view.loadOlderInFlight.controller.signal.aborted) {
      return attachWaiter(view.loadOlderInFlight, options?.signal);
    }

    if (options?.signal?.aborted) {
      return Promise.reject(makeAbortedError(options.signal.reason));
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

    const controller = new AbortController();
    const inFlight: InFlightLoadOlder = {
      controller,
      waiters: 0,
      promise: Promise.resolve(),
    };

    const task = (async () => {
      try {
        const page = await runHttpQuery(baseQuery as unknown as TingQuery, {
          signal: controller.signal,
        });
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
        // Ignore a late resolution from a superseded or aborted HTTP request.
        if (view.loadOlderInFlight !== inFlight || controller.signal.aborted) {
          return;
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
        // Never seed or advance `view.through` from an HTTP backward page: `page.through` is the
        // stream head, not the last applied forward position.

        if (changed) {
          notifyViews([view]);
        }
      } catch (err) {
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
        throw err;
      } finally {
        if (view.loadOlderInFlight === inFlight) {
          view.loadOlderInFlight = null;
        }
      }
    })();
    (inFlight as { promise: Promise<void> }).promise = task;
    // Prevent unhandled rejection if all waiters aborted independently before the shared task settles.
    task.catch(() => {});

    view.loadOlderInFlight = inFlight;
    return attachWaiter(inFlight, options?.signal);
  }

  function activateView(view: InternalView): void {
    if (managerClosed) {
      if (view.lifecycle !== "closed") {
        closeViewTerminally(view, closedError(), false);
      }
      scheduler.queueMicrotask(() => {
        notifyViews([view]);
        clearSubscriptions(view);
      });
      return;
    }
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
        clearSubscriptions(view);
      });
      return;
    }

    // Validate single-view frame size upfront before touching the socket.
    const provisionalId = allocateWireId();
    const wireQuery = buildWireQuery(view);
    if (estimateMinOpenFrameBytes(provisionalId, wireQuery) > MAX_INCOMING_FRAME_BYTES) {
      closeViewTerminally(view, payloadTooLargeError(), false);
      scheduler.queueMicrotask(() => {
        notifyViews([view]);
        clearSubscriptions(view);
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
    if (view.lifecycle !== "active" || view.subscriptions.size > 0) return;
    if (view.closeTimer !== null) return;

    if (closeDelayMs === 0) {
      closeViewCleanly(view, true);
      return;
    }

    view.closeTimer = scheduler.setTimeout(() => {
      view.closeTimer = null;
      if (view.lifecycle !== "active" || view.subscriptions.size > 0) return;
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
      subscriptions: new Set<SubscriptionEntry>(),
      closeTimer: null,
      reopenTimer: null,
      reopenAttempts: 0,
      loadOlderInFlight: null,
      handle: null as unknown as LiveStateView<unknown>,
    };

    const subscribe = (listener: () => void): (() => void) => {
      if (view.lifecycle === "closed") {
        if (managerClosed) {
          const entry: SubscriptionEntry = { fn: listener, active: true };
          view.subscriptions.add(entry);
          scheduler.queueMicrotask(() => {
            notifyViews([view]);
            clearSubscriptions(view);
          });
          return () => {
            entry.active = false;
            view.subscriptions.delete(entry);
          };
        }
        return () => {};
      }
      const entry: SubscriptionEntry = { fn: listener, active: true };
      view.subscriptions.add(entry);
      activateView(view);

      return () => {
        if (!entry.active) return;
        entry.active = false;
        view.subscriptions.delete(entry);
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
      if (managerClosed) {
        created.lifecycle = "closed";
        created.status = "closed";
        created.error = closedError();
        created.more = false;
        return created.handle as LiveView<Q>;
      }
      const ref = new WeakRef(created);
      idleByKey.set(key, ref);
      idleRegistry?.register(created, { key, ref });
      return created.handle as LiveView<Q>;
    },

    close(): void {
      if (managerClosed) return;
      managerClosed = true;
      const err = closedError();
      closeAllViewsTerminally(err);
      for (const ref of idleByKey.values()) {
        const view = ref.deref();
        if (view !== undefined && view.lifecycle !== "closed") {
          view.lifecycle = "closed";
          view.status = "closed";
          view.error = err;
          view.more = false;
          clearSubscriptions(view);
        }
      }
      idleByKey.clear();
    },
  };
}

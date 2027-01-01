import {
  TingError,
  abortError,
  networkError,
  parseErrorResponse,
  withIdempotencyKey,
} from "./error.js";
import { normalizeHeaders, normalizeV1Path, randomId } from "./http.js";
import { createLiveManager, type LiveOptions, type LiveView } from "./live.js";
import type { TingRequest, TingResponse, Transport } from "./transport.js";
import type {
  Actor,
  ActorCommand,
  ActorProfile,
  ListServicesParams,
  PublishedActor,
  AddSubscriptionParams,
  AddSubscriptionResult,
  ArchiveTingResult,
  CloseIdentityResult,
  ConnectionLease,
  CopyResourceParams,
  CopyResult,
  CreateTingParams,
  CreateWorkflowParams,
  CursorPage,
  ExecParams,
  ExecResult,
  FeedDelivery,
  FeedEvent,
  FeedPollResult,
  FeedReferenceView,
  FeedSubscriptionsView,
  FileCommitParams,
  FileCommitResult,
  FileDeleteParams,
  FileDeleteResult,
  FileGetParams,
  FileGetResult,
  FilePutParams,
  FilePutResult,
  FileVersion,
  FileVersionsResult,
  HistoryChangedResult,
  HistoryCurrentResult,
  HistoryDiffResult,
  HistoryRangeParams,
  HistoryShowParams,
  HistoryShowResult,
  HoldConnectionParams,
  JoinParams,
  LedgerEvent,
  ListActorsParams,
  ListFeedParams,
  ListMessagesParams,
  ListSubscriptionsParams,
  ListTingsParams,
  ListWorkflowsParams,
  ListWorkflowsResult,
  MeCloseParams,
  MeGetParams,
  MeStatus,
  MeUpdateParams,
  MessageDetail,
  PollFeedParams,
  QueryResult,
  QueryRow,
  RemoveSubscriptionResult,
  ReplyMessageParams,
  RequestOptions,
  ResourceMeta,
  RestoreResourceParams,
  RestrictManifest,
  RestrictedTokenResult,
  SearchResourcesParams,
  SearchResult,
  SendMessageParams,
  SendMessageResult,
  SetFieldsParams,
  StartWorkflowParams,
  StructureCreateParams,
  StructureCreateResult,
  StructureGetParams,
  StructureGetResult,
  StructureValidateResult,
  SubscriptionItem,
  Ting,
  TingQuery,
  UpdateTingParams,
  UpdateWorkflowParams,
  Workflow,
  WriteOptions,
} from "./types.js";

const DEFAULT_RETRIES = 3;
const DEFAULT_RETRY_DELAY_MS = 100;
const DEFAULT_RENEW_INTERVAL_MS = 10_000;
const DEFAULT_LEASE_TTL_MS = 45_000;

const RECEIPT_WRITE_RE =
  /^\/v1\/tings\/[^/]+\/(?:messages|exec|copy|subscriptions|resources|transfers\/[^/]+\/commit)$/;

export interface CreateClientOptions {
  transport: Transport;
  /** Max retries after a lost response or HTTP 503 for reads and receipt-backed writes. Default: 3. */
  retries?: number;
  /** Base delay in ms for exponential retry backoff. Default: 100. */
  retryDelayMs?: number;
  /** Timing configuration for live views. */
  live?: LiveOptions;
  /**
   * Called when `tingd` returns an `X-Ting-Warning` response header (such as
   * deprecated slug warnings or unconnected-sender notices) or live frame warnings.
   */
  onWarning?: (warning: string) => void;
}

export interface RawRequestOptions extends WriteOptions {}

export interface TingScope {
  readonly ting: string;
  join(params?: JoinParams, options?: RequestOptions): Promise<MeStatus>;
  leave(options?: RequestOptions): Promise<MeStatus>;
  exec(params: string | ExecParams, options?: WriteOptions): Promise<ExecResult>;
  readonly files: {
    get(path: string, params?: FileGetParams, options?: RequestOptions): Promise<FileGetResult>;
    put(
      path: string,
      content: string | Uint8Array,
      params?: FilePutParams,
      options?: WriteOptions,
    ): Promise<FilePutResult>;
    delete(
      path: string,
      params?: FileDeleteParams,
      options?: WriteOptions,
    ): Promise<FileDeleteResult>;
    commit(params: FileCommitParams, options?: WriteOptions): Promise<FileCommitResult>;
  };
  readonly resources: {
    meta(target: string, options?: RequestOptions): Promise<ResourceMeta>;
    setFields(
      target: string,
      params: SetFieldsParams,
      options?: WriteOptions,
    ): Promise<ResourceMeta>;
    search(params?: SearchResourcesParams, options?: RequestOptions): Promise<SearchResult>;
    archive(target: string, options?: WriteOptions): Promise<ResourceMeta>;
    restore(params: RestoreResourceParams, options?: WriteOptions): Promise<ResourceMeta>;
    copy(params: CopyResourceParams, options?: WriteOptions): Promise<CopyResult>;
  };
  readonly messages: {
    list(params?: ListMessagesParams, options?: RequestOptions): Promise<QueryResult<LedgerEvent>>;
    get(id: string, options?: RequestOptions): Promise<MessageDetail>;
    send(params: SendMessageParams, options?: WriteOptions): Promise<SendMessageResult>;
    reply(params: ReplyMessageParams, options?: WriteOptions): Promise<SendMessageResult>;
  };
  readonly workflows: {
    list(params?: ListWorkflowsParams, options?: RequestOptions): Promise<ListWorkflowsResult>;
    get(id: string, options?: RequestOptions): Promise<Workflow>;
    create(params: CreateWorkflowParams, options?: WriteOptions): Promise<Workflow>;
    start(params: StartWorkflowParams, options?: WriteOptions): Promise<Workflow>;
    claim(id: string, options?: WriteOptions): Promise<Workflow>;
    update(id: string, params: UpdateWorkflowParams, options?: WriteOptions): Promise<Workflow>;
  };
  readonly subscriptions: {
    list(
      params?: ListSubscriptionsParams,
      options?: RequestOptions,
    ): Promise<CursorPage<SubscriptionItem>>;
    add(params: AddSubscriptionParams, options?: WriteOptions): Promise<AddSubscriptionResult>;
    remove(id: string, options?: WriteOptions): Promise<RemoveSubscriptionResult>;
  };
  readonly history: {
    current(options?: RequestOptions): Promise<HistoryCurrentResult>;
    changed(params: HistoryRangeParams, options?: RequestOptions): Promise<HistoryChangedResult>;
    diff(params: HistoryRangeParams, options?: RequestOptions): Promise<HistoryDiffResult>;
    show(params: HistoryShowParams, options?: RequestOptions): Promise<HistoryShowResult>;
    versions(
      target: string,
      params?: undefined,
      options?: RequestOptions,
    ): Promise<FileVersionsResult>;
    versions(
      target: string,
      params: { revision?: undefined },
      options?: RequestOptions,
    ): Promise<FileVersionsResult>;
    versions(
      target: string,
      params: { revision: number },
      options?: RequestOptions,
    ): Promise<FileVersion>;
    versions(
      target: string,
      params?: { revision?: number },
      options?: RequestOptions,
    ): Promise<FileVersionsResult | FileVersion>;
  };
  readonly structure: {
    get(params?: StructureGetParams, options?: RequestOptions): Promise<StructureGetResult>;
    validate(options?: RequestOptions): Promise<StructureValidateResult>;
    create(
      params: StructureCreateParams,
      options?: WriteOptions,
    ): Promise<StructureCreateResult>;
  };
}

export interface TingClient {
  readonly transport: Transport;
  readonly me: {
    joinAll(params?: JoinParams, options?: RequestOptions): Promise<MeStatus>;
    declare(commands: ActorCommand[], options?: RequestOptions): Promise<MeStatus>;
    get(params?: MeGetParams, options?: RequestOptions): Promise<MeStatus>;
    update(params: MeUpdateParams, options?: RequestOptions): Promise<MeStatus>;
    close(params?: MeCloseParams, options?: RequestOptions): Promise<CloseIdentityResult>;
  };
  readonly tings: {
    list(params?: ListTingsParams, options?: RequestOptions): Promise<CursorPage<Ting>>;
    get(ting: string, options?: RequestOptions): Promise<Ting>;
    create(params: CreateTingParams, options?: RequestOptions): Promise<Ting>;
    update(ting: string, params: UpdateTingParams, options?: RequestOptions): Promise<Ting>;
    archive(ting: string, options?: RequestOptions): Promise<ArchiveTingResult>;
  };
  readonly services: {
    list(params?: ListServicesParams, options?: RequestOptions): Promise<CursorPage<PublishedActor>>;
    publish(slug: string, options?: RequestOptions): Promise<MeStatus>;
    unpublish(slug: string, options?: RequestOptions): Promise<MeStatus>;
  };
  readonly actors: {
    get(actor: string, options?: RequestOptions): Promise<ActorProfile>;
    list(params?: ListActorsParams, options?: RequestOptions): Promise<CursorPage<Actor>>;
  };
  readonly feed: {
    list(params?: ListFeedParams, options?: RequestOptions): Promise<CursorPage<FeedEvent>>;
    get(
      ordinal: number,
      params?: undefined,
      options?: RequestOptions,
    ): Promise<FeedDelivery>;
    get(
      ordinal: number,
      params: { view?: undefined },
      options?: RequestOptions,
    ): Promise<FeedDelivery>;
    get(
      ordinal: number,
      params: { view: "subscriptions" },
      options?: RequestOptions,
    ): Promise<FeedSubscriptionsView>;
    get(
      ordinal: number,
      params: { view: "reference" },
      options?: RequestOptions,
    ): Promise<FeedReferenceView>;
    get(
      ordinal: number,
      params?: { view?: "subscriptions" | "reference" },
      options?: RequestOptions,
    ): Promise<FeedDelivery | FeedSubscriptionsView | FeedReferenceView>;
    poll(params?: PollFeedParams, options?: RequestOptions): Promise<FeedPollResult | null>;
  };
  readonly connection: {
    hold(params?: HoldConnectionParams, options?: RequestOptions): Promise<ConnectionLease>;
  };
  query<Q extends TingQuery>(
    query: Q,
    options?: RequestOptions,
  ): Promise<QueryResult<QueryRow<Q>>>;
  live<Q extends TingQuery>(query: Q): LiveView<Q>;
  restrict(manifest: RestrictManifest, options?: RequestOptions): Promise<RestrictedTokenResult>;
  request<T = unknown>(req: TingRequest, options?: RawRequestOptions): Promise<T>;
  in(ting: string): TingScope;
  /**
   * Close all live views and the live socket immediately, stop timers and retries,
   * and release any held connection leases (best-effort). Safe to call more than once.
   * Subsequent requests and live subscriptions fail with `TingError` (`code: "closed"`).
   */
  close(): Promise<void>;
}

function compactObject(obj: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(obj)) {
    if (value !== undefined) {
      out[key] = value;
    }
  }
  return out;
}

function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) {
    return Promise.reject(abortError(signal.reason));
  }
  if (ms <= 0) return Promise.resolve();
  return new Promise<void>((resolve, reject) => {
    const onAbort = () => {
      clearTimeout(timer);
      reject(abortError(signal?.reason));
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

function backoffDelay(baseMs: number, attempt: number): number {
  const exp = baseMs * Math.pow(2, attempt);
  const jitter = 0.5 + Math.random() * 0.5;
  return Math.round(exp * jitter);
}

const FILE_ITEM_ROUTE_RE = /^\/v1\/tings\/[^/]+\/files\/.+$/;
const FILE_BATCH_ROUTE_RE = /^\/v1\/tings\/[^/]+\/files$/;
const IDEMPOTENCY_KEY_RE = /^[\x21-\x7e]{1,160}$/;

function isReceiptWriteRoute(method: string, path: string): boolean {
  const qIndex = path.indexOf("?");
  const rawPath = qIndex === -1 ? path : path.slice(0, qIndex);
  const normalized = normalizeV1Path(rawPath);
  if (method === "PUT" || method === "DELETE") {
    return FILE_ITEM_ROUTE_RE.test(normalized);
  }
  if (method !== "POST") return false;
  return RECEIPT_WRITE_RE.test(normalized) || FILE_BATCH_ROUTE_RE.test(normalized);
}

function encodeFilePath(path: string): string {
  const trimmed = path.replace(/^\/+/, "");
  if (trimmed.length === 0) return "";
  const segments = trimmed.split("/");
  for (const segment of segments) {
    if (segment === "." || segment === "..") {
      throw new TingError({
        status: 422,
        code: "invalid_input",
        message: "File path must not contain '.' or '..' segments",
      });
    }
  }
  return segments.map((segment) => encodeURIComponent(segment)).join("/");
}

function formatStrongEtag(value: string): string {
  return value.startsWith("\"") && value.endsWith("\"") ? value : `"${value}"`;
}

function formatIfNoneMatch(value: string | string[]): string {
  const items = Array.isArray(value) ? value : [value];
  return items
    .map((item) => {
      const trimmed = item.trim();
      if (
        trimmed === "*" ||
        (trimmed.startsWith("\"") && trimmed.endsWith("\"")) ||
        trimmed.startsWith("W/\"")
      ) {
        return trimmed;
      }
      return `"${trimmed}"`;
    })
    .join(", ");
}

function parseEtagHash(etag: string | null): string | null {
  if (etag === null) return null;
  const match = /^"([0-9a-f]{64})"$/.exec(etag.trim());
  return match !== null ? match[1]! : null;
}

function isReadRoute(method: string, path: string): boolean {
  if (method === "GET" || method === "HEAD") return true;
  if (method !== "POST") return false;
  const qIndex = path.indexOf("?");
  const rawPath = qIndex === -1 ? path : path.slice(0, qIndex);
  return normalizeV1Path(rawPath) === "/v1/query";
}

function encodeSegment(segment: string): string {
  if (segment === "." || segment === "..") {
    throw new TingError({
      status: 422,
      code: "invalid_input",
      message: `Invalid path segment "${segment}"`,
    });
  }
  return encodeURIComponent(segment);
}

export function createClient(options: CreateClientOptions): TingClient {
  const { transport, onWarning } = options;
  const maxRetries = Math.max(0, options.retries ?? DEFAULT_RETRIES);
  const retryDelayMs = Math.max(0, options.retryDelayMs ?? DEFAULT_RETRY_DELAY_MS);

  function emitWarning(warning: string): void {
    if (onWarning === undefined || warning.length === 0) return;
    try {
      onWarning(warning);
    } catch {
      // Never let a warning listener fail a completed request.
    }
  }
  const CLOSE_LEASE_TIMEOUT_MS = 3_000;
  let closed = false;
  let closePromise: Promise<void> | undefined;
  let closeDeadlineAbort: AbortController | undefined;
  const clientAbort = new AbortController();
  const heldLeases = new Set<ConnectionLease>();
  const pendingHolds = new Set<Promise<void>>();

  function closedError(): TingError {
    return new TingError({
      status: 409,
      code: "closed",
      message: "Client is closed",
    });
  }

  function signalAbortError(
    reqSignal: AbortSignal | undefined,
    combinedSignal: AbortSignal | undefined,
    allowWhileClosing: boolean,
  ): TingError {
    if (reqSignal?.aborted) {
      return abortError(reqSignal.reason);
    }
    if (!allowWhileClosing && clientAbort.signal.aborted) {
      return closedError();
    }
    return abortError(combinedSignal?.reason);
  }

  async function executeResponse(
    req: TingRequest,
    policy: {
      retryable: boolean;
      idempotencyKey?: string;
      allow304?: boolean;
      allowWhileClosing?: boolean;
    },
  ): Promise<TingResponse> {
    const { retryable, idempotencyKey, allow304 = false, allowWhileClosing = false } = policy;
    if (closed && !allowWhileClosing) {
      throw closedError();
    }
    const signal =
      allowWhileClosing
        ? req.signal
        : req.signal !== undefined && typeof AbortSignal.any === "function"
          ? AbortSignal.any([req.signal, clientAbort.signal])
          : req.signal ?? clientAbort.signal;

    if (idempotencyKey !== undefined) {
      if (!IDEMPOTENCY_KEY_RE.test(idempotencyKey)) {
        throw new TingError({
          status: 422,
          code: "invalid_input",
          message: "Idempotency-Key must be 1–160 visible ASCII characters without whitespace",
        });
      }
    }

    const headers = normalizeHeaders(
      req.headers,
      idempotencyKey !== undefined ? { "idempotency-key": idempotencyKey } : undefined,
    );
    const requestToSend: TingRequest = {
      ...req,
      ...(Object.keys(headers).length > 0 ? { headers } : {}),
      signal,
    };

    let outcomeUnknown = false;
    const attachKey = (err: TingError): TingError =>
      outcomeUnknown && idempotencyKey !== undefined
        ? withIdempotencyKey(err, idempotencyKey)
        : err;

    for (let attempt = 0; ; attempt += 1) {
      if (signal?.aborted) {
        throw attachKey(signalAbortError(req.signal, signal, allowWhileClosing));
      }

      let response;
      try {
        response = await transport.request(requestToSend);
      } catch (rawErr) {
        let err: TingError;
        if (rawErr instanceof TingError) {
          err = rawErr;
        } else if (signal?.aborted) {
          err = signalAbortError(req.signal, signal, allowWhileClosing);
        } else {
          err = networkError(rawErr);
        }

        if (
          err.code === "aborted" &&
          !allowWhileClosing &&
          clientAbort.signal.aborted &&
          !req.signal?.aborted
        ) {
          err = closedError();
        }

        if (err.code === "network" || err.code === "aborted" || err.code === "closed") {
          outcomeUnknown = true;
        }

        if (err.code === "aborted" || err.code === "closed") {
          throw attachKey(err);
        }

        if (err.code === "network" && retryable && attempt < maxRetries) {
          try {
            await sleep(backoffDelay(retryDelayMs, attempt), signal);
          } catch (sleepErr) {
            if (!allowWhileClosing && clientAbort.signal.aborted && !req.signal?.aborted) {
              throw attachKey(closedError());
            }
            if (sleepErr instanceof TingError) {
              throw attachKey(sleepErr);
            }
            throw sleepErr;
          }
          continue;
        }

        throw attachKey(err);
      }

      if (closed && !allowWhileClosing) {
        outcomeUnknown = true;
        throw attachKey(closedError());
      }

      if ((response.status >= 200 && response.status < 300) || (allow304 && response.status === 304)) {
        const warning = response.headers.get("x-ting-warning");
        if (warning !== null && warning.length > 0) {
          emitWarning(warning);
        }
        return response;
      }

      if (response.status >= 500) {
        outcomeUnknown = true;
      }

      const err = parseErrorResponse(response.status, response.body);

      if (response.status === 503 && retryable && attempt < maxRetries) {
        try {
          await sleep(backoffDelay(retryDelayMs, attempt), signal);
        } catch (sleepErr) {
          if (!allowWhileClosing && clientAbort.signal.aborted && !req.signal?.aborted) {
            throw attachKey(closedError());
          }
          if (sleepErr instanceof TingError) {
            throw attachKey(sleepErr);
          }
          throw sleepErr;
        }
        continue;
      }

      throw attachKey(err);
    }
  }

  async function execute<T>(
    req: TingRequest,
    policy: { retryable: boolean; idempotencyKey?: string; allowWhileClosing?: boolean },
  ): Promise<T> {
    const response = await executeResponse(req, policy);
    return response.body as T;
  }

  function callRead<T>(req: Omit<TingRequest, "signal">, opts?: RequestOptions): Promise<T> {
    return execute<T>({ ...req, signal: opts?.signal }, { retryable: true });
  }

  function callWrite<T>(req: Omit<TingRequest, "signal">, opts?: RequestOptions): Promise<T> {
    return execute<T>({ ...req, signal: opts?.signal }, { retryable: false });
  }

  function callIdempotentWrite<T>(
    req: Omit<TingRequest, "signal">,
    opts?: WriteOptions,
  ): Promise<T> {
    const idempotencyKey = opts?.idempotencyKey ?? randomId();
    return execute<T>(
      { ...req, signal: opts?.signal },
      { retryable: true, idempotencyKey },
    );
  }

  async function holdConnection(
    params: HoldConnectionParams = {},
    opts?: RequestOptions,
  ): Promise<ConnectionLease> {
    if (closed) {
      throw closedError();
    }
    const instance = params.instance ?? randomId();
    const renewIntervalMs = params.renewIntervalMs ?? DEFAULT_RENEW_INTERVAL_MS;
    const leaseTtlMs = DEFAULT_LEASE_TTL_MS;
    const renewTimeoutMs = params.renewTimeoutMs ?? Math.max(50, Math.min(renewIntervalMs, 10_000));
    const body = compactObject({
      instance,
      route: params.route,
      tings: params.tings,
      name: params.name,
      description: params.description,
      kind: params.kind,
    });

    let resolvePending!: () => void;
    const pendingEntry = new Promise<void>((resolve) => {
      resolvePending = resolve;
    });
    pendingHolds.add(pendingEntry);

    let status: MeStatus;
    try {
      // Do not abort /connect via clientAbort: the server may already have granted
      // a lease whose ID we need in order to release it if close() happens in flight.
      // opts.signal applies only to acquiring the lease, matching every other method.
      status = await execute<MeStatus>(
        { method: "POST", path: "/connect", body, signal: opts?.signal },
        { retryable: false, allowWhileClosing: true },
      );
    } catch (err) {
      pendingHolds.delete(pendingEntry);
      resolvePending();
      if (closed && !opts?.signal?.aborted) {
        throw closedError();
      }
      throw err;
    }

    const lease = status.lease;
    if (typeof lease !== "string" || lease.length === 0) {
      pendingHolds.delete(pendingEntry);
      resolvePending();
      throw new TingError({
        status: 500,
        code: "invalid_response",
        message: "Server did not return a connector lease",
      });
    }

    if (closed) {
      try {
        const releaseSignal =
          closeDeadlineAbort !== undefined
            ? closeDeadlineAbort.signal
            : typeof AbortSignal.timeout === "function"
              ? AbortSignal.timeout(CLOSE_LEASE_TIMEOUT_MS)
              : undefined;
        await executeResponse(
          {
            method: "DELETE",
            path: "/connection",
            headers: { "x-ting-lease": lease },
            signal: releaseSignal,
          },
          { retryable: false, allowWhileClosing: true },
        );
      } catch {
        // Best-effort cleanup of a lease granted while closing.
      } finally {
        pendingHolds.delete(pendingEntry);
        resolvePending();
      }
      throw closedError();
    }

    let active = true;
    let released = false;
    let releasing = false;
    let releaseInFlight: Promise<void> | undefined;
    let renewing = false;
    let lastRenewedAt = Date.now();
    let currentStatus = status;

    const stopTimer = () => {
      clearInterval(timer);
    };

    const failLease = (err: TingError) => {
      if (!active) return;
      active = false;
      stopTimer();
      heldLeases.delete(handle);
      params.onLost?.(err);
    };

    const renewOnce = async () => {
      if (!active || renewing || releasing || releaseInFlight !== undefined) return;
      renewing = true;
      try {
        // Renewal is idempotent (extends expiry for the same lease generation),
        // so retry transient network/503 errors within the per-renewal timeout.
        const renewSignal =
          typeof AbortSignal.timeout === "function"
            ? AbortSignal.timeout(renewTimeoutMs)
            : undefined;
        const nextStatus = await callRead<MeStatus>(
          {
            method: "POST",
            path: "/connection/renew",
            body: {},
            headers: { "x-ting-lease": lease },
          },
          { signal: renewSignal },
        );
        if (!active || releasing || releaseInFlight !== undefined) return;
        currentStatus = nextStatus;
        lastRenewedAt = Date.now();
      } catch (err) {
        if (!active || releasing || releaseInFlight !== undefined) return;
        const tingErr = err instanceof TingError ? err : networkError(err);
        const terminalStatus =
          tingErr.status === 401 ||
          tingErr.status === 403 ||
          tingErr.status === 409 ||
          tingErr.status === 410;
        const expired = Date.now() - lastRenewedAt >= leaseTtlMs;
        if (terminalStatus || expired) {
          failLease(tingErr);
        }
      } finally {
        renewing = false;
      }
    };

    const release = (releaseOpts?: RequestOptions): Promise<void> => {
      if (released) return Promise.resolve();
      if (!active) {
        released = true;
        stopTimer();
        return Promise.resolve();
      }
      if (releaseInFlight !== undefined) return releaseInFlight;

      // Stop background renewals immediately once release is requested so a failed
      // release does not keep the actor connected indefinitely, while still allowing
      // callers to retry release().
      releasing = true;
      stopTimer();

      const promise = (async () => {
        try {
          await executeResponse(
            {
              method: "DELETE",
              path: "/connection",
              headers: { "x-ting-lease": lease },
              signal: releaseOpts?.signal,
            },
            { retryable: false, allowWhileClosing: true },
          );
          released = true;
          active = false;
          stopTimer();
        } catch (err) {
          if (err instanceof TingError && err.code === "stale_lease") {
            released = true;
            active = false;
            stopTimer();
            return;
          }
          throw err;
        } finally {
          releaseInFlight = undefined;
        }
      })();
      releaseInFlight = promise;
      return promise;
    };

    const timer = setInterval(() => {
      void renewOnce();
    }, renewIntervalMs);
    (timer as { unref?: () => void }).unref?.();

    const handle: ConnectionLease = {
      get lease() {
        return lease;
      },
      get instance() {
        return instance;
      },
      get status() {
        return currentStatus;
      },
      get active() {
        return active;
      },
      async release(releaseOpts?: RequestOptions): Promise<void> {
        try {
          await release(releaseOpts);
        } finally {
          if (!active) {
            heldLeases.delete(handle);
          }
        }
      },
    };
    heldLeases.add(handle);
    pendingHolds.delete(pendingEntry);
    resolvePending();

    if (typeof Symbol.asyncDispose === "symbol") {
      (handle as ConnectionLease & { [Symbol.asyncDispose]?: () => Promise<void> })[
        Symbol.asyncDispose
      ] = () => handle.release();
    }

    return handle;
  }

  function scope(ting: string): TingScope {
    const seg = encodeSegment(ting);
    const basePath = `/tings/${seg}`;

    function postResourceRead<T>(body: Record<string, unknown>, opts?: RequestOptions): Promise<T> {
      return callRead<T>({ method: "POST", path: `${basePath}/resources`, body }, opts);
    }

    function postResourceWrite<T>(body: Record<string, unknown>, opts?: WriteOptions): Promise<T> {
      return callIdempotentWrite<T>({ method: "POST", path: `${basePath}/resources`, body }, opts);
    }

    function versions(
      target: string,
      params?: undefined,
      opts?: RequestOptions,
    ): Promise<FileVersionsResult>;
    function versions(
      target: string,
      params: { revision?: undefined },
      opts?: RequestOptions,
    ): Promise<FileVersionsResult>;
    function versions(
      target: string,
      params: { revision: number },
      opts?: RequestOptions,
    ): Promise<FileVersion>;
    function versions(
      target: string,
      params?: { revision?: number },
      opts?: RequestOptions,
    ): Promise<FileVersionsResult | FileVersion>;
    function versions(
      target: string,
      params?: { revision?: number },
      opts?: RequestOptions,
    ): Promise<FileVersionsResult | FileVersion> {
      if (params?.revision !== undefined) {
        return postResourceRead<FileVersion>(
          { op: "history", target, revision: params.revision },
          opts,
        );
      }
      return postResourceRead<FileVersionsResult>({ op: "history", target }, opts);
    }

    return {
      ting,

      join(params?: JoinParams, opts?: RequestOptions): Promise<MeStatus> {
        return callWrite<MeStatus>(
          {
            method: "PUT",
            path: `${basePath}/join`,
            body: params !== undefined ? compactObject({ ...params }) : {},
          },
          opts,
        );
      },

      leave(opts?: RequestOptions): Promise<MeStatus> {
        return callWrite<MeStatus>({ method: "DELETE", path: `${basePath}/join` }, opts);
      },

      exec(params: string | ExecParams, opts?: WriteOptions): Promise<ExecResult> {
        const execParams: ExecParams = typeof params === "string" ? { script: params } : params;
        const body = compactObject({
          script: execParams.script,
          read_only: execParams.read_only,
          message: execParams.message,
        });
        if (execParams.read_only === true) {
          return callRead<ExecResult>({ method: "POST", path: `${basePath}/exec`, body }, opts);
        }
        return callIdempotentWrite<ExecResult>(
          { method: "POST", path: `${basePath}/exec`, body },
          opts,
        );
      },

      files: {
        async get(
          path: string,
          params?: FileGetParams,
          opts?: RequestOptions,
        ): Promise<FileGetResult> {
          const headers: Record<string, string> = {};
          if (params?.ifNoneMatch !== undefined) {
            headers["if-none-match"] = formatIfNoneMatch(params.ifNoneMatch);
          }
          const response = await executeResponse(
            {
              method: "GET",
              path: `${basePath}/files/${encodeFilePath(path)}`,
              headers,
              responseType: "bytes",
              signal: opts?.signal,
            },
            { retryable: true, allow304: true },
          );
          const etag = response.headers.get("etag");
          const blake3 = parseEtagHash(etag);
          if (response.status === 304) {
            return {
              notModified: true,
              bytes: null,
              etag,
              blake3,
              contentType: null,
            };
          }
          const bytes =
            response.body instanceof Uint8Array
              ? response.body
              : typeof response.body === "string"
                ? new TextEncoder().encode(response.body)
                : new Uint8Array(0);
          return {
            notModified: false,
            bytes,
            text() {
              return new TextDecoder().decode(bytes);
            },
            etag,
            blake3,
            contentType: response.headers.get("content-type"),
          };
        },

        async put(
          path: string,
          content: string | Uint8Array,
          params?: FilePutParams,
          opts?: WriteOptions,
        ): Promise<FilePutResult> {
          if (params?.ifMatch !== undefined && params.createOnly) {
            throw new TingError({
              status: 422,
              code: "invalid_input",
              message: "Cannot combine ifMatch and createOnly on files.put",
            });
          }
          const headers: Record<string, string> = {};
          if (params?.ifMatch !== undefined) {
            headers["if-match"] = formatStrongEtag(params.ifMatch);
          }
          if (params?.createOnly) {
            headers["if-none-match"] = "*";
          }
          const bytes =
            content instanceof Uint8Array ? content : new TextEncoder().encode(content);
          const idempotencyKey = opts?.idempotencyKey ?? randomId();
          const response = await executeResponse(
            {
              method: "PUT",
              path: `${basePath}/files/${encodeFilePath(path)}`,
              body: bytes,
              headers,
              signal: opts?.signal,
            },
            { retryable: true, idempotencyKey },
          );
          const body = response.body as Omit<FilePutResult, "etag">;
          return {
            ...body,
            etag: response.headers.get("etag"),
          };
        },

        async delete(
          path: string,
          params?: FileDeleteParams,
          opts?: WriteOptions,
        ): Promise<FileDeleteResult> {
          const headers: Record<string, string> = {};
          if (params?.ifMatch !== undefined) {
            headers["if-match"] = formatStrongEtag(params.ifMatch);
          }
          return callIdempotentWrite<FileDeleteResult>(
            {
              method: "DELETE",
              path: `${basePath}/files/${encodeFilePath(path)}`,
              headers,
            },
            opts,
          );
        },

        commit(params: FileCommitParams, opts?: WriteOptions): Promise<FileCommitResult> {
          const changes = params.changes.map((change) => {
            if (change.op === "put") {
              return compactObject({
                op: "put",
                path: change.path,
                content: change.content,
                if_match: change.ifMatch,
              });
            }
            if (change.op === "delete") {
              return compactObject({
                op: "delete",
                path: change.path,
                if_match: change.ifMatch,
              });
            }
            return {
              op: "check",
              path: change.path,
              if_match: change.ifMatch,
            };
          });
          const body = compactObject({
            message: params.message,
            changes,
          });
          return callIdempotentWrite<FileCommitResult>(
            {
              method: "POST",
              path: `${basePath}/files`,
              body,
            },
            opts,
          );
        },
      },

      resources: {
        meta(target: string, opts?: RequestOptions): Promise<ResourceMeta> {
          return postResourceRead<ResourceMeta>({ op: "meta", target }, opts);
        },

        setFields(
          target: string,
          params: SetFieldsParams,
          opts?: WriteOptions,
        ): Promise<ResourceMeta> {
          const set =
            params.fields !== undefined
              ? Object.entries(params.fields).map(([key, value]) => `${key}=${value}`)
              : [];
          const body = compactObject({
            op: "meta",
            target,
            set: set.length > 0 ? set : undefined,
            owner: params.owner,
          });
          return postResourceWrite<ResourceMeta>(body, opts);
        },

        search(params: SearchResourcesParams = {}, opts?: RequestOptions): Promise<SearchResult> {
          const body = compactObject({
            op: "search",
            text: params.text,
            scope: params.scope,
            ext: params.ext,
            kind: params.kind,
            owner: params.owner,
            assigned_to: params.assigned_to,
            subscribed_by: params.subscribed_by,
            state: params.state,
            sort: params.sort,
            reverse: params.reverse,
            created_since: params.created_since,
            updated_since: params.updated_since,
            all: params.all,
          });
          return postResourceRead<SearchResult>(body, opts);
        },

        archive(target: string, opts?: WriteOptions): Promise<ResourceMeta> {
          return postResourceWrite<ResourceMeta>({ op: "archive", target }, opts);
        },

        restore(params: RestoreResourceParams, opts?: WriteOptions): Promise<ResourceMeta> {
          const body = compactObject({
            op: "restore",
            target: params.target,
            revision: params.revision,
            dest: params.dest,
          });
          return postResourceWrite<ResourceMeta>(body, opts);
        },

        copy(params: CopyResourceParams, opts?: WriteOptions): Promise<CopyResult> {
          const body = compactObject({
            source: params.source,
            dest: params.dest,
            recursive: params.recursive,
            at: params.at,
            message: params.message,
          });
          return callIdempotentWrite<CopyResult>(
            { method: "POST", path: `${basePath}/copy`, body },
            opts,
          );
        },
      },

      messages: {
        list(
          params: ListMessagesParams = {},
          opts?: RequestOptions,
        ): Promise<QueryResult<LedgerEvent>> {
          return callRead<QueryResult<LedgerEvent>>(
            {
              method: "GET",
              path: `${basePath}/messages`,
              query: {
                after: params.after,
                before: params.before,
                from: params.from,
                to: params.to,
                thread: params.thread,
                search: params.search,
                since: params.since,
                until: params.until,
                bodies: params.bodies,
                limit: params.limit,
              },
            },
            opts,
          );
        },

        async get(id: string, opts?: RequestOptions): Promise<MessageDetail> {
          return callRead<MessageDetail>(
            { method: "GET", path: `${basePath}/messages/${encodeSegment(id)}` },
            opts,
          );
        },

        send(params: SendMessageParams, opts?: WriteOptions): Promise<SendMessageResult> {
          const body = compactObject({
            to: params.to,
            command: params.command,
            tldr: params.tldr,
            body: params.body,
          });
          return callIdempotentWrite<SendMessageResult>(
            { method: "POST", path: `${basePath}/messages`, body },
            opts,
          );
        },

        reply(params: ReplyMessageParams, opts?: WriteOptions): Promise<SendMessageResult> {
          const replyTo = params.reply_to.includes(".")
            ? params.reply_to
            : `${ting}.${params.reply_to}`;
          const body = compactObject({
            reply_to: replyTo,
            result: params.result,
            tldr: params.tldr,
            body: params.body,
          });
          return callIdempotentWrite<SendMessageResult>(
            { method: "POST", path: `${basePath}/messages`, body },
            opts,
          );
        },
      },

      workflows: {
        list(
          params: ListWorkflowsParams = {},
          opts?: RequestOptions,
        ): Promise<ListWorkflowsResult> {
          return postResourceRead<ListWorkflowsResult>(
            {
              op: "workflow",
              query: compactObject({
                kind: "list",
                glob: params.glob,
                all: params.all,
                state: params.state,
                assigned_to: params.assigned_to,
                unassigned: params.unassigned,
              }),
            },
            opts,
          );
        },

        get(id: string, opts?: RequestOptions): Promise<Workflow> {
          return postResourceRead<Workflow>(
            { op: "workflow", query: { kind: "show", id } },
            opts,
          );
        },

        create(params: CreateWorkflowParams, opts?: WriteOptions): Promise<Workflow> {
          return postResourceWrite<Workflow>(
            {
              op: "workflow",
              query: compactObject({
                kind: "create",
                target: params.target,
                content: params.content,
                type: params.type,
                description: params.description,
                assign: params.assign,
                state: params.state,
                claim: params.claim,
              }),
            },
            opts,
          );
        },

        start(params: StartWorkflowParams, opts?: WriteOptions): Promise<Workflow> {
          return postResourceWrite<Workflow>(
            {
              op: "workflow",
              query: compactObject({
                kind: "start",
                target: params.target,
                type: params.type,
                description: params.description,
                assign: params.assign,
                state: params.state,
                claim: params.claim,
              }),
            },
            opts,
          );
        },

        claim(id: string, opts?: WriteOptions): Promise<Workflow> {
          return postResourceWrite<Workflow>(
            { op: "workflow", query: { kind: "claim", id } },
            opts,
          );
        },

        update(
          id: string,
          params: UpdateWorkflowParams,
          opts?: WriteOptions,
        ): Promise<Workflow> {
          return postResourceWrite<Workflow>(
            {
              op: "workflow",
              query: compactObject({
                kind: "update",
                id,
                assign: params.assign,
                state: params.state,
                description: params.description,
              }),
            },
            opts,
          );
        },
      },

      subscriptions: {
        list(
          params: ListSubscriptionsParams = {},
          opts?: RequestOptions,
        ): Promise<CursorPage<SubscriptionItem>> {
          return callRead<CursorPage<SubscriptionItem>>(
            {
              method: "GET",
              path: "/feed/subscriptions",
              query: {
                ting,
                matching: params.matching,
                limit: params.limit,
                cursor: params.cursor,
              },
            },
            opts,
          );
        },

        add(params: AddSubscriptionParams, opts?: WriteOptions): Promise<AddSubscriptionResult> {
          const body = compactObject({
            op: "subscribe",
            target: params.target,
            events: params.events,
            because: params.because,
          });
          return callIdempotentWrite<AddSubscriptionResult>(
            { method: "POST", path: `${basePath}/subscriptions`, body },
            opts,
          );
        },

        remove(id: string, opts?: WriteOptions): Promise<RemoveSubscriptionResult> {
          return callIdempotentWrite<RemoveSubscriptionResult>(
            {
              method: "POST",
              path: `${basePath}/subscriptions`,
              body: { op: "unsubscribe", id },
            },
            opts,
          );
        },
      },

      history: {
        current(opts?: RequestOptions): Promise<HistoryCurrentResult> {
          return postResourceRead<HistoryCurrentResult>(
            { op: "history", query: { kind: "current" } },
            opts,
          );
        },

        changed(
          params: HistoryRangeParams,
          opts?: RequestOptions,
        ): Promise<HistoryChangedResult> {
          return postResourceRead<HistoryChangedResult>(
            {
              op: "history",
              query: compactObject({
                kind: "changed",
                glob: params.glob,
                since: params.since,
                until: params.until,
              }),
            },
            opts,
          );
        },

        diff(params: HistoryRangeParams, opts?: RequestOptions): Promise<HistoryDiffResult> {
          return postResourceRead<HistoryDiffResult>(
            {
              op: "history",
              query: compactObject({
                kind: "diff",
                glob: params.glob,
                since: params.since,
                until: params.until,
              }),
            },
            opts,
          );
        },

        show(params: HistoryShowParams, opts?: RequestOptions): Promise<HistoryShowResult> {
          return postResourceRead<HistoryShowResult>(
            {
              op: "history",
              query: { kind: "show", target: params.target, at: params.at },
            },
            opts,
          );
        },

        versions,
      },

      structure: {
        get(params?: StructureGetParams, opts?: RequestOptions): Promise<StructureGetResult> {
          let body: Record<string, unknown>;
          if (params === undefined) {
            body = { op: "structure" };
          } else if (typeof params === "string") {
            body = { op: "structure", target: params };
          } else if (params.type !== undefined) {
            body = {
              op: "structure",
              query: compactObject({
                kind: "type",
                name: params.type,
                schema: params.schema,
              }),
            };
          } else if (params.template !== undefined) {
            body = {
              op: "structure",
              query: { kind: "template", name: params.template },
            };
          } else if (params.templates !== undefined) {
            body = {
              op: "structure",
              query: compactObject({
                kind: "templates",
                name: typeof params.templates === "string" ? params.templates : undefined,
              }),
            };
          } else {
            body = compactObject({
              op: "structure",
              target: params.target,
              schema: params.schema,
            });
          }
          return postResourceRead<StructureGetResult>(body, opts);
        },

        validate(opts?: RequestOptions): Promise<StructureValidateResult> {
          return postResourceRead<StructureValidateResult>(
            { op: "structure", query: { kind: "validate" } },
            opts,
          );
        },

        create(
          params: StructureCreateParams,
          opts?: WriteOptions,
        ): Promise<StructureCreateResult> {
          const parameters = Array.isArray(params.parameters)
            ? params.parameters
            : params.parameters !== undefined
              ? Object.entries(params.parameters).map(([key, value]) => `${key}=${value}`)
              : undefined;
          const body = {
            op: "structure",
            query: compactObject({
              kind: "create",
              name: params.name,
              target: params.target,
              template: params.template,
              dry_run: params.dry_run,
              parameters,
            }),
          };
          if (params.dry_run === true) {
            return postResourceRead<StructureCreateResult>(body, opts);
          }
          return postResourceWrite<StructureCreateResult>(body, opts);
        },
      },
    };
  }

  function meGet(params?: MeGetParams, opts?: RequestOptions): Promise<MeStatus> {
    return callRead<MeStatus>(
      {
        method: "GET",
        path: "/status",
        query: params?.view !== undefined ? { view: params.view } : undefined,
      },
      opts,
    );
  }

  function feedGet(
    ordinal: number,
    params?: undefined,
    opts?: RequestOptions,
  ): Promise<FeedDelivery>;
  function feedGet(
    ordinal: number,
    params: { view?: undefined },
    opts?: RequestOptions,
  ): Promise<FeedDelivery>;
  function feedGet(
    ordinal: number,
    params: { view: "subscriptions" },
    opts?: RequestOptions,
  ): Promise<FeedSubscriptionsView>;
  function feedGet(
    ordinal: number,
    params: { view: "reference" },
    opts?: RequestOptions,
  ): Promise<FeedReferenceView>;
  function feedGet(
    ordinal: number,
    params?: { view?: "subscriptions" | "reference" },
    opts?: RequestOptions,
  ): Promise<FeedDelivery | FeedSubscriptionsView | FeedReferenceView>;
  function feedGet(
    ordinal: number,
    params?: { view?: "subscriptions" | "reference" },
    opts?: RequestOptions,
  ): Promise<FeedDelivery | FeedSubscriptionsView | FeedReferenceView> {
    return callRead<FeedDelivery | FeedSubscriptionsView | FeedReferenceView>(
      {
        method: "GET",
        path: `/feed/${ordinal}`,
        query: params?.view !== undefined ? { view: params.view } : undefined,
      },
      opts,
    );
  }

  function runQuery<Q extends TingQuery>(
    query: Q,
    opts?: RequestOptions,
  ): Promise<QueryResult<QueryRow<Q>>> {
    return callRead<QueryResult<QueryRow<Q>>>(
      { method: "POST", path: "/query", body: query },
      opts,
    );
  }

  const liveManager = createLiveManager({
    transport,
    query: runQuery,
    options: options.live,
    onWarning: emitWarning,
  });

  return {
    transport,

    me: {
      get: meGet,

      joinAll(params: JoinParams = {}, opts?: RequestOptions): Promise<MeStatus> {
        return callWrite<MeStatus>(
          { method: "PUT", path: "/join-all", body: compactObject({ ...params }) },
          opts,
        );
      },

      declare(commands: ActorCommand[], opts?: RequestOptions): Promise<MeStatus> {
        return callWrite<MeStatus>({ method: "PUT", path: "/commands", body: { commands } }, opts);
      },

      update(params: MeUpdateParams, opts?: RequestOptions): Promise<MeStatus> {
        return callWrite<MeStatus>(
          { method: "POST", path: "/iam", body: compactObject({ ...params }) },
          opts,
        );
      },

      close(params?: MeCloseParams, opts?: RequestOptions): Promise<CloseIdentityResult> {
        return callWrite<CloseIdentityResult>(
          {
            method: "POST",
            path: "/iam/close",
            body: params !== undefined ? compactObject({ ...params }) : {},
          },
          opts,
        );
      },
    },

    tings: {
      list(params: ListTingsParams = {}, opts?: RequestOptions): Promise<CursorPage<Ting>> {
        return callRead<CursorPage<Ting>>(
          {
            method: "GET",
            path: "/tings",
            query: {
              filter: params.filter,
              limit: params.limit,
              cursor: params.cursor,
            },
          },
          opts,
        );
      },

      async get(ting: string, opts?: RequestOptions): Promise<Ting> {
        return callRead<Ting>({ method: "GET", path: `/tings/${encodeSegment(ting)}` }, opts);
      },

      create(params: CreateTingParams, opts?: RequestOptions): Promise<Ting> {
        return callWrite<Ting>(
          { method: "POST", path: "/tings", body: compactObject({ ...params }) },
          opts,
        );
      },

      async update(ting: string, params: UpdateTingParams, opts?: RequestOptions): Promise<Ting> {
        return callWrite<Ting>(
          {
            method: "PATCH",
            path: `/tings/${encodeSegment(ting)}`,
            body: compactObject({ ...params }),
          },
          opts,
        );
      },

      async archive(ting: string, opts?: RequestOptions): Promise<ArchiveTingResult> {
        return callWrite<ArchiveTingResult>(
          { method: "POST", path: `/tings/${encodeSegment(ting)}/archive`, body: {} },
          opts,
        );
      },
    },

    services: {
      list(params: ListServicesParams = {}, opts?: RequestOptions): Promise<CursorPage<PublishedActor>> {
        return callRead<CursorPage<PublishedActor>>(
          { method: "GET", path: "/services", query: { ...params } },
          opts,
        );
      },

      publish(slug: string, opts?: RequestOptions): Promise<MeStatus> {
        return callWrite<MeStatus>(
          { method: "PUT", path: `/services/${encodeSegment(slug)}`, body: {} },
          opts,
        );
      },

      unpublish(slug: string, opts?: RequestOptions): Promise<MeStatus> {
        return callWrite<MeStatus>({ method: "DELETE", path: `/services/${encodeSegment(slug)}` }, opts);
      },
    },

    actors: {
      get(actor: string, opts?: RequestOptions): Promise<ActorProfile> {
        return callRead<ActorProfile>({ method: "GET", path: `/actors/${encodeSegment(actor)}` }, opts);
      },

      list(params: ListActorsParams = {}, opts?: RequestOptions): Promise<CursorPage<Actor>> {
        return callRead<CursorPage<Actor>>(
          {
            method: "GET",
            path: "/actors",
            query: {
              ting: params.ting,
              filter: params.filter,
              id: params.id,
              limit: params.limit,
              cursor: params.cursor,
            },
          },
          opts,
        );
      },
    },

    feed: {
      list(params: ListFeedParams = {}, opts?: RequestOptions): Promise<CursorPage<FeedEvent>> {
        return callRead<CursorPage<FeedEvent>>(
          {
            method: "GET",
            path: "/feed",
            query: {
              ting: params.ting,
              from: params.from,
              to: params.to,
              thread: params.thread,
              search: params.search,
              since: params.since,
              after: params.after,
              before: params.before,
              limit: params.limit,
              cursor: params.cursor,
            },
          },
          opts,
        );
      },

      get: feedGet,

      poll(params: PollFeedParams = {}, opts?: RequestOptions): Promise<FeedPollResult | null> {
        return callRead<FeedPollResult | null>(
          {
            method: "GET",
            path: "/feed/poll",
            query: {
              after: params.after,
              ting: params.ting,
              limit: params.limit,
              wait: params.wait,
            },
          },
          opts,
        );
      },
    },

    connection: {
      hold: holdConnection,
    },

    query: runQuery,

    live: liveManager.live,

    close(): Promise<void> {
      if (closePromise !== undefined) return closePromise;
      closed = true;
      const deadlineAbort = new AbortController();
      closeDeadlineAbort = deadlineAbort;

      let resolveClose!: () => void;
      closePromise = new Promise<void>((resolve) => {
        resolveClose = resolve;
      });

      liveManager.close();
      clientAbort.abort(closedError());

      const leases = [...heldLeases];
      heldLeases.clear();
      const pending = [...pendingHolds];

      const tasks: Promise<unknown>[] = [
        ...leases.map((lease) => lease.release({ signal: deadlineAbort.signal })),
        ...pending,
      ];

      if (tasks.length === 0) {
        resolveClose();
        return closePromise;
      }

      let settled = false;
      const finish = () => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolveClose();
      };

      const timer = setTimeout(() => {
        deadlineAbort.abort();
        finish();
      }, CLOSE_LEASE_TIMEOUT_MS);
      (timer as { unref?: () => void }).unref?.();

      void Promise.allSettled(tasks).then(finish);
      return closePromise;
    },

    restrict(
      manifest: RestrictManifest,
      opts?: RequestOptions,
    ): Promise<RestrictedTokenResult> {
      return callWrite<RestrictedTokenResult>(
        { method: "POST", path: "/tokens/restrict", body: compactObject({ ...manifest }) },
        opts,
      );
    },

    request<T = unknown>(req: TingRequest, opts?: RawRequestOptions): Promise<T> {
      const mergedSignal = req.signal ?? opts?.signal;
      const existingHeaders = normalizeHeaders(req.headers);
      const idempotencyKey = opts?.idempotencyKey ?? existingHeaders["idempotency-key"];

      if (isReadRoute(req.method, req.path)) {
        return execute<T>({ ...req, signal: mergedSignal }, { retryable: true });
      }
      if (idempotencyKey !== undefined && isReceiptWriteRoute(req.method, req.path)) {
        return execute<T>(
          { ...req, signal: mergedSignal },
          { retryable: true, idempotencyKey },
        );
      }
      return execute<T>(
        { ...req, signal: mergedSignal },
        { retryable: false, idempotencyKey },
      );
    },

    in: scope,
  };
}

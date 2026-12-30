export interface EditConflict {
  path: string;
  resource: string;
  revision: number | null;
  expected: number | null;
  time: number;
  actor: string | null;
}

export interface PreconditionFailure {
  path: string;
  expected: string | null;
  actual: string | null;
  revision: number | null;
}

export interface StructureFinding {
  code: string;
  severity: "error" | "recommended" | (string & {});
  path: string;
  source: string;
  message: string;
  expected?: unknown;
  actual?: unknown;
  suggestion?: string;
  field?: string;
  argument?: string;
  template?: string;
}

export interface TingErrorOptions {
  status: number;
  code: string;
  message: string;
  conflicts?: EditConflict[];
  findings?: StructureFinding[];
  failed?: PreconditionFailure[];
  committed?: boolean;
  stdout?: string;
  stderr?: string;
  idempotencyKey?: string;
  details?: Record<string, unknown>;
  cause?: unknown;
}

export class TingError extends Error {
  readonly status: number;
  readonly code: string;
  readonly conflicts?: EditConflict[];
  readonly findings?: StructureFinding[];
  readonly failed?: PreconditionFailure[];
  readonly committed?: boolean;
  readonly stdout?: string;
  readonly stderr?: string;
  readonly idempotencyKey?: string;
  readonly details?: Record<string, unknown>;

  constructor(options: TingErrorOptions) {
    super(options.message, options.cause !== undefined ? { cause: options.cause } : undefined);
    this.name = "TingError";
    this.status = options.status;
    this.code = options.code;
    if (options.conflicts !== undefined) this.conflicts = options.conflicts;
    if (options.findings !== undefined) this.findings = options.findings;
    if (options.failed !== undefined) this.failed = options.failed;
    if (options.committed !== undefined) this.committed = options.committed;
    if (options.stdout !== undefined) this.stdout = options.stdout;
    if (options.stderr !== undefined) this.stderr = options.stderr;
    if (options.idempotencyKey !== undefined) this.idempotencyKey = options.idempotencyKey;
    if (options.details !== undefined) this.details = options.details;
  }
}

function defaultErrorCode(status: number): string {
  switch (status) {
    case 401:
      return "unauthorized";
    case 403:
      return "forbidden";
    case 404:
      return "not_found";
    case 409:
      return "conflict";
    case 410:
      return "identity_closed";
    case 412:
      return "precondition_failed";
    case 413:
      return "payload_too_large";
    case 422:
      return "invalid_input";
    case 503:
      return "unavailable";
    case 507:
      return "storage";
    default:
      return "http_error";
  }
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parseErrorResponse(
  status: number,
  body: unknown,
  idempotencyKey?: string,
): TingError {
  if (isRecord(body)) {
    const code = typeof body.error === "string" ? body.error : defaultErrorCode(status);
    const message =
      typeof body.message === "string" && body.message.length > 0
        ? body.message
        : `HTTP ${status}`;

    const details: Record<string, unknown> = {};
    for (const [key, value] of Object.entries(body)) {
      if (key !== "error" && key !== "message") {
        details[key] = value;
      }
    }

    return new TingError({
      status,
      code,
      message,
      conflicts: Array.isArray(body.conflicts) ? (body.conflicts as EditConflict[]) : undefined,
      findings: Array.isArray(body.findings) ? (body.findings as StructureFinding[]) : undefined,
      failed: Array.isArray(body.failed) ? (body.failed as PreconditionFailure[]) : undefined,
      committed: typeof body.committed === "boolean" ? body.committed : undefined,
      stdout: typeof body.stdout === "string" ? body.stdout : undefined,
      stderr: typeof body.stderr === "string" ? body.stderr : undefined,
      idempotencyKey,
      details: Object.keys(details).length > 0 ? details : undefined,
    });
  }

  const text = typeof body === "string" ? body.trim() : "";
  return new TingError({
    status,
    code: defaultErrorCode(status),
    message: text.length > 0 ? text : `HTTP ${status}`,
    idempotencyKey,
  });
}

export function networkError(cause?: unknown, idempotencyKey?: string): TingError {
  const message =
    cause instanceof Error && cause.message.length > 0 ? cause.message : "Network request failed";
  return new TingError({
    status: 0,
    code: "network",
    message,
    idempotencyKey,
    cause,
  });
}

export function abortError(reason?: unknown, idempotencyKey?: string): TingError {
  const message =
    reason instanceof Error && reason.message.length > 0
      ? reason.message
      : typeof reason === "string" && reason.length > 0
        ? reason
        : "Request aborted";
  return new TingError({
    status: 0,
    code: "aborted",
    message,
    idempotencyKey,
    cause: reason,
  });
}

export function withIdempotencyKey(err: TingError, idempotencyKey: string): TingError {
  if (err.idempotencyKey === idempotencyKey) return err;
  return new TingError({
    status: err.status,
    code: err.code,
    message: err.message,
    conflicts: err.conflicts,
    findings: err.findings,
    committed: err.committed,
    stdout: err.stdout,
    stderr: err.stderr,
    idempotencyKey,
    details: err.details,
    cause: err.cause,
  });
}

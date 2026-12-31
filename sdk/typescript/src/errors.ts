export const REJECTED_BEFORE_COMMIT_CODES: ReadonlySet<string> = new Set([
  "parse_error",
  "invalid_request",
  "method_not_found",
  "overloaded",
  "denied",
  "invalid_arguments",
  "unknown_session",
  "unsupported",
  "request_id_conflict",
  "busy",
  "agent.rejected",
  "agent.no_active_turn",
  "agent.turn_mismatch",
]);

export function isRejectedBeforeCommit(dataCode: string): boolean {
  return REJECTED_BEFORE_COMMIT_CODES.has(dataCode);
}

/** Extract a bounded, single-message string from a thrown value without stack traces. */
export function boundErrorMessage(err: unknown, maxLen = 512): string {
  const raw = err instanceof Error ? err.message : String(err);
  if (raw.length <= maxLen) return raw;
  return `${raw.slice(0, Math.max(0, maxLen - 3))}...`;
}

export class MareError extends Error {
  constructor(message: string, options?: ErrorOptions) {
    super(message, options);
    this.name = new.target.name;
  }
}

export class MareRpcError extends MareError {
  readonly code: number;
  readonly dataCode: string;
  readonly data?: unknown;
  readonly requestId?: string;
  readonly retryableBeforeCommit: boolean;

  constructor(
    code: number,
    dataCode: string,
    message: string,
    data?: unknown,
    requestId?: string,
  ) {
    super(message);
    this.code = code;
    this.dataCode = dataCode;
    this.data = data;
    this.requestId = requestId;
    this.retryableBeforeCommit = isRejectedBeforeCommit(dataCode);
  }
}

export class BusyError extends MareRpcError {
  constructor(
    code: number,
    message: string,
    data?: unknown,
    requestId?: string,
  ) {
    super(code, "busy", message, data, requestId);
  }
}

export interface TransportClosedDetails {
  stderrTail?: string;
  exitCode?: number | null;
  signal?: NodeJS.Signals | null;
  requestId?: string;
  cause?: unknown;
}

export class TransportClosedError extends MareError {
  readonly stderrTail?: string;
  readonly exitCode?: number | null;
  readonly signal?: NodeJS.Signals | null;
  readonly requestId?: string;

  constructor(message: string, details?: TransportClosedDetails) {
    const suffix = details?.stderrTail ? `\nstderr tail:\n${details.stderrTail}` : "";
    super(`${message}${suffix}`, details?.cause !== undefined ? { cause: details.cause } : undefined);
    this.stderrTail = details?.stderrTail;
    this.exitCode = details?.exitCode;
    this.signal = details?.signal;
    this.requestId = details?.requestId;
  }
}

export class IncompatibleServerError extends MareError {
  readonly sdkProtocol: string;
  readonly serverProtocol: string;

  constructor(sdkProtocol: string, serverProtocol: string) {
    super(
      `incompatible RPC protocol version: SDK speaks ${sdkProtocol}, server speaks ${serverProtocol}`,
    );
    this.sdkProtocol = sdkProtocol;
    this.serverProtocol = serverProtocol;
  }
}

export class UnsupportedError extends MareError {
  readonly method: string;

  constructor(method: string) {
    super(`server does not support method "${method}"`);
    this.method = method;
  }
}

export class UsageError extends MareError {}

export class AbortError extends MareError {
  readonly requestId?: string;

  constructor(message = "operation aborted", requestId?: string) {
    super(message);
    this.requestId = requestId;
  }
}

export class AuthError extends MareError {
  readonly closeCode?: number;
  readonly reason?: string;

  constructor(message: string, closeCode?: number, reason?: string, options?: ErrorOptions) {
    super(message, options);
    this.closeCode = closeCode;
    this.reason = reason;
  }
}

/**
 * Attach `requestId` to indeterminate errors so callers can safely retry
 * idempotent operations (`agent.prompt`, `agent.steer`, `session.create`, `session.fork`).
 */
export function attachRequestId(err: unknown, requestId: string): unknown {
  if (err instanceof TransportClosedError && err.requestId === undefined) {
    const marker = "\nstderr tail:\n";
    const idx = err.message.indexOf(marker);
    const base = err.stderrTail && idx >= 0 ? err.message.slice(0, idx) : err.message;
    return new TransportClosedError(base, {
      stderrTail: err.stderrTail,
      exitCode: err.exitCode,
      signal: err.signal,
      requestId,
      cause: err.cause,
    });
  }
  if (
    err instanceof MareRpcError &&
    !err.retryableBeforeCommit &&
    err.requestId === undefined
  ) {
    return new MareRpcError(err.code, err.dataCode, err.message, err.data, requestId);
  }
  if (err instanceof AbortError && err.requestId === undefined) {
    return new AbortError(err.message, requestId);
  }
  return err;
}

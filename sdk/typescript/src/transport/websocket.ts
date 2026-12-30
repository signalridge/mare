import { readFile } from "node:fs/promises";
import {
  AuthError,
  TransportClosedError,
  UsageError,
  boundErrorMessage,
} from "../errors.js";
import type { Transport, TransportCloseInfo } from "./types.js";

/** Matches stdio / server `MAX_LINE` (64 MiB). */
export const DEFAULT_MAX_WS_MESSAGE_BYTES = 64 * 1024 * 1024;
export const DEFAULT_MAX_WS_BUFFERED_BYTES = 64 * 1024 * 1024;
export const DEFAULT_WS_CONNECT_TIMEOUT_MS = 10_000;
const DEFAULT_WS_CLOSE_TIMEOUT_MS = 1000;
const WS_CLOSE_AUTH_REVOKED = 4001;
const WS_CLOSE_UNSUPPORTED_DATA = 1003;
const WS_CLOSE_MESSAGE_TOO_BIG = 1009;
const WS_READY_STATE_CONNECTING = 0;
const WS_READY_STATE_OPEN = 1;

export interface WebSocketLike {
  readonly readyState: number;
  readonly bufferedAmount?: number;
  binaryType?: string;
  onopen: ((event: unknown) => void) | null;
  onmessage: ((event: { data: unknown }) => void) | null;
  onerror: ((event: unknown) => void) | null;
  onclose: ((event: { code?: number; reason?: string; wasClean?: boolean }) => void) | null;
  send(data: string): void;
  close(code?: number, reason?: string): void;
}

export interface WebSocketFactoryInit {
  headers?: Record<string, string>;
}

export type WebSocketFactory = (
  url: string,
  init?: WebSocketFactoryInit,
) => WebSocketLike;

export type WebSocketAuthTransport = "auto" | "header" | "query";

export interface WebSocketTransportOptions {
  url: string;
  token?: string;
  tokenFile?: string;
  /** Optional custom socket factory (for tests or runtimes without native header support). */
  socketFactory?: WebSocketFactory;
  /** Handshake timeout in milliseconds (default 10000). */
  connectTimeoutMs?: number;
  /** Wait bound when closing the socket gracefully (default 1000). */
  shutdownTimeoutMs?: number;
  /** Maximum inbound/outbound UTF-8 message size in bytes (default 64 MiB). */
  maxMessageBytes?: number;
  /** Maximum queued outbound bytes (`bufferedAmount`) before failing closed (default 64 MiB). */
  maxBufferedBytes?: number;
  /** Extra non-authorization headers sent when handshake headers are supported. */
  headers?: Record<string, string>;
  /**
   * How to transmit the auth token:
   * - `"auto"` (default): header when supported (Node.js >= 22, Bun, or custom `socketFactory`),
   *   otherwise `?token=` query string.
   * - `"header"`: require header auth (rejects with `UsageError` if unsupported).
   * - `"query"`: always send `?token=` in the URL query string.
   */
  authTransport?: WebSocketAuthTransport;
}

/** Replace any occurrence of a secret token (raw or URL-encoded) in error text. */
export function redactToken(text: string, token: string | undefined): string {
  if (!token) return text;
  let out = text.split(token).join("[REDACTED]");
  const encoded = encodeURIComponent(token);
  if (encoded !== token) {
    out = out.split(encoded).join("[REDACTED]");
  }
  return out;
}

function sanitizeUrl(raw: string): string {
  try {
    const parsed = new URL(raw);
    parsed.username = "";
    parsed.password = "";
    if (parsed.searchParams.has("token")) {
      parsed.searchParams.set("token", "[REDACTED]");
    }
    return parsed.toString();
  } catch {
    return "<invalid-url>";
  }
}

function runtimeSupportsHeaders(hasFactory: boolean): boolean {
  if (hasFactory) return true;
  if (typeof process !== "undefined" && typeof process.versions?.node === "string") {
    return true;
  }
  if ("Bun" in globalThis) {
    return true;
  }
  return false;
}

async function resolveToken(options: WebSocketTransportOptions): Promise<string | undefined> {
  if (options.token !== undefined && options.tokenFile !== undefined) {
    throw new UsageError("pass either `token` or `tokenFile`, not both");
  }
  if (options.token !== undefined) {
    const trimmed = options.token.trim();
    if (trimmed.length === 0) {
      throw new UsageError("token must not be empty");
    }
    return trimmed;
  }
  if (options.tokenFile !== undefined) {
    let raw: string;
    try {
      raw = await readFile(options.tokenFile, "utf8");
    } catch (err) {
      const code = (err as NodeJS.ErrnoException | undefined)?.code;
      const detail = code ? ` (${code})` : "";
      throw new AuthError(`failed to read token file "${options.tokenFile}"${detail}`);
    }
    const trimmed = raw.trim();
    if (trimmed.length === 0) {
      throw new AuthError(`token file "${options.tokenFile}" is empty`);
    }
    return trimmed;
  }
  return undefined;
}

function extractErrorMessage(event: unknown, token: string | undefined): string | undefined {
  if (event === null || typeof event !== "object") return undefined;
  const obj = event as { message?: unknown; error?: unknown };
  if (typeof obj.message === "string" && obj.message.length > 0) {
    return redactToken(boundErrorMessage(obj.message), token);
  }
  if (obj.error instanceof Error) {
    return redactToken(boundErrorMessage(obj.error), token);
  }
  if (typeof obj.error === "string" && obj.error.length > 0) {
    return redactToken(boundErrorMessage(obj.error), token);
  }
  return undefined;
}

function defaultSocketFactory(url: string, init?: WebSocketFactoryInit): WebSocketLike {
  if (typeof globalThis.WebSocket !== "function") {
    throw new UsageError(
      "global WebSocket is unavailable in this runtime (requires Node.js >= 22 or a custom socketFactory)",
    );
  }
  const WsCtor = globalThis.WebSocket as unknown as new (
    url: string,
    init?: WebSocketFactoryInit,
  ) => WebSocketLike;
  return init?.headers ? new WsCtor(url, { headers: init.headers }) : new WsCtor(url);
}

export class WebSocketTransport implements Transport {
  private readonly messageListeners = new Set<(line: string) => void>();
  private readonly closeListeners = new Set<(info: TransportCloseInfo) => void>();
  private readonly maxMessageBytes: number;
  private readonly maxBufferedBytes: number;
  private readonly shutdownTimeoutMs: number;
  private readonly sanitizedUrl: string;
  private readonly token: string | undefined;

  private closeEmitted = false;
  private closingByClient = false;
  private closePromise: Promise<void> | undefined;
  private lastCloseInfo: TransportCloseInfo | undefined;
  private closedResolve!: () => void;
  private readonly closedPromise: Promise<void>;
  private lastErrorMessage: string | undefined;

  private constructor(
    private readonly ws: WebSocketLike,
    sanitizedUrl: string,
    token: string | undefined,
    options: WebSocketTransportOptions,
  ) {
    this.sanitizedUrl = sanitizedUrl;
    this.token = token;
    this.maxMessageBytes = options.maxMessageBytes ?? DEFAULT_MAX_WS_MESSAGE_BYTES;
    this.maxBufferedBytes = options.maxBufferedBytes ?? DEFAULT_MAX_WS_BUFFERED_BYTES;
    this.shutdownTimeoutMs = options.shutdownTimeoutMs ?? DEFAULT_WS_CLOSE_TIMEOUT_MS;
    this.closedPromise = new Promise<void>((resolve) => {
      this.closedResolve = resolve;
    });

    if ("binaryType" in ws) {
      ws.binaryType = "arraybuffer";
    }

    ws.onmessage = (event) => {
      this.handleMessage(event.data);
    };
    ws.onerror = (event) => {
      const msg = extractErrorMessage(event, this.token);
      if (msg) {
        this.lastErrorMessage = msg;
      }
    };
    ws.onclose = (event) => {
      const code = typeof event?.code === "number" ? event.code : undefined;
      const reason =
        typeof event?.reason === "string" && event.reason.length > 0
          ? redactToken(boundErrorMessage(event.reason), this.token)
          : undefined;
      this.handleClose(code, reason);
    };
  }

  static async connect(options: WebSocketTransportOptions): Promise<WebSocketTransport> {
    let parsed: URL;
    try {
      parsed = new URL(options.url);
    } catch {
      throw new UsageError(`invalid WebSocket URL: ${sanitizeUrl(options.url)}`);
    }
    if (parsed.protocol !== "ws:" && parsed.protocol !== "wss:") {
      throw new UsageError(
        `unsupported WebSocket protocol "${parsed.protocol}"; expected ws: or wss:`,
      );
    }

    const connectTimeoutMs = options.connectTimeoutMs ?? DEFAULT_WS_CONNECT_TIMEOUT_MS;
    if (!Number.isFinite(connectTimeoutMs) || connectTimeoutMs < 1) {
      throw new UsageError("connectTimeoutMs must be a positive number");
    }

    const token = await resolveToken(options);
    const hasFactory = options.socketFactory !== undefined;
    const authTransport = options.authTransport ?? "auto";
    const supportsHeaders = runtimeSupportsHeaders(hasFactory);

    const headers: Record<string, string> = {};
    if (options.headers) {
      for (const [key, value] of Object.entries(options.headers)) {
        headers[key] = value;
      }
    }

    if (token !== undefined) {
      if (authTransport === "header" || (authTransport === "auto" && supportsHeaders)) {
        if (!supportsHeaders) {
          throw new UsageError(
            "header auth is not supported by this runtime's WebSocket; pass socketFactory or authTransport: \"query\"",
          );
        }
        headers.Authorization = `Bearer ${token}`;
      } else {
        parsed.searchParams.set("token", token);
      }
    }

    const connectUrl = parsed.toString();
    const sanitizedUrl = sanitizeUrl(connectUrl);
    const init = Object.keys(headers).length > 0 ? { headers } : undefined;
    const factory = options.socketFactory ?? defaultSocketFactory;

    let ws: WebSocketLike;
    try {
      ws = factory(connectUrl, init);
    } catch (err) {
      throw new TransportClosedError(
        `failed to open WebSocket ${sanitizedUrl}: ${redactToken(boundErrorMessage(err), token)}`,
      );
    }

    return new Promise<WebSocketTransport>((resolve, reject) => {
      let settled = false;
      let connectError: string | undefined;

      const cleanup = (): void => {
        clearTimeout(timer);
        ws.onopen = null;
        ws.onerror = null;
        ws.onclose = null;
      };

      const fail = (err: Error): void => {
        if (settled) return;
        settled = true;
        cleanup();
        reject(err);
      };

      const timer = setTimeout(() => {
        fail(
          new TransportClosedError(
            `WebSocket connect to ${sanitizedUrl} timed out after ${connectTimeoutMs}ms`,
          ),
        );
        try {
          ws.close(1000, "connect timeout");
        } catch {
          // Best-effort close on timeout.
        }
      }, connectTimeoutMs);
      timer.unref();

      ws.onopen = () => {
        if (settled) return;
        settled = true;
        cleanup();
        resolve(new WebSocketTransport(ws, sanitizedUrl, token, options));
      };

      ws.onerror = (event) => {
        const msg = extractErrorMessage(event, token);
        if (msg) {
          connectError = msg;
        }
      };

      ws.onclose = (event) => {
        const code = typeof event?.code === "number" ? event.code : undefined;
        const reason =
          typeof event?.reason === "string" && event.reason.length > 0
            ? redactToken(boundErrorMessage(event.reason), token)
            : undefined;
        if (code === WS_CLOSE_AUTH_REVOKED) {
          fail(
            new AuthError(
              reason
                ? `WebSocket authentication failed (4001): ${reason}`
                : "WebSocket authentication failed (close code 4001)",
              WS_CLOSE_AUTH_REVOKED,
              reason,
            ),
          );
          return;
        }
        const detail = connectError ?? reason;
        const codePart = code !== undefined ? `code ${code}` : "closed";
        const suffix = detail ? `: ${detail}` : "";
        fail(
          new TransportClosedError(
            `WebSocket connection to ${sanitizedUrl} failed (${codePart})${suffix}`,
          ),
        );
      };
    });
  }

  get url(): string {
    return this.sanitizedUrl;
  }

  toString(): string {
    return `WebSocketTransport(${this.sanitizedUrl})`;
  }

  send(line: string): void {
    if (this.closeEmitted || this.ws.readyState !== WS_READY_STATE_OPEN) {
      throw new TransportClosedError(`WebSocket transport is closed (${this.sanitizedUrl})`);
    }
    const byteLen = Buffer.byteLength(line, "utf8");
    if (byteLen > this.maxMessageBytes) {
      throw new TransportClosedError(
        `outbound WebSocket message (${byteLen} bytes) exceeds limit (${this.maxMessageBytes} bytes)`,
      );
    }
    const buffered = typeof this.ws.bufferedAmount === "number" ? this.ws.bufferedAmount : 0;
    if (buffered + byteLen > this.maxBufferedBytes) {
      const err = new TransportClosedError(
        `WebSocket outbound buffer exceeded ${this.maxBufferedBytes} bytes (slow reader)`,
      );
      this.emitClose({ error: err });
      this.safeCloseSocket(1013, "overloaded");
      throw err;
    }
    try {
      this.ws.send(line);
    } catch (err) {
      throw new TransportClosedError(
        `WebSocket send failed: ${redactToken(boundErrorMessage(err), this.token)}`,
      );
    }
  }

  onMessage(listener: (line: string) => void): () => void {
    this.messageListeners.add(listener);
    return () => {
      this.messageListeners.delete(listener);
    };
  }

  onClose(listener: (info: TransportCloseInfo) => void): () => void {
    this.closeListeners.add(listener);
    if (this.closeEmitted) {
      listener(this.lastCloseInfo ?? { reason: "WebSocket closed" });
    }
    return () => {
      this.closeListeners.delete(listener);
    };
  }

  close(): Promise<void> {
    if (!this.closePromise) {
      this.closingByClient = true;
      this.closePromise = this.performClose();
    }
    return this.closePromise;
  }

  private handleMessage(data: unknown): void {
    if (this.closeEmitted) return;
    if (typeof data !== "string") {
      this.emitClose({
        error: new TransportClosedError("received unsupported binary WebSocket frame"),
      });
      this.safeCloseSocket(WS_CLOSE_UNSUPPORTED_DATA, "binary frames not supported");
      return;
    }
    const byteLen = Buffer.byteLength(data, "utf8");
    if (byteLen > this.maxMessageBytes) {
      this.emitClose({
        error: new TransportClosedError(
          `received WebSocket message (${byteLen} bytes) exceeding limit (${this.maxMessageBytes} bytes)`,
        ),
      });
      this.safeCloseSocket(WS_CLOSE_MESSAGE_TOO_BIG, "message too large");
      return;
    }
    for (const listener of [...this.messageListeners]) {
      try {
        listener(data);
      } catch (err) {
        queueMicrotask(() => {
          throw err;
        });
      }
    }
  }

  private handleClose(code: number | undefined, reason: string | undefined): void {
    if (this.closeEmitted) {
      this.closedResolve();
      return;
    }
    if (code === WS_CLOSE_AUTH_REVOKED) {
      this.emitClose({
        reason,
        error: new AuthError(
          reason
            ? `WebSocket authentication failed (4001): ${reason}`
            : "WebSocket authentication failed (close code 4001)",
          WS_CLOSE_AUTH_REVOKED,
          reason,
        ),
      });
      return;
    }
    if (this.closingByClient) {
      this.emitClose({ reason: reason ?? "closed" });
      return;
    }
    const detail = reason ?? this.lastErrorMessage;
    const codePart = code !== undefined ? `code ${code}` : "closed";
    const msg = detail ? `${codePart}: ${detail}` : codePart;
    this.emitClose({ reason: msg });
  }

  private emitClose(info: TransportCloseInfo): void {
    if (this.closeEmitted) return;
    this.closeEmitted = true;
    this.lastCloseInfo = info;
    this.closedResolve();
    this.ws.onmessage = null;
    this.ws.onerror = null;
    this.ws.onclose = null;
    for (const listener of [...this.closeListeners]) {
      listener(info);
    }
  }

  private safeCloseSocket(code: number, reason: string): void {
    if (
      this.ws.readyState === WS_READY_STATE_CONNECTING ||
      this.ws.readyState === WS_READY_STATE_OPEN
    ) {
      try {
        this.ws.close(code, reason);
      } catch {
        // Ignore errors while tearing down socket.
      }
    }
  }

  private async performClose(): Promise<void> {
    if (
      this.ws.readyState === WS_READY_STATE_CONNECTING ||
      this.ws.readyState === WS_READY_STATE_OPEN
    ) {
      this.safeCloseSocket(1000, "client closing");
      let timer: ReturnType<typeof setTimeout> | undefined;
      try {
        await Promise.race([
          this.closedPromise,
          new Promise<void>((resolve) => {
            timer = setTimeout(resolve, this.shutdownTimeoutMs);
            timer.unref();
          }),
        ]);
      } finally {
        if (timer !== undefined) clearTimeout(timer);
      }
    }
    this.emitClose({ reason: "closed" });
  }
}

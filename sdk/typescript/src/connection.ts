import {
  AbortError,
  AuthError,
  BusyError,
  MareRpcError,
  TransportClosedError,
  boundErrorMessage,
} from "./errors.js";
import type { Transport, TransportCloseInfo } from "./transport/types.js";

export interface CallbackContext {
  signal: AbortSignal;
  id: string | number;
}

export type CallbackHandler = (
  params: unknown,
  ctx: CallbackContext,
) => unknown | Promise<unknown>;

export type NotificationHandler = (params: unknown) => void;

export interface RequestOptions {
  signal?: AbortSignal;
  /**
   * Called synchronously when the response arrives, before the next incoming line
   * is processed. Session creation/load uses this to register routing state before
   * any subsequent event notification can be dispatched.
   */
  onResult?: (result: unknown) => void;
}

interface PendingRequest {
  resolve: (value: unknown) => void;
  reject: (err: unknown) => void;
  onResult?: (result: unknown) => void;
  cleanup?: () => void;
}

interface JsonRpcErrorPayload {
  code?: unknown;
  message?: unknown;
  data?: unknown;
}

interface JsonRpcMessage {
  jsonrpc?: unknown;
  id?: unknown;
  method?: unknown;
  params?: unknown;
  result?: unknown;
  error?: JsonRpcErrorPayload;
}

function isRequestId(value: unknown): value is string | number {
  return typeof value === "string" || typeof value === "number";
}

function toRpcError(error: JsonRpcErrorPayload): MareRpcError {
  const code = typeof error.code === "number" ? error.code : -32603;
  const message = typeof error.message === "string" ? error.message : "RPC error";
  const envelope =
    error.data !== null && typeof error.data === "object" && !Array.isArray(error.data)
      ? (error.data as Record<string, unknown>)
      : undefined;
  const dataCode =
    envelope && typeof envelope.code === "string" ? envelope.code : "internal";
  const innerData = envelope && "data" in envelope ? envelope.data : error.data;
  if (dataCode === "busy") {
    return new BusyError(code, message, innerData);
  }
  return new MareRpcError(code, dataCode, message, innerData);
}

export class JsonRpcConnection {
  private readonly pending = new Map<number, PendingRequest>();
  private readonly notificationHandlers = new Map<string, Set<NotificationHandler>>();
  private readonly callbackHandlers = new Map<string, CallbackHandler>();
  private readonly closeHandlers = new Set<(err: TransportClosedError | AuthError) => void>();
  private readonly inFlightCallbacks = new Map<string | number, AbortController>();
  private readonly queue: string[] = [];
  private readonly offMessage: () => void;
  private readonly offClose: () => void;

  private nextId = 1;
  private draining = false;
  private closed = false;
  private closeError: TransportClosedError | AuthError | undefined;

  constructor(private readonly transport: Transport) {
    this.offMessage = transport.onMessage((line) => {
      this.queue.push(line);
      this.drain();
    });
    this.offClose = transport.onClose((info) => {
      this.failClosed(this.buildCloseError(info));
    });
  }

  get isClosed(): boolean {
    return this.closed;
  }

  request(method: string, params?: unknown, options?: RequestOptions): Promise<unknown> {
    if (this.closed) {
      return Promise.reject(
        this.closeError ?? new TransportClosedError("transport is closed"),
      );
    }
    if (options?.signal?.aborted) {
      return Promise.reject(new AbortError(`request "${method}" aborted`));
    }

    const id = this.nextId++;
    const payload = JSON.stringify({
      jsonrpc: "2.0",
      id,
      method,
      params: params ?? {},
    });

    return new Promise<unknown>((resolve, reject) => {
      let cleanup: (() => void) | undefined;
      if (options?.signal) {
        const signal = options.signal;
        const onAbort = (): void => {
          const entry = this.pending.get(id);
          if (!entry) return;
          this.pending.delete(id);
          entry.cleanup?.();
          this.notify("$/cancel_request", { id });
          entry.reject(new AbortError(`request "${method}" aborted`));
        };
        signal.addEventListener("abort", onAbort, { once: true });
        cleanup = () => {
          signal.removeEventListener("abort", onAbort);
        };
      }

      this.pending.set(id, {
        resolve,
        reject,
        onResult: options?.onResult,
        cleanup,
      });

      try {
        const result = this.transport.send(payload);
        if (result && typeof result.then === "function") {
          result.catch((err: unknown) => {
            const entry = this.pending.get(id);
            if (!entry) return;
            this.pending.delete(id);
            entry.cleanup?.();
            entry.reject(
              err instanceof TransportClosedError
                ? err
                : new TransportClosedError(`failed to send "${method}": ${boundErrorMessage(err)}`, {
                    cause: err,
                  }),
            );
          });
        }
      } catch (err) {
        const entry = this.pending.get(id);
        if (entry) {
          this.pending.delete(id);
          entry.cleanup?.();
        }
        reject(
          err instanceof TransportClosedError
            ? err
            : new TransportClosedError(`failed to send "${method}": ${boundErrorMessage(err)}`, {
                cause: err,
              }),
        );
      }
    });
  }

  notify(method: string, params?: unknown): void {
    if (this.closed) return;
    const payload = JSON.stringify({
      jsonrpc: "2.0",
      method,
      params: params ?? {},
    });
    try {
      const result = this.transport.send(payload);
      if (result && typeof result.then === "function") {
        result.catch(() => {
          // Notifications are best-effort once transport starts closing.
        });
      }
    } catch {
      // Transport may already be closed.
    }
  }

  on(method: string, handler: NotificationHandler): () => void {
    let set = this.notificationHandlers.get(method);
    if (!set) {
      set = new Set();
      this.notificationHandlers.set(method, set);
    }
    set.add(handler);
    return () => {
      set?.delete(handler);
      if (set && set.size === 0) {
        this.notificationHandlers.delete(method);
      }
    };
  }

  setCallbackHandler(method: string, handler: CallbackHandler | undefined): void {
    if (handler) {
      this.callbackHandlers.set(method, handler);
    } else {
      this.callbackHandlers.delete(method);
    }
  }

  onClose(handler: (err: TransportClosedError | AuthError) => void): () => void {
    this.closeHandlers.add(handler);
    return () => {
      this.closeHandlers.delete(handler);
    };
  }

  markClosed(reason = "connection closed"): void {
    this.failClosed(new TransportClosedError(reason));
  }

  dispose(): void {
    this.markClosed("connection closed");
    this.offMessage();
    this.offClose();
    this.notificationHandlers.clear();
    this.callbackHandlers.clear();
    this.closeHandlers.clear();
  }

  private buildCloseError(info: TransportCloseInfo): TransportClosedError | AuthError {
    if (info.error instanceof AuthError) {
      return info.error;
    }
    const message = info.error
      ? `transport closed: ${boundErrorMessage(info.error)}`
      : info.reason
        ? `transport closed: ${info.reason}`
        : "transport closed";
    return new TransportClosedError(message, {
      stderrTail: info.stderrTail,
      exitCode: info.exitCode,
      signal: info.signal,
      cause: info.error,
    });
  }

  private failClosed(err: TransportClosedError | AuthError): void {
    if (this.closed) return;
    this.closed = true;
    this.closeError = err;
    this.queue.length = 0;
    for (const [, entry] of this.pending) {
      entry.cleanup?.();
      entry.reject(err);
    }
    this.pending.clear();
    for (const [, controller] of this.inFlightCallbacks) {
      controller.abort();
    }
    this.inFlightCallbacks.clear();
    for (const handler of [...this.closeHandlers]) {
      try {
        handler(err);
      } catch {
        // Close listeners must not prevent remaining cleanup.
      }
    }
    this.closeHandlers.clear();
  }

  private drain(): void {
    if (this.draining) return;
    this.draining = true;
    try {
      while (this.queue.length > 0) {
        const line = this.queue.shift()!;
        this.handleLine(line);
      }
    } finally {
      this.draining = false;
    }
  }

  private handleLine(line: string): void {
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      this.failClosed(new TransportClosedError("received malformed JSON-RPC message"));
      void this.transport.close();
      return;
    }
    if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
      this.failClosed(new TransportClosedError("received invalid JSON-RPC frame"));
      void this.transport.close();
      return;
    }
    const msg = parsed as JsonRpcMessage;
    const hasMethod = typeof msg.method === "string";
    const hasId = isRequestId(msg.id);

    if (hasMethod && hasId) {
      this.handleCallback(msg.id as string | number, msg.method as string, msg.params);
      return;
    }
    if (hasMethod) {
      this.handleNotification(msg.method as string, msg.params);
      return;
    }
    if (hasId && typeof msg.id === "number") {
      this.handleResponse(msg.id, msg);
    }
  }

  private handleResponse(id: number, msg: JsonRpcMessage): void {
    const entry = this.pending.get(id);
    if (!entry) return;
    this.pending.delete(id);
    entry.cleanup?.();
    if (msg.error !== undefined) {
      entry.reject(toRpcError(msg.error));
      return;
    }
    if (entry.onResult) {
      try {
        entry.onResult(msg.result);
      } catch (err) {
        entry.reject(err);
        return;
      }
    }
    entry.resolve(msg.result);
  }

  private handleNotification(method: string, params: unknown): void {
    if (method === "$/cancel_request") {
      if (params !== null && typeof params === "object" && "id" in params) {
        const id = (params as { id?: unknown }).id;
        if (isRequestId(id)) {
          const controller = this.inFlightCallbacks.get(id);
          if (controller) {
            this.inFlightCallbacks.delete(id);
            controller.abort();
          }
        }
      }
    }
    const handlers = this.notificationHandlers.get(method);
    if (!handlers) return;
    for (const handler of [...handlers]) {
      try {
        handler(params);
      } catch (err) {
        queueMicrotask(() => {
          throw err;
        });
      }
    }
  }

  private handleCallback(id: string | number, method: string, params: unknown): void {
    const handler = this.callbackHandlers.get(method);
    if (!handler) {
      this.sendRaw({
        jsonrpc: "2.0",
        id,
        error: { code: -32601, message: `method not found: ${method}` },
      });
      return;
    }

    const controller = new AbortController();
    this.inFlightCallbacks.set(id, controller);

    let outcome: unknown;
    try {
      outcome = handler(params, { signal: controller.signal, id });
    } catch (err) {
      this.finishCallbackError(id, controller, err);
      return;
    }

    Promise.resolve(outcome).then(
      (result) => {
        if (this.inFlightCallbacks.get(id) !== controller) return;
        this.inFlightCallbacks.delete(id);
        if (controller.signal.aborted || this.closed) return;
        this.sendRaw({ jsonrpc: "2.0", id, result: result ?? null });
      },
      (err: unknown) => {
        this.finishCallbackError(id, controller, err);
      },
    );
  }

  private finishCallbackError(
    id: string | number,
    controller: AbortController,
    err: unknown,
  ): void {
    if (this.inFlightCallbacks.get(id) !== controller) return;
    this.inFlightCallbacks.delete(id);
    if (controller.signal.aborted || this.closed) return;
    this.sendRaw({
      jsonrpc: "2.0",
      id,
      error: {
        code: -32603,
        message: boundErrorMessage(err),
      },
    });
  }

  private sendRaw(frame: Record<string, unknown>): void {
    if (this.closed) return;
    try {
      const result = this.transport.send(JSON.stringify(frame));
      if (result && typeof result.then === "function") {
        result.catch(() => {
          // Best-effort response once transport closes.
        });
      }
    } catch {
      // Transport may already be closed.
    }
  }
}

import type { CallbackContext, JsonRpcConnection } from "./connection.js";
import { UnsupportedError, UsageError, boundErrorMessage } from "./errors.js";
import type {
  CallbackCallParams,
  HooksSubscribeParams,
  HooksSubscribeResult,
  ToolsRegisterParams,
  ToolsRegisterResult,
} from "./protocol.gen.js";

/** Default maximum `progress()` updates forwarded per tool invocation (matches server channel cap). */
export const DEFAULT_MAX_PROGRESS_UPDATES = 1024;

const STOP_MARKER = Symbol("mare.hook.stop");

export interface HookStop<T = unknown> {
  readonly [STOP_MARKER]: true;
  readonly value: T;
}

/**
 * Mark a `waterfall` hook return value to short-circuit remaining listeners.
 * Only allowed when the server dispatches the hook with runtime `mode: "waterfall"`.
 */
export function stop<T>(value: T): HookStop<T> {
  return { [STOP_MARKER]: true, value };
}

export function isHookStop(value: unknown): value is HookStop {
  return value !== null && typeof value === "object" && STOP_MARKER in value;
}

export type ToolSideEffect = "read" | "write" | "external";

export type ToolResultBlock =
  | { type: "text"; text: string }
  | { type: "image"; data: string; mime: string };

export interface ToolResult {
  content: string | ToolResultBlock[];
  is_error?: boolean;
  terminate?: boolean;
  details?: unknown;
}

export interface ToolExecutionContext {
  signal: AbortSignal;
  toolCallId?: string;
  sessionId?: string;
  idempotencyKey?: string;
  cwd?: string;
  /**
   * Stream a partial progress update (`callback.update`) for this invocation.
   * Ignored after the call settles or is aborted, and capped at `maxProgressUpdates`
   * (default 1024).
   */
  progress(partial: unknown): void;
}

export interface ToolDefinition {
  name: string;
  description: string;
  parameters: Record<string, unknown>;
  sideEffect?: ToolSideEffect;
  replace?: boolean;
  idempotent?: boolean;
  concurrencySafe?: boolean;
  exposure?: "direct" | "deferred" | "nested";
  guidelines?: string[];
  snippet?: string;
  timeoutMs?: number;
  /** Target a single session (`scope: "session"`); omit for `scope: "all"`. */
  session?: { readonly id: string };
  /** Maximum `progress()` updates forwarded per invocation (default 1024). */
  maxProgressUpdates?: number;
  execute(args: Record<string, unknown>, ctx: ToolExecutionContext): unknown | Promise<unknown>;
}

export interface HookContext {
  signal: AbortSignal;
  event: string;
  /** Runtime dispatch mode supplied by mare in `callback.call`. */
  mode: string;
  sessionId?: string;
  turnId?: string;
  toolCallId?: string;
  callerId?: string;
}

export interface HookOptions {
  prepend?: boolean;
  timeoutMs?: number;
  /** Target a single session (`scope: "session"`); omit for `scope: "all"`. */
  session?: { readonly id: string };
}

export type HookHandler<R = unknown> = (args: unknown[], ctx: HookContext) => R;

/** Non-`stop()` return value allowed in `serial`, `parallel`, and `policy` hooks. */
export type HookNonStopValue =
  | (object & { readonly [STOP_MARKER]?: never; readonly then?: never })
  | string
  | number
  | boolean
  | null
  | undefined
  | void;

export type HookReturnForMode<M extends string> = M extends "emit"
  ? void | PromiseLike<void>
  : M extends "waterfall"
    ? unknown | HookStop<unknown> | void | PromiseLike<unknown | HookStop<unknown> | void>
    : M extends "serial" | "parallel" | "policy"
      ? HookNonStopValue | PromiseLike<HookNonStopValue>
      : HookNonStopValue | HookStop<unknown> | PromiseLike<HookNonStopValue | HookStop<unknown>>;

export interface Registration extends AsyncDisposable {
  readonly id: string;
  release(): Promise<void>;
}

function isPlainRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function isToolResultBlock(value: unknown): value is ToolResultBlock {
  if (!isPlainRecord(value)) return false;
  if (value.type === "text") return typeof value.text === "string";
  if (value.type === "image") {
    return typeof value.data === "string" && typeof value.mime === "string";
  }
  return false;
}

function normalizeToolResult(value: unknown): ToolResult | string {
  if (typeof value === "string") return value;
  if (value === undefined) return { content: "" };
  if (Array.isArray(value) && value.every(isToolResultBlock)) {
    return { content: value };
  }
  if (isPlainRecord(value) && "content" in value) {
    const content = value.content;
    if (
      typeof content === "string" ||
      (Array.isArray(content) && content.every(isToolResultBlock))
    ) {
      const out: ToolResult = { content };
      if (typeof value.is_error === "boolean") out.is_error = value.is_error;
      if (typeof value.terminate === "boolean") out.terminate = value.terminate;
      if ("details" in value) out.details = value.details;
      return out;
    }
  }
  try {
    const encoded = JSON.stringify(value);
    return { content: encoded === undefined ? "" : encoded };
  } catch (err) {
    return {
      content: `tool returned non-serializable value: ${boundErrorMessage(err)}`,
      is_error: true,
    };
  }
}

export function shapeHookAnswer(event: string, mode: unknown, value: unknown): unknown {
  if (typeof mode !== "string" || mode.length === 0) {
    throw new UsageError(
      `unknown hook mode "${String(mode)}" for event "${event}"`,
    );
  }
  if (mode === "emit") {
    if (isHookStop(value)) {
      throw new UsageError(`stop() is only allowed in "waterfall" hooks, not "emit"`);
    }
    return null;
  }
  if (mode === "serial" || mode === "parallel" || mode === "policy") {
    if (isHookStop(value)) {
      throw new UsageError(`stop() is only allowed in "waterfall" hooks, not "${mode}"`);
    }
    if (value === undefined) return {};
    return { value };
  }
  if (mode === "waterfall") {
    if (isHookStop(value)) {
      if (value.value === undefined || value.value === null) {
        throw new UsageError("stop() in a waterfall hook requires a non-null value");
      }
      return { value: value.value };
    }
    if (value === undefined) return { next: true };
    return { next: true, value };
  }
  throw new UsageError(`unknown hook mode "${mode}" for event "${event}"`);
}

interface RegistrationEntry {
  readonly id: string;
  readonly kind: "tool" | "hook";
  readonly sessionId?: string;
  readonly inFlight: Set<AbortController>;
  readonly invoke: (params: CallbackCallParams, ctx: CallbackContext) => Promise<unknown>;
  released: boolean;
  releasePromise?: Promise<void>;
}

interface PendingHookEntry {
  readonly event: string;
  readonly sessionId?: string;
  readonly handler: HookHandler<unknown>;
  readonly inFlight: Set<AbortController>;
}

export interface RegistrationHost {
  supports(method: string): boolean;
  flushCapabilities(): Promise<void>;
  scheduleCapabilitySync(): void;
}

export class RegistrationRegistry {
  private readonly entries = new Map<string, RegistrationEntry>();
  private readonly pendingHooks = new Set<PendingHookEntry>();
  private pendingCount = 0;

  constructor(
    private readonly connection: JsonRpcConnection,
    private readonly host: RegistrationHost,
  ) {
    this.connection.setCallbackHandler("callback.call", (params, ctx) =>
      this.dispatchCallbackCall(params as CallbackCallParams, ctx),
    );
  }

  get wantsCallbacks(): boolean {
    return this.entries.size > 0 || this.pendingCount > 0;
  }

  async registerTool(def: ToolDefinition): Promise<Registration> {
    if (!this.host.supports("tools.register")) {
      throw new UnsupportedError("tools.register");
    }
    if (def.timeoutMs !== undefined && (!Number.isFinite(def.timeoutMs) || def.timeoutMs < 1)) {
      throw new UsageError("timeoutMs must be a positive number");
    }

    const params: ToolsRegisterParams = {
      name: def.name,
      description: def.description,
      parameters: def.parameters,
      callbacks: ["execute"],
      scope: def.session ? "session" : "all",
    };
    if (def.session) params.session_id = def.session.id;
    if (def.sideEffect !== undefined) params.side_effect = def.sideEffect;
    if (def.replace !== undefined) params.replace = def.replace;
    if (def.idempotent !== undefined) params.idempotent = def.idempotent;
    if (def.concurrencySafe !== undefined) params.concurrency_safe = def.concurrencySafe;
    if (def.exposure !== undefined) params.exposure = def.exposure;
    if (def.guidelines !== undefined) params.guidelines = def.guidelines;
    if (def.snippet !== undefined) params.snippet = def.snippet;
    if (def.timeoutMs !== undefined) params.timeout_ms = Math.floor(def.timeoutMs);

    const maxProgress = def.maxProgressUpdates ?? DEFAULT_MAX_PROGRESS_UPDATES;
    const timeoutMs = def.timeoutMs;
    const invoke = (call: CallbackCallParams, ctx: CallbackContext): Promise<unknown> =>
      this.runToolCall(def, maxProgress, timeoutMs, call, ctx);

    this.pendingCount += 1;
    let entry: RegistrationEntry | undefined;
    try {
      await this.host.flushCapabilities();
      await this.connection.request("tools.register", params, {
        onResult: (raw) => {
          const res = raw as ToolsRegisterResult;
          entry = this.addEntry(res.registration_id, "tool", def.session?.id, invoke);
        },
      });
      return this.makeHandle(entry!);
    } finally {
      this.pendingCount -= 1;
      if (!entry) {
        this.host.scheduleCapabilitySync();
      }
    }
  }

  async registerHook(
    event: string,
    handler: HookHandler<unknown>,
    options: HookOptions = {},
  ): Promise<Registration> {
    if (!this.host.supports("hooks.subscribe")) {
      throw new UnsupportedError("hooks.subscribe");
    }
    const params: HooksSubscribeParams = {
      event,
      callbacks: ["handle"],
      scope: options.session ? "session" : "all",
    };
    if (options.session) params.session_id = options.session.id;
    if (options.prepend !== undefined) params.prepend = options.prepend;
    if (options.timeoutMs !== undefined) params.timeout_ms = Math.floor(options.timeoutMs);

    const pending: PendingHookEntry = {
      event,
      sessionId: options.session?.id,
      handler,
      inFlight: new Set(),
    };
    const invoke = (call: CallbackCallParams, ctx: CallbackContext): Promise<unknown> =>
      this.runHookCall(handler, call, ctx);

    this.pendingCount += 1;
    this.pendingHooks.add(pending);
    let entry: RegistrationEntry | undefined;
    try {
      await this.host.flushCapabilities();
      await this.connection.request("hooks.subscribe", params, {
        onResult: (raw) => {
          const res = raw as HooksSubscribeResult;
          this.pendingHooks.delete(pending);
          entry = this.addEntry(res.registration_id, "hook", options.session?.id, invoke, pending.inFlight);
        },
      });
      return this.makeHandle(entry!);
    } finally {
      this.pendingHooks.delete(pending);
      this.pendingCount -= 1;
      if (!entry) {
        for (const controller of pending.inFlight) {
          controller.abort();
        }
        pending.inFlight.clear();
        this.host.scheduleCapabilitySync();
      }
    }
  }

  onSessionClosed(sessionId: string): void {
    let removed = false;
    for (const [id, entry] of [...this.entries]) {
      if (entry.sessionId === sessionId) {
        entry.released = true;
        this.entries.delete(id);
        this.abortInFlight(entry);
        removed = true;
      }
    }
    if (removed) {
      this.host.scheduleCapabilitySync();
    }
  }

  dispose(): void {
    for (const [, entry] of this.entries) {
      entry.released = true;
      this.abortInFlight(entry);
    }
    this.entries.clear();
    for (const pending of this.pendingHooks) {
      for (const controller of pending.inFlight) {
        controller.abort();
      }
      pending.inFlight.clear();
    }
    this.pendingHooks.clear();
  }

  private addEntry(
    id: string,
    kind: "tool" | "hook",
    sessionId: string | undefined,
    invoke: (params: CallbackCallParams, ctx: CallbackContext) => Promise<unknown>,
    inFlight: Set<AbortController> = new Set(),
  ): RegistrationEntry {
    const entry: RegistrationEntry = {
      id,
      kind,
      sessionId,
      inFlight,
      invoke,
      released: false,
    };
    this.entries.set(id, entry);
    return entry;
  }

  private makeHandle(entry: RegistrationEntry): Registration {
    const release = (): Promise<void> => {
      if (!entry.releasePromise) {
        entry.releasePromise = this.releaseEntry(entry);
      }
      return entry.releasePromise;
    };
    return {
      id: entry.id,
      release,
      [Symbol.asyncDispose]: release,
    };
  }

  private async releaseEntry(entry: RegistrationEntry): Promise<void> {
    if (entry.released && !this.entries.has(entry.id)) {
      return;
    }
    entry.released = true;
    this.entries.delete(entry.id);
    this.abortInFlight(entry);
    if (!this.connection.isClosed && this.host.supports("registrations.release")) {
      try {
        await this.connection.request("registrations.release", {
          registration_id: entry.id,
        });
      } finally {
        this.host.scheduleCapabilitySync();
      }
    } else {
      this.host.scheduleCapabilitySync();
    }
  }

  private abortInFlight(entry: RegistrationEntry): void {
    for (const controller of entry.inFlight) {
      controller.abort();
    }
    entry.inFlight.clear();
  }

  private async dispatchCallbackCall(
    params: CallbackCallParams,
    ctx: CallbackContext,
  ): Promise<unknown> {
    const entry = this.entries.get(params.registration_id);
    if (entry) {
      if (entry.released) {
        throw new UsageError(`registration "${params.registration_id}" has been released`);
      }
      const controller = new AbortController();
      const onParentAbort = (): void => controller.abort();
      if (ctx.signal.aborted) {
        controller.abort();
      } else {
        ctx.signal.addEventListener("abort", onParentAbort, { once: true });
      }
      entry.inFlight.add(controller);
      try {
        return await entry.invoke(params, { signal: controller.signal, id: ctx.id });
      } finally {
        ctx.signal.removeEventListener("abort", onParentAbort);
        entry.inFlight.delete(controller);
      }
    }

    // mare can invoke a newly attached hook before `hooks.subscribe` sends its RPC reply.
    // Match only when there is a single unambiguous pending subscription for that event/session.
    if (params.callback === "handle" && isPlainRecord(params.arguments)) {
      const event = params.arguments.event;
      const matches = [...this.pendingHooks].filter(
        (p) =>
          p.event === event &&
          (p.sessionId === undefined || p.sessionId === (params.session_id ?? undefined)),
      );
      if (matches.length === 1) {
        const pending = matches[0]!;
        const controller = new AbortController();
        const onParentAbort = (): void => controller.abort();
        if (ctx.signal.aborted) {
          controller.abort();
        } else {
          ctx.signal.addEventListener("abort", onParentAbort, { once: true });
        }
        pending.inFlight.add(controller);
        try {
          return await this.runHookCall(pending.handler, params, {
            signal: controller.signal,
            id: ctx.id,
          });
        } finally {
          ctx.signal.removeEventListener("abort", onParentAbort);
          pending.inFlight.delete(controller);
        }
      }
    }

    throw new UsageError(`unknown registration "${params.registration_id}"`);
  }

  private runToolCall(
    def: ToolDefinition,
    maxProgress: number,
    timeoutMs: number | undefined,
    call: CallbackCallParams,
    ctx: CallbackContext,
  ): Promise<ToolResult | string> {
    const rawArgs = isPlainRecord(call.arguments) ? call.arguments : {};
    const toolArgs = isPlainRecord(rawArgs.args) ? rawArgs.args : {};
    const callCtx = isPlainRecord(rawArgs.ctx) ? rawArgs.ctx : {};

    const controller = new AbortController();
    let ended = false;
    let progressSent = 0;
    let timer: ReturnType<typeof setTimeout> | undefined;

    const onParentAbort = (): void => {
      controller.abort();
    };
    if (ctx.signal.aborted) {
      return Promise.resolve({ content: "tool call cancelled", is_error: true });
    }
    ctx.signal.addEventListener("abort", onParentAbort, { once: true });

    const progress = (partial: unknown): void => {
      if (ended || controller.signal.aborted || this.connection.isClosed) return;
      if (progressSent >= maxProgress) return;
      progressSent += 1;
      this.connection.notify("callback.update", {
        id: ctx.id,
        partial,
      });
    };

    const execCtx: ToolExecutionContext = {
      signal: controller.signal,
      toolCallId:
        typeof callCtx.tool_call_id === "string"
          ? callCtx.tool_call_id
          : typeof call.tool_call_id === "string"
            ? call.tool_call_id
            : undefined,
      sessionId: typeof call.session_id === "string" ? call.session_id : undefined,
      idempotencyKey: typeof callCtx.idempotency_key === "string" ? callCtx.idempotency_key : undefined,
      cwd: typeof callCtx.cwd === "string" ? callCtx.cwd : undefined,
      progress,
    };

    return new Promise<ToolResult | string>((resolve) => {
      const finish = (result: ToolResult | string): void => {
        if (ended) return;
        ended = true;
        if (timer !== undefined) {
          clearTimeout(timer);
          timer = undefined;
        }
        ctx.signal.removeEventListener("abort", onParentAbort);
        controller.signal.removeEventListener("abort", onAbort);
        resolve(result);
      };

      const onAbort = (): void => {
        finish({ content: "tool call cancelled", is_error: true });
      };
      controller.signal.addEventListener("abort", onAbort, { once: true });

      if (timeoutMs !== undefined) {
        timer = setTimeout(() => {
          finish({
            content: `tool "${def.name}" timed out after ${timeoutMs}ms`,
            is_error: true,
          });
          controller.abort();
        }, timeoutMs);
        timer.unref();
      }

      let outcome: unknown;
      try {
        outcome = def.execute(toolArgs, execCtx);
      } catch (err) {
        finish({ content: boundErrorMessage(err), is_error: true });
        return;
      }

      Promise.resolve(outcome).then(
        (value) => {
          finish(normalizeToolResult(value));
        },
        (err: unknown) => {
          finish({ content: boundErrorMessage(err), is_error: true });
        },
      );
    });
  }

  private async runHookCall(
    handler: HookHandler<unknown>,
    call: CallbackCallParams,
    ctx: CallbackContext,
  ): Promise<unknown> {
    if (!isPlainRecord(call.arguments)) {
      throw new UsageError("hook callback.call arguments must be an object");
    }
    const event = typeof call.arguments.event === "string" ? call.arguments.event : "";
    const mode = call.arguments.mode;
    const args = Array.isArray(call.arguments.args) ? call.arguments.args : [];
    const hookCtx: HookContext = {
      signal: ctx.signal,
      event,
      mode: typeof mode === "string" ? mode : String(mode),
      sessionId: typeof call.session_id === "string" ? call.session_id : undefined,
      turnId: typeof call.turn_id === "string" ? call.turn_id : undefined,
      toolCallId: typeof call.tool_call_id === "string" ? call.tool_call_id : undefined,
      callerId: typeof call.caller_id === "string" ? call.caller_id : undefined,
    };
    const result = await handler(args, hookCtx);
    return shapeHookAnswer(event, mode, result);
  }
}

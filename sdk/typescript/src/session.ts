import { randomUUID } from "node:crypto";
import type { CallbackContext, JsonRpcConnection } from "./connection.js";
import {
  AbortError,
  MareRpcError,
  TransportClosedError,
  UnsupportedError,
  attachRequestId,
} from "./errors.js";
import type {
  AgentCancelParams,
  AgentCancelResult,
  AgentDeleteQueuedParams,
  AgentPromptParams,
  AgentPromptResult,
  AgentSteerParams,
  AgentSteerResult,
  AgentWaitParams,
  AgentWaitResult,
  ApprovalRequestParams,
  ApprovalRequestResult,
  BaselineSnapshotParams,
  EmptyResult,
  EventParams,
  Lagged,
  MareLiveSession,
  OptionsSetParams,
  PermissionsSetParams,
  PermissionsSetResult,
  SessionCloseParams,
  SessionCloseResult,
} from "./protocol.gen.js";
import type { BuiltinHookModes } from "./protocol.gen.js";
import type { EventsFilter } from "./events.js";
import type {
  HookHandler,
  HookNonStopValue,
  HookOptions,
  HookReturnForMode,
  HookStop,
  Registration,
  ToolDefinition,
} from "./registrations.js";
import {
  SessionTurnRouter,
  type SessionEvent,
  type SessionEventsOptions,
  type TurnHandle,
  type TurnOptions,
} from "./turn.js";

export type ApprovalHandler = (
  req: ApprovalRequestParams,
  ctx: CallbackContext,
) => ApprovalRequestResult | Promise<ApprovalRequestResult>;

export interface SessionOptions {
  onApproval?: ApprovalHandler;
}

export interface RunOptions<T = unknown> {
  outputSchema?: Record<string, unknown>;
  parse?: (structured: unknown) => T;
  signal?: AbortSignal;
  requestId?: string;
  effort?: string;
}

export interface StreamOptions {
  whenBusy?: "queue" | "reject";
  outputSchema?: Record<string, unknown>;
  effort?: string;
  requestId?: string;
  signal?: AbortSignal;
  maxBuffer?: number;
}

export interface SessionSteerOptions {
  expectedTurnId?: string;
  requestId?: string;
  clientId?: string;
  source?: string;
}

export interface SessionCancelOptions {
  turnId?: string;
  halt?: boolean;
  clearQueue?: boolean;
  reason?: string;
  requestId?: string;
}

export interface SetPermissionOptions {
  confirm?: boolean;
}

export interface CloseSessionOptions {
  ifUnused?: boolean;
}

export type TurnResult<T = unknown> = AgentWaitResult & {
  parsed?: T;
};

export interface SessionHost {
  readonly connection: JsonRpcConnection;
  readonly eventsFilter?: EventsFilter;
  supports(method: string): boolean;
  syncCapabilities(): void;
  awaitPendingCapabilities(): Promise<void>;
  onSessionClosed(sessionId: string): void;
  registerTool(def: ToolDefinition): Promise<Registration>;
  registerHook(
    event: string,
    handler: HookHandler<unknown>,
    options?: HookOptions,
  ): Promise<Registration>;
}

const CANCEL_WAIT_TIMEOUT_MS = 2000;

async function sendBestEffortCancel(
  connection: JsonRpcConnection,
  sessionId: string,
  turnId: string,
  waitForSettle = false,
): Promise<void> {
  const deadline = Date.now() + CANCEL_WAIT_TIMEOUT_MS;
  const params: AgentCancelParams = {
    session_id: sessionId,
    turn_id: turnId,
  };
  let timer: ReturnType<typeof setTimeout> | undefined;
  const cancelAbort = new AbortController();
  try {
    await Promise.race([
      connection.request("agent.cancel", params, { signal: cancelAbort.signal }).catch(() => undefined),
      new Promise<void>((resolve) => {
        timer = setTimeout(() => {
          cancelAbort.abort();
          resolve();
        }, Math.max(0, deadline - Date.now()));
        timer.unref();
      }),
    ]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
    timer = undefined;
  }
  if (!waitForSettle || connection.isClosed) return;
  const remaining = deadline - Date.now();
  if (remaining <= 0) return;
  const waitAbort = new AbortController();
  const waitParams: AgentWaitParams = {
    session_id: sessionId,
    turn_id: turnId,
    timeout_ms: remaining,
  };
  try {
    await Promise.race([
      connection.request("agent.wait", waitParams, { signal: waitAbort.signal }).catch(() => undefined),
      new Promise<void>((resolve) => {
        timer = setTimeout(() => {
          waitAbort.abort();
          resolve();
        }, remaining);
        timer.unref();
      }),
    ]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

async function sendBestEffortDeleteQueued(
  connection: JsonRpcConnection,
  sessionId: string,
  inputId: string,
): Promise<void> {
  const params: AgentDeleteQueuedParams = {
    session_id: sessionId,
    input_id: inputId,
  };
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    await Promise.race([
      connection.request("agent.delete_queued", params).catch(() => undefined),
      new Promise<void>((resolve) => {
        timer = setTimeout(resolve, CANCEL_WAIT_TIMEOUT_MS);
        timer.unref();
      }),
    ]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

export class Session {
  readonly id: string;
  private readonly router: SessionTurnRouter;
  private _snapshot: MareLiveSession;
  private _approvalHandler: ApprovalHandler | undefined;
  private _closed = false;

  constructor(
    private readonly host: SessionHost,
    snapshot: MareLiveSession,
    options?: SessionOptions,
  ) {
    this.id = snapshot.session_id;
    this._snapshot = snapshot;
    this._approvalHandler = options?.onApproval;
    this.router = new SessionTurnRouter(
      this.id,
      this.host.connection,
      (method) => this.host.supports(method),
      this.host.eventsFilter,
    );
  }

  get epoch(): string {
    return this._snapshot.session_epoch;
  }

  get snapshot(): MareLiveSession {
    return this._snapshot;
  }

  get approvalHandler(): ApprovalHandler | undefined {
    return this._approvalHandler;
  }

  get isClosed(): boolean {
    return this._closed;
  }

  updateSnapshot(snapshot: MareLiveSession): void {
    this._snapshot = snapshot;
  }

  onApproval(handler: ApprovalHandler | undefined): void {
    this._approvalHandler = handler;
    this.host.syncCapabilities();
  }

  tool(def: Omit<ToolDefinition, "session">): Promise<Registration> {
    return this.host.registerTool({ ...def, session: this });
  }

  hook<E extends string>(
    event: E,
    handler: HookHandler<
      E extends keyof BuiltinHookModes
        ? HookReturnForMode<BuiltinHookModes[E]>
        : HookNonStopValue | HookStop<unknown> | PromiseLike<HookNonStopValue | HookStop<unknown>>
    >,
    options?: Omit<HookOptions, "session">,
  ): Promise<Registration> {
    return this.host.registerHook(event, handler, { ...options, session: this });
  }

  /** @internal */
  dispatchEvent(event: EventParams): void {
    this.router.handleEvent(event);
  }

  /** @internal */
  dispatchLagged(lagged: Lagged): void {
    this.router.handleLagged(lagged);
  }

  /** @internal */
  dispatchSnapshot(snapshot: BaselineSnapshotParams): void {
    this.router.handleSnapshot(snapshot);
  }

  /** @internal */
  dispatchClose(err: Error): void {
    this._closed = true;
    this.router.handleTransportClosed(err);
  }

  turn(turnId: string, options?: TurnOptions): TurnHandle {
    return this.router.joinTurn(turnId, options);
  }

  events(options?: SessionEventsOptions): AsyncIterable<SessionEvent> {
    return this.router.subscribeEvents(options);
  }

  async stream(
    input: AgentPromptParams["input"],
    options?: StreamOptions,
  ): Promise<TurnHandle> {
    if (!this.host.supports("agent.prompt")) {
      throw new UnsupportedError("agent.prompt");
    }

    const requestId = options?.requestId ?? randomUUID();
    const signal = options?.signal;
    if (signal?.aborted) {
      throw new AbortError("aborted before starting turn", requestId);
    }

    await this.host.awaitPendingCapabilities();
    if (signal?.aborted) {
      throw new AbortError("aborted before starting turn", requestId);
    }

    const promptParams: AgentPromptParams = {
      session_id: this.id,
      input,
      request_id: requestId,
      when_busy: options?.whenBusy ?? "queue",
    };
    if (options?.outputSchema !== undefined) {
      promptParams.output_schema = options.outputSchema;
    }
    if (options?.effort !== undefined) {
      promptParams.effort = options.effort;
    }

    let aborted = false;
    let abortTimedOut = false;
    let promptSettled = false;
    let handle: TurnHandle | undefined;
    let abortTimer: ReturnType<typeof setTimeout> | undefined;
    let resolveAbortTimeout: (() => void) | undefined;

    this.router.beginPendingPrompt();
    const promptPromise = this.host.connection.request("agent.prompt", promptParams, {
      onResult: (raw) => {
        if (aborted || signal?.aborted) {
          return;
        }
        const res = raw as AgentPromptResult;
        if (res.turn_id) {
          handle = this.router.createStartedHandle(res.turn_id, options?.maxBuffer);
        } else if (res.status === "queued" && res.input_id) {
          handle = this.router.createQueuedHandle(res.input_id, options?.maxBuffer);
        }
      },
    }) as Promise<AgentPromptResult>;

    promptPromise.then(
      (res) => {
        if (abortTimedOut && !this.host.connection.isClosed) {
          if (res.turn_id && this.host.supports("agent.cancel")) {
            void sendBestEffortCancel(
              this.host.connection,
              this.id,
              res.turn_id,
              this.host.supports("agent.wait"),
            );
          } else if (
            res.status === "queued" &&
            res.input_id &&
            this.host.supports("agent.delete_queued")
          ) {
            void sendBestEffortDeleteQueued(this.host.connection, this.id, res.input_id);
          }
        }
      },
      () => undefined,
    );

    const abortTimeoutPromise = new Promise<"timeout">((resolve) => {
      resolveAbortTimeout = () => resolve("timeout");
    });

    const onPromptAbort = (): void => {
      if (promptSettled) return;
      aborted = true;
      if (abortTimer === undefined) {
        abortTimer = setTimeout(() => {
          abortTimedOut = true;
          resolveAbortTimeout?.();
        }, CANCEL_WAIT_TIMEOUT_MS);
        abortTimer.unref();
      }
    };
    signal?.addEventListener("abort", onPromptAbort, { once: true });

    let promptResult: AgentPromptResult;
    try {
      const outcome = await Promise.race([
        promptPromise.then(
          (value) => ({ kind: "ok" as const, value }),
          (err: unknown) => ({ kind: "err" as const, err }),
        ),
        abortTimeoutPromise.then(() => ({ kind: "timeout" as const })),
      ]);
      promptSettled = true;
      if (abortTimer !== undefined) {
        clearTimeout(abortTimer);
        abortTimer = undefined;
      }
      if (outcome.kind === "timeout") {
        throw new AbortError("turn aborted", requestId);
      }
      if (outcome.kind === "err") {
        if (aborted || signal?.aborted) {
          throw new AbortError("turn aborted", requestId);
        }
        throw attachRequestId(outcome.err, requestId);
      }
      promptResult = outcome.value;
    } finally {
      promptSettled = true;
      if (abortTimer !== undefined) {
        clearTimeout(abortTimer);
        abortTimer = undefined;
      }
      signal?.removeEventListener("abort", onPromptAbort);
      this.router.endPendingPrompt();
    }

    if (aborted || signal?.aborted) {
      if (promptResult.turn_id && this.host.supports("agent.cancel")) {
        await sendBestEffortCancel(
          this.host.connection,
          this.id,
          promptResult.turn_id,
          this.host.supports("agent.wait"),
        );
      } else if (
        promptResult.status === "queued" &&
        promptResult.input_id &&
        this.host.supports("agent.delete_queued")
      ) {
        await sendBestEffortDeleteQueued(this.host.connection, this.id, promptResult.input_id);
      }
      throw new AbortError("turn aborted", requestId);
    }

    if (!handle) {
      throw new MareRpcError(
        -32000,
        "internal",
        `agent.prompt returned status "${promptResult.status}" without a turn_id or input_id`,
        promptResult,
        requestId,
      );
    }
    return handle;
  }

  async steer(
    input: AgentSteerParams["input"],
    options?: SessionSteerOptions,
  ): Promise<AgentSteerResult> {
    if (!this.host.supports("agent.steer")) {
      throw new UnsupportedError("agent.steer");
    }
    const requestId = options?.requestId ?? randomUUID();
    const params: AgentSteerParams = {
      session_id: this.id,
      input,
      request_id: requestId,
    };
    if (options?.expectedTurnId !== undefined) {
      params.expected_turn_id = options.expectedTurnId;
    }
    if (options?.clientId !== undefined) {
      params.client_id = options.clientId;
    }
    if (options?.source !== undefined) {
      params.source = options.source;
    }
    try {
      return (await this.host.connection.request("agent.steer", params)) as AgentSteerResult;
    } catch (err) {
      throw attachRequestId(err, requestId);
    }
  }

  async cancel(options?: SessionCancelOptions): Promise<AgentCancelResult> {
    if (!this.host.supports("agent.cancel")) {
      throw new UnsupportedError("agent.cancel");
    }
    const params: AgentCancelParams = {
      session_id: this.id,
      mode: options?.halt ? "halt" : "cancel",
    };
    if (options?.turnId !== undefined) params.turn_id = options.turnId;
    if (options?.clearQueue !== undefined) params.clear_queue = options.clearQueue;
    if (options?.reason !== undefined) params.reason = options.reason;
    if (options?.requestId !== undefined) params.request_id = options.requestId;
    return (await this.host.connection.request("agent.cancel", params)) as AgentCancelResult;
  }

  async setOptions(values: Record<string, unknown>): Promise<EmptyResult> {
    if (!this.host.supports("options.set")) {
      throw new UnsupportedError("options.set");
    }
    const params: OptionsSetParams = {
      session_id: this.id,
      values,
    };
    return (await this.host.connection.request("options.set", params)) as EmptyResult;
  }

  async setPermission(
    name: string,
    options?: SetPermissionOptions,
  ): Promise<PermissionsSetResult> {
    if (!this.host.supports("permissions.set")) {
      throw new UnsupportedError("permissions.set");
    }
    const params: PermissionsSetParams = {
      session_id: this.id,
      name,
    };
    if (options?.confirm !== undefined) params.confirm = options.confirm;
    return (await this.host.connection.request("permissions.set", params)) as PermissionsSetResult;
  }

  async close(options?: CloseSessionOptions): Promise<SessionCloseResult> {
    if (!this.host.supports("session.close")) {
      throw new UnsupportedError("session.close");
    }
    const params: SessionCloseParams = {
      session_id: this.id,
    };
    if (options?.ifUnused !== undefined) params.if_unused = options.ifUnused;
    const result = (await this.host.connection.request(
      "session.close",
      params,
    )) as SessionCloseResult;
    if (result.closed !== false) {
      this._closed = true;
      this.router.handleSessionClosed(new TransportClosedError("session closed"));
      this.host.onSessionClosed(this.id);
    }
    return result;
  }

  async run<T = unknown>(
    input: AgentPromptParams["input"],
    options?: RunOptions<T>,
  ): Promise<TurnResult<T>> {
    if (!this.host.supports("agent.prompt")) {
      throw new UnsupportedError("agent.prompt");
    }
    if (!this.host.supports("agent.wait")) {
      throw new UnsupportedError("agent.wait");
    }

    const requestId = options?.requestId ?? randomUUID();
    const signal = options?.signal;
    if (signal?.aborted) {
      throw new AbortError("aborted before starting turn", requestId);
    }

    await this.host.awaitPendingCapabilities();
    if (signal?.aborted) {
      throw new AbortError("aborted before starting turn", requestId);
    }

    const promptParams: AgentPromptParams = {
      session_id: this.id,
      input,
      request_id: requestId,
      when_busy: "reject",
    };
    if (options?.outputSchema !== undefined) {
      promptParams.output_schema = options.outputSchema;
    }
    if (options?.effort !== undefined) {
      promptParams.effort = options.effort;
    }

    let aborted = false;
    let abortTimedOut = false;
    let promptSettled = false;
    let abortTimer: ReturnType<typeof setTimeout> | undefined;
    let resolveAbortTimeout: (() => void) | undefined;

    const promptPromise = this.host.connection.request(
      "agent.prompt",
      promptParams,
    ) as Promise<AgentPromptResult>;

    // Keep the request pending if aborted mid-flight so we learn the turn_id and
    // cancel it even if the bounded abort wait expires before the reply arrives.
    promptPromise.then(
      (res) => {
        if (
          abortTimedOut &&
          res.turn_id &&
          this.host.supports("agent.cancel") &&
          !this.host.connection.isClosed
        ) {
          void sendBestEffortCancel(
            this.host.connection,
            this.id,
            res.turn_id,
            this.host.supports("agent.wait"),
          );
        }
      },
      () => undefined,
    );

    const abortTimeoutPromise = new Promise<"timeout">((resolve) => {
      resolveAbortTimeout = () => resolve("timeout");
    });

    const onPromptAbort = (): void => {
      if (promptSettled) return;
      aborted = true;
      if (abortTimer === undefined) {
        abortTimer = setTimeout(() => {
          abortTimedOut = true;
          resolveAbortTimeout?.();
        }, CANCEL_WAIT_TIMEOUT_MS);
        abortTimer.unref();
      }
    };
    signal?.addEventListener("abort", onPromptAbort, { once: true });

    let promptResult: AgentPromptResult;
    try {
      const outcome = await Promise.race([
        promptPromise.then(
          (value) => ({ kind: "ok" as const, value }),
          (err: unknown) => ({ kind: "err" as const, err }),
        ),
        abortTimeoutPromise.then(() => ({ kind: "timeout" as const })),
      ]);
      promptSettled = true;
      if (abortTimer !== undefined) {
        clearTimeout(abortTimer);
        abortTimer = undefined;
      }
      if (outcome.kind === "timeout") {
        throw new AbortError("turn aborted", requestId);
      }
      if (outcome.kind === "err") {
        if (aborted || signal?.aborted) {
          throw new AbortError("turn aborted", requestId);
        }
        throw attachRequestId(outcome.err, requestId);
      }
      promptResult = outcome.value;
    } finally {
      promptSettled = true;
      if (abortTimer !== undefined) {
        clearTimeout(abortTimer);
        abortTimer = undefined;
      }
      signal?.removeEventListener("abort", onPromptAbort);
    }

    const turnId = promptResult.turn_id;
    if (aborted || signal?.aborted) {
      if (turnId && this.host.supports("agent.cancel")) {
        await sendBestEffortCancel(
          this.host.connection,
          this.id,
          turnId,
          this.host.supports("agent.wait"),
        );
      }
      throw new AbortError("turn aborted", requestId);
    }
    if (!turnId) {
      throw new MareRpcError(
        -32000,
        "internal",
        `agent.prompt returned status "${promptResult.status}" without a turn_id`,
        promptResult,
        requestId,
      );
    }

    const waitParams: AgentWaitParams = {
      session_id: this.id,
      turn_id: turnId,
    };
    const waitAbort = new AbortController();
    let cancelPromise: Promise<void> | undefined;
    const onWaitAbort = (): void => {
      aborted = true;
      if (this.host.supports("agent.cancel")) {
        cancelPromise = sendBestEffortCancel(
          this.host.connection,
          this.id,
          turnId,
          this.host.supports("agent.wait"),
        );
      }
      waitAbort.abort();
    };
    signal?.addEventListener("abort", onWaitAbort, { once: true });

    let waitResult: AgentWaitResult;
    try {
      waitResult = (await this.host.connection.request("agent.wait", waitParams, {
        signal: waitAbort.signal,
      })) as AgentWaitResult;
    } catch (err) {
      if (cancelPromise) {
        await cancelPromise;
      }
      if (aborted || signal?.aborted) {
        throw new AbortError("turn aborted", requestId);
      }
      throw attachRequestId(err, requestId);
    } finally {
      signal?.removeEventListener("abort", onWaitAbort);
    }

    if (aborted || signal?.aborted) {
      if (cancelPromise) {
        await cancelPromise;
      }
      throw new AbortError("turn aborted", requestId);
    }

    if (
      options?.parse &&
      waitResult.status === "completed" &&
      waitResult.structured !== undefined
    ) {
      return {
        ...waitResult,
        parsed: options.parse(waitResult.structured),
      };
    }
    return waitResult;
  }
}

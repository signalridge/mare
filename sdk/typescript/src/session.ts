import { randomUUID } from "node:crypto";
import type { CallbackContext, JsonRpcConnection } from "./connection.js";
import {
  AbortError,
  MareRpcError,
  UnsupportedError,
  attachRequestId,
} from "./errors.js";
import type {
  AgentCancelParams,
  AgentPromptParams,
  AgentPromptResult,
  AgentWaitParams,
  AgentWaitResult,
  ApprovalRequestParams,
  ApprovalRequestResult,
  EventParams,
  MareLiveSession,
} from "./protocol.gen.js";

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

export type TurnResult<T = unknown> = AgentWaitResult & {
  parsed?: T;
};

export interface SessionHost {
  readonly connection: JsonRpcConnection;
  supports(method: string): boolean;
  ensureApprovalsCapability(): Promise<void>;
  awaitPendingCapabilities(): Promise<void>;
}

const CANCEL_WAIT_TIMEOUT_MS = 2000;

async function sendBestEffortCancel(
  connection: JsonRpcConnection,
  sessionId: string,
  turnId: string,
): Promise<void> {
  const params: AgentCancelParams = {
    session_id: sessionId,
    turn_id: turnId,
  };
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    await Promise.race([
      connection.request("agent.cancel", params).catch(() => undefined),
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
  private _snapshot: MareLiveSession;
  private _approvalHandler: ApprovalHandler | undefined;

  constructor(
    private readonly host: SessionHost,
    snapshot: MareLiveSession,
    options?: SessionOptions,
  ) {
    this.id = snapshot.session_id;
    this._snapshot = snapshot;
    this._approvalHandler = options?.onApproval;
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

  updateSnapshot(snapshot: MareLiveSession): void {
    this._snapshot = snapshot;
  }

  onApproval(handler: ApprovalHandler | undefined): void {
    this._approvalHandler = handler;
    if (handler) {
      void this.host.ensureApprovalsCapability().catch(() => {
        // Surfaced on the next run() via awaitPendingCapabilities() if still pending.
      });
    }
  }

  /** Hook point for P2 turn streaming and session event iterators. */
  dispatchEvent(_event: EventParams): void {
    // Intentionally empty in P1c; turn handles and event iterators attach in P2.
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
          void sendBestEffortCancel(this.host.connection, this.id, res.turn_id);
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
        await sendBestEffortCancel(this.host.connection, this.id, turnId);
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
        cancelPromise = sendBestEffortCancel(this.host.connection, this.id, turnId);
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

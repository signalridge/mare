import { randomUUID } from "node:crypto";
import type { JsonRpcConnection } from "./connection.js";
import {
  AbortError,
  MareRpcError,
  UnsupportedError,
  UsageError,
  attachRequestId,
} from "./errors.js";
import { BoundedEventQueue, type LaggedEvent } from "./event-queue.js";
import type {
  AgentCancelParams,
  AgentCancelResult,
  AgentSteerParams,
  AgentSteerResult,
  AgentWaitParams,
  AgentWaitResult,
  BaselineSnapshotParams,
  EventParams,
  PublicEvent,
  UnknownEvent,
} from "./protocol.gen.js";

export type SnapshotEvent = {
  type: "snapshot";
  snapshot: BaselineSnapshotParams;
};

export type TurnEvent = PublicEvent | UnknownEvent | LaggedEvent;
export type SessionEvent = PublicEvent | UnknownEvent | LaggedEvent | SnapshotEvent;

export interface TurnOptions {
  maxBuffer?: number;
}

export interface SessionEventsOptions {
  maxBuffer?: number;
}

export interface TurnSteerOptions {
  requestId?: string;
  clientId?: string;
  source?: string;
}

export interface TurnCancelOptions {
  /**
   * When `false` (default), cancels the turn immediately (sending `$/cancel_request` to any
   * in-flight host tool). When `true`, lets the running tool finish and then ends the turn;
   * a host tool that never returns holds a halted turn until its timeout.
   */
  halt?: boolean;
  clearQueue?: boolean;
  reason?: string;
  requestId?: string;
}

export interface TurnWaitOptions {
  timeoutMs?: number;
}

export interface TurnHandleHost {
  readonly sessionId: string;
  readonly connection: JsonRpcConnection;
  supports(method: string): boolean;
  detachHandle(handle: TurnHandle): void;
  cancelQueuedHandle(handle: TurnHandle, inputId: string): Promise<AgentCancelResult>;
  recoverQueuedHandle(handle: TurnHandle, inputId: string): void;
}

export function isSnapshotEvent(item: SessionEvent): item is SnapshotEvent {
  return item.type === "snapshot" && "snapshot" in item;
}

export function isLaggedEvent(item: SessionEvent): item is LaggedEvent {
  return (
    item.type === "lagged" &&
    "from_seq" in item &&
    typeof item.from_seq === "number" &&
    "to_seq" in item &&
    typeof item.to_seq === "number"
  );
}

export function isEvent<K extends PublicEvent["type"]>(
  item: SessionEvent,
  type: K,
): item is Extract<PublicEvent, { type: K }> {
  return item.type === type;
}

export function getSessionEventSeq(item: SessionEvent): number | undefined {
  if (isSnapshotEvent(item)) return item.snapshot.seq;
  if (isLaggedEvent(item)) return item.from_seq;
  return typeof item.seq === "number" ? item.seq : undefined;
}

export function getSessionEventMeta(item: SessionEvent): {
  session_id?: string | null;
  session_epoch?: string | null;
} {
  if (isSnapshotEvent(item)) {
    return {
      session_id: item.snapshot.session_id,
      session_epoch: item.snapshot.session_epoch,
    };
  }
  return {
    session_id: item.session_id,
    session_epoch: item.session_epoch,
  };
}

export class TurnHandle implements AsyncIterable<TurnEvent> {
  private _turnId: string | undefined;
  private _inputId: string | undefined;
  private _complete: boolean;
  private _ended = false;
  private _receivedEvent = false;
  private _terminalError: unknown;
  private _hasTerminalError = false;
  private _iteratorStarted = false;
  private readonly isLateJoin: boolean;
  private readonly queue: BoundedEventQueue<TurnEvent>;
  private readonly bindWaiters: Array<{
    resolve: (turnId: string) => void;
    reject: (err: unknown) => void;
  }> = [];
  private probeAbort: AbortController | undefined;
  private probeStarted = false;
  private waitFallbackAbort: AbortController | undefined;
  private waitFallbackStarted = false;

  constructor(
    private readonly host: TurnHandleHost,
    init: {
      turnId?: string;
      inputId?: string;
      complete: boolean;
      isLateJoin: boolean;
      maxBuffer: number;
    },
  ) {
    this._turnId = init.turnId;
    this._inputId = init.inputId;
    this._complete = init.complete;
    this.isLateJoin = init.isLateJoin;
    this.queue = new BoundedEventQueue<TurnEvent>(
      init.maxBuffer,
      getSessionEventSeq,
      getSessionEventMeta,
      () => {
        this._complete = false;
      },
    );
  }

  get turnId(): string | undefined {
    return this._turnId;
  }

  get inputId(): string | undefined {
    return this._inputId;
  }

  get complete(): boolean {
    return this._complete;
  }

  get ended(): boolean {
    return this._ended;
  }

  get status(): "queued" | "running" | "ended" {
    if (this._ended) return "ended";
    if (this._turnId === undefined) return "queued";
    return "running";
  }

  /** @internal */
  bindTurn(turnId: string): void {
    if (this._turnId !== undefined) return;
    this._turnId = turnId;
    const waiters = this.bindWaiters.splice(0);
    for (const w of waiters) {
      w.resolve(turnId);
    }
    if (!this._complete && !this._ended) {
      this.startWaitFallback(turnId);
    } else if (this._iteratorStarted && !this.isLateJoin && !this._ended) {
      this.startWaitFallback(turnId);
    }
  }

  /** @internal */
  pushEvent(event: EventParams): void {
    if (this._ended) return;
    this._receivedEvent = true;
    this.queue.push(event as TurnEvent);
  }

  /** @internal */
  pushLagged(lagged: LaggedEvent): void {
    if (this._ended) return;
    this._complete = false;
    this.queue.pushLagged(lagged);
    if (this._turnId !== undefined) {
      this.startWaitFallback(this._turnId);
    } else if (this._inputId !== undefined) {
      this.host.recoverQueuedHandle(this, this._inputId);
    }
  }

  /** @internal */
  pushTerminal(event: EventParams): void {
    if (this._ended) return;
    this._receivedEvent = true;
    this._ended = true;
    this.abortRequests();
    this.queue.finish(event as TurnEvent);
  }

  /** @internal */
  fail(err: unknown): void {
    if (this._ended) return;
    this._ended = true;
    this._terminalError = err;
    this._hasTerminalError = true;
    this.abortRequests();
    this.queue.fail(err);
    const waiters = this.bindWaiters.splice(0);
    for (const w of waiters) {
      w.reject(err);
    }
  }

  /** @internal */
  resolveAfterGap(turnId: string): void {
    this.startWaitFallback(turnId);
  }

  async steer(
    input: AgentSteerParams["input"],
    options?: TurnSteerOptions,
  ): Promise<AgentSteerResult> {
    if (!this.host.supports("agent.steer")) {
      throw new UnsupportedError("agent.steer");
    }
    if (this._turnId === undefined) {
      throw new UsageError("cannot steer a queued prompt before its turn starts");
    }
    const requestId = options?.requestId ?? randomUUID();
    const params: AgentSteerParams = {
      session_id: this.host.sessionId,
      input,
      expected_turn_id: this._turnId,
      request_id: requestId,
    };
    if (options?.clientId !== undefined) params.client_id = options.clientId;
    if (options?.source !== undefined) params.source = options.source;
    try {
      return (await this.host.connection.request("agent.steer", params)) as AgentSteerResult;
    } catch (err) {
      throw attachRequestId(err, requestId);
    }
  }

  /**
   * Stop this turn. Default (`mode: "cancel"`) aborts the active turn and any in-flight host tool
   * immediately. With `{ halt: true }`, mare lets the running tool finish and then ends the turn,
   * so a host tool that never returns holds a halted turn until its timeout.
   */
  async cancel(options?: TurnCancelOptions): Promise<AgentCancelResult> {
    if (this._turnId === undefined && this._inputId !== undefined) {
      if (this._ended) {
        return { removed: [] };
      }
      return this.host.cancelQueuedHandle(this, this._inputId);
    }
    if (!this.host.supports("agent.cancel")) {
      throw new UnsupportedError("agent.cancel");
    }
    const params: AgentCancelParams = {
      session_id: this.host.sessionId,
      turn_id: this._turnId,
      mode: options?.halt ? "halt" : "cancel",
    };
    if (options?.clearQueue !== undefined) params.clear_queue = options.clearQueue;
    if (options?.reason !== undefined) params.reason = options.reason;
    if (options?.requestId !== undefined) params.request_id = options.requestId;
    return (await this.host.connection.request("agent.cancel", params)) as AgentCancelResult;
  }

  async wait(options?: TurnWaitOptions): Promise<AgentWaitResult> {
    if (!this.host.supports("agent.wait")) {
      throw new UnsupportedError("agent.wait");
    }
    let turnId = this._turnId;
    if (turnId === undefined) {
      if (this._hasTerminalError) {
        throw this._terminalError;
      }
      turnId = await new Promise<string>((resolve, reject) => {
        this.bindWaiters.push({ resolve, reject });
      });
    }
    const params: AgentWaitParams = {
      session_id: this.host.sessionId,
      turn_id: turnId,
    };
    if (options?.timeoutMs !== undefined) params.timeout_ms = options.timeoutMs;
    return (await this.host.connection.request("agent.wait", params)) as AgentWaitResult;
  }

  [Symbol.asyncIterator](): AsyncIterator<TurnEvent> {
    if (this._iteratorStarted) {
      throw new UsageError(
        "TurnHandle supports a single reader; use session.events() or session.turn(id) for another reader",
      );
    }
    this._iteratorStarted = true;
    if (!this._ended && this._turnId !== undefined) {
      if (this.isLateJoin) {
        this.startLateJoinProbe(this._turnId);
      } else {
        this.startWaitFallback(this._turnId);
      }
    }

    const cleanup = (): void => {
      this.abortRequests();
      this.queue.closeEarly();
      this.host.detachHandle(this);
    };

    return {
      next: async (): Promise<IteratorResult<TurnEvent>> => {
        try {
          const result = await this.queue.next();
          if (result.done) {
            cleanup();
          }
          return result;
        } catch (err) {
          cleanup();
          throw err;
        }
      },
      return: async (): Promise<IteratorResult<TurnEvent>> => {
        cleanup();
        return { value: undefined, done: true };
      },
    };
  }

  private startLateJoinProbe(turnId: string): void {
    if (this.probeStarted || !this.host.supports("agent.wait")) return;
    this.probeStarted = true;
    const ac = new AbortController();
    this.probeAbort = ac;
    const params: AgentWaitParams = {
      session_id: this.host.sessionId,
      turn_id: turnId,
      timeout_ms: 0,
    };
    this.host.connection.request("agent.wait", params, { signal: ac.signal }).then(
      (raw) => {
        if (ac.signal.aborted || this._ended) return;
        const result = raw as AgentWaitResult;
        if (result.status !== "running") {
          this._ended = true;
          this.abortWaitFallback();
          this.queue.finish();
          this.host.detachHandle(this);
          return;
        }
        this.startWaitFallback(turnId);
      },
      (err: unknown) => {
        if (ac.signal.aborted || this._ended) return;
        if (err instanceof AbortError) return;
        if (err instanceof MareRpcError && !this._receivedEvent) {
          this.fail(err);
          this.host.detachHandle(this);
        }
      },
    );
  }

  private startWaitFallback(turnId: string): void {
    if (this.waitFallbackStarted || this._ended) return;
    if (!this.host.supports("agent.wait")) {
      this.fail(new UnsupportedError("agent.wait"));
      this.host.detachHandle(this);
      return;
    }
    this.waitFallbackStarted = true;
    const ac = new AbortController();
    this.waitFallbackAbort = ac;
    const params: AgentWaitParams = {
      session_id: this.host.sessionId,
      turn_id: turnId,
    };
    this.host.connection.request("agent.wait", params, { signal: ac.signal }).then(
      () => {
        if (ac.signal.aborted || this._ended) return;
        this._ended = true;
        this.abortProbe();
        this.queue.finish();
        this.host.detachHandle(this);
      },
      (err: unknown) => {
        if (ac.signal.aborted || this._ended) return;
        if (err instanceof AbortError) return;
        if (err instanceof MareRpcError) {
          this.fail(err);
          this.host.detachHandle(this);
        }
      },
    );
  }

  private abortRequests(): void {
    this.abortProbe();
    this.abortWaitFallback();
  }

  private abortProbe(): void {
    if (this.probeAbort) {
      const ac = this.probeAbort;
      this.probeAbort = undefined;
      ac.abort();
    }
  }

  private abortWaitFallback(): void {
    if (this.waitFallbackAbort) {
      const ac = this.waitFallbackAbort;
      this.waitFallbackAbort = undefined;
      ac.abort();
    }
  }
}

export { SessionTurnRouter } from "./turn-router.js";

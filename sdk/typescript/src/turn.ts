import { randomUUID } from "node:crypto";
import type { JsonRpcConnection } from "./connection.js";
import {
  AbortError,
  MareRpcError,
  UnsupportedError,
  UsageError,
  attachRequestId,
} from "./errors.js";
import {
  BoundedEventQueue,
  DEFAULT_MAX_BUFFER_SIZE,
  assertValidMaxBuffer,
  type LaggedEvent,
} from "./event-queue.js";
import type {
  AgentCancelParams,
  AgentCancelResult,
  AgentDeleteQueuedParams,
  AgentSteerParams,
  AgentSteerResult,
  AgentWaitParams,
  AgentWaitResult,
  BaselineSnapshotParams,
  EventParams,
  Lagged,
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
}

const MAX_CANDIDATE_QUEUED_TURNS = 8;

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

function getEventSeq(item: SessionEvent): number | undefined {
  if (isSnapshotEvent(item)) return item.snapshot.seq;
  if (isLaggedEvent(item)) return item.from_seq;
  return typeof item.seq === "number" ? item.seq : undefined;
}

function getEventMeta(item: SessionEvent): {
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

function extractMessageInputId(event: EventParams): string | undefined {
  if (event.type !== "item/started" && event.type !== "item/completed") {
    return undefined;
  }
  const data = event.data as { item?: { message?: { input_id?: unknown } } } | undefined;
  const id = data?.item?.message?.input_id;
  return typeof id === "string" && id.length > 0 ? id : undefined;
}

function isQueuedTurnStarted(event: EventParams): boolean {
  if (event.type !== "turn/started") return false;
  const data = event.data as { trigger?: unknown } | undefined;
  return data?.trigger === "queued";
}

function toLaggedEvent(lagged: Lagged): LaggedEvent {
  const out: LaggedEvent = {
    type: "lagged",
    from_seq: lagged.from_seq,
    to_seq: lagged.to_seq,
  };
  if (lagged.session_id !== undefined) out.session_id = lagged.session_id;
  if (lagged.session_epoch !== undefined) out.session_epoch = lagged.session_epoch;
  return out;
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
      getEventSeq,
      getEventMeta,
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
  }

  /** @internal */
  markIncomplete(): void {
    this._complete = false;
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
  }

  /** @internal */
  pushTerminal(event: EventParams): void {
    if (this._ended) return;
    this._receivedEvent = true;
    this._ended = true;
    this.abortProbe();
    this.queue.finish(event as TurnEvent);
  }

  /** @internal */
  fail(err: unknown): void {
    if (this._ended) return;
    this._ended = true;
    this._terminalError = err;
    this._hasTerminalError = true;
    this.abortProbe();
    this.queue.fail(err);
    const waiters = this.bindWaiters.splice(0);
    for (const w of waiters) {
      w.reject(err);
    }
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
      return {
        next: async () => ({ value: undefined, done: true }),
      };
    }
    this._iteratorStarted = true;
    if (this.isLateJoin && !this._ended && this._turnId !== undefined) {
      this.startLateJoinProbe(this._turnId);
    }

    const cleanup = (): void => {
      this.abortProbe();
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
          this.queue.finish();
          this.host.detachHandle(this);
        }
      },
      (err: unknown) => {
        if (ac.signal.aborted || this._ended) return;
        if (err instanceof AbortError) return;
        // If events arrived for this turn while the probe was in flight, keep streaming.
        if (err instanceof MareRpcError && !this._receivedEvent) {
          this.fail(err);
          this.host.detachHandle(this);
        }
      },
    );
  }

  private abortProbe(): void {
    if (this.probeAbort) {
      const ac = this.probeAbort;
      this.probeAbort = undefined;
      ac.abort();
    }
  }
}

interface BufferedCandidateTurn {
  events: EventParams[];
  lagged: LaggedEvent | undefined;
  completed: boolean;
}

export class SessionTurnRouter implements TurnHandleHost {
  private readonly activeTurns = new Map<string, Set<TurnHandle>>();
  private readonly queuedWatchers = new Map<string, TurnHandle>();
  private readonly eventSubscribers = new Set<BoundedEventQueue<SessionEvent>>();
  private readonly preReplyBuffer: EventParams[] = [];
  private readonly preReplyDroppedByTurn = new Map<string, LaggedEvent>();
  private preReplyOverflowUnknown: LaggedEvent | undefined;
  private readonly candidateQueuedTurns = new Map<string, BufferedCandidateTurn>();
  private pendingPrompts = 0;

  constructor(
    readonly sessionId: string,
    readonly connection: JsonRpcConnection,
    private readonly supportsFn: (method: string) => boolean,
  ) {}

  supports(method: string): boolean {
    return this.supportsFn(method);
  }

  beginPendingPrompt(): void {
    this.pendingPrompts += 1;
  }

  endPendingPrompt(): void {
    if (this.pendingPrompts > 0) {
      this.pendingPrompts -= 1;
    }
    if (this.pendingPrompts === 0) {
      this.clearPreReplyBuffer();
    }
  }

  createStartedHandle(turnId: string, maxBuffer?: number): TurnHandle {
    const cap = assertValidMaxBuffer(maxBuffer);
    const handle = new TurnHandle(this, {
      turnId,
      complete: true,
      isLateJoin: false,
      maxBuffer: cap,
    });

    const lagged = this.mergePreReplyLagged(turnId);
    if (lagged) {
      handle.pushLagged(lagged);
    }

    for (const event of this.preReplyBuffer) {
      if (event.turn_id !== turnId) continue;
      if (event.type === "turn/completed") {
        handle.pushTerminal(event);
      } else {
        handle.pushEvent(event);
      }
    }

    if (!handle.ended) {
      this.addActiveHandle(turnId, handle);
    }
    return handle;
  }

  createQueuedHandle(inputId: string, maxBuffer?: number): TurnHandle {
    const cap = assertValidMaxBuffer(maxBuffer);
    const handle = new TurnHandle(this, {
      inputId,
      complete: true,
      isLateJoin: false,
      maxBuffer: cap,
    });

    // Check if the queued input already started and emitted item/started before the prompt reply.
    let matchedTurnId: string | undefined;
    for (const event of this.preReplyBuffer) {
      if (extractMessageInputId(event) === inputId && typeof event.turn_id === "string") {
        matchedTurnId = event.turn_id;
        break;
      }
    }

    if (matchedTurnId !== undefined) {
      const lagged = this.mergePreReplyLagged(matchedTurnId);
      if (lagged) {
        handle.pushLagged(lagged);
      }
      handle.bindTurn(matchedTurnId);
      for (const event of this.preReplyBuffer) {
        if (event.turn_id !== matchedTurnId) continue;
        if (event.type === "turn/completed") {
          handle.pushTerminal(event);
        } else {
          handle.pushEvent(event);
        }
      }
      if (!handle.ended) {
        this.addActiveHandle(matchedTurnId, handle);
      }
      return handle;
    }

    // Preserve any queued turns that started during the pre-reply window.
    this.queuedWatchers.set(inputId, handle);
    for (const event of this.preReplyBuffer) {
      if (typeof event.turn_id !== "string") continue;
      if (isQueuedTurnStarted(event) || this.candidateQueuedTurns.has(event.turn_id)) {
        this.appendCandidateEvent(event.turn_id, event);
      }
    }
    return handle;
  }

  joinTurn(turnId: string, options?: TurnOptions): TurnHandle {
    const cap = assertValidMaxBuffer(options?.maxBuffer);
    const handle = new TurnHandle(this, {
      turnId,
      complete: false,
      isLateJoin: true,
      maxBuffer: cap,
    });
    this.addActiveHandle(turnId, handle);
    return handle;
  }

  subscribeEvents(options?: SessionEventsOptions): AsyncIterable<SessionEvent> {
    const cap = assertValidMaxBuffer(options?.maxBuffer);
    return {
      [Symbol.asyncIterator]: (): AsyncIterator<SessionEvent> => {
        const queue = new BoundedEventQueue<SessionEvent>(cap, getEventSeq, getEventMeta);
        this.eventSubscribers.add(queue);
        const cleanup = (): void => {
          queue.closeEarly();
          this.eventSubscribers.delete(queue);
        };
        return {
          next: async (): Promise<IteratorResult<SessionEvent>> => {
            try {
              const result = await queue.next();
              if (result.done) {
                cleanup();
              }
              return result;
            } catch (err) {
              cleanup();
              throw err;
            }
          },
          return: async (): Promise<IteratorResult<SessionEvent>> => {
            cleanup();
            return { value: undefined, done: true };
          },
        };
      },
    };
  }

  detachHandle(handle: TurnHandle): void {
    const turnId = handle.turnId;
    if (turnId !== undefined) {
      const set = this.activeTurns.get(turnId);
      if (set) {
        set.delete(handle);
        if (set.size === 0) {
          this.activeTurns.delete(turnId);
        }
      }
    }
    const inputId = handle.inputId;
    if (inputId !== undefined && this.queuedWatchers.get(inputId) === handle) {
      this.queuedWatchers.delete(inputId);
      if (this.queuedWatchers.size === 0) {
        this.candidateQueuedTurns.clear();
      }
    }
  }

  async cancelQueuedHandle(handle: TurnHandle, inputId: string): Promise<AgentCancelResult> {
    if (!this.supports("agent.delete_queued")) {
      throw new UnsupportedError("agent.delete_queued");
    }
    const params: AgentDeleteQueuedParams = {
      session_id: this.sessionId,
      input_id: inputId,
    };
    await this.connection.request("agent.delete_queued", params);
    this.detachHandle(handle);
    handle.fail(new AbortError("queued prompt cancelled"));
    return { removed: [] };
  }

  handleEvent(event: EventParams): void {
    for (const sub of this.eventSubscribers) {
      sub.push(event as SessionEvent);
    }

    const turnId = typeof event.turn_id === "string" ? event.turn_id : undefined;

    if (event.type === "queue/changed" && this.queuedWatchers.size > 0) {
      this.checkQueueRemoved(event);
    }

    if (turnId !== undefined && this.queuedWatchers.size > 0) {
      const matchedInputId = extractMessageInputId(event);
      if (matchedInputId !== undefined) {
        const watcher = this.queuedWatchers.get(matchedInputId);
        if (watcher) {
          this.bindQueuedWatcher(matchedInputId, watcher, turnId);
        }
      }
    }

    if (turnId !== undefined) {
      const handles = this.activeTurns.get(turnId);
      if (handles) {
        if (event.type === "turn/completed") {
          for (const handle of [...handles]) {
            handle.pushTerminal(event);
          }
          this.activeTurns.delete(turnId);
        } else {
          for (const handle of [...handles]) {
            handle.pushEvent(event);
          }
        }
      }
    }

    if (this.pendingPrompts > 0) {
      this.pushPreReply(event);
    } else if (this.queuedWatchers.size > 0 && turnId !== undefined) {
      if (isQueuedTurnStarted(event) || this.candidateQueuedTurns.has(turnId)) {
        this.appendCandidateEvent(turnId, event);
        if (event.type === "turn/completed") {
          this.candidateQueuedTurns.delete(turnId);
        }
      }
    }
  }

  handleLagged(lagged: Lagged): void {
    const marker = toLaggedEvent(lagged);
    for (const sub of this.eventSubscribers) {
      sub.pushLagged({ ...marker });
    }
    for (const [, set] of this.activeTurns) {
      for (const handle of [...set]) {
        handle.pushLagged({ ...marker });
      }
    }
    for (const [, watcher] of this.queuedWatchers) {
      watcher.pushLagged({ ...marker });
    }
    if (this.pendingPrompts > 0) {
      if (this.preReplyOverflowUnknown) {
        this.preReplyOverflowUnknown.from_seq = Math.min(
          this.preReplyOverflowUnknown.from_seq,
          marker.from_seq,
        );
        this.preReplyOverflowUnknown.to_seq = Math.max(
          this.preReplyOverflowUnknown.to_seq,
          marker.to_seq,
        );
      } else {
        this.preReplyOverflowUnknown = { ...marker };
      }
    }
  }

  handleSnapshot(snapshot: BaselineSnapshotParams): void {
    const marker: SnapshotEvent = { type: "snapshot", snapshot };
    for (const sub of this.eventSubscribers) {
      sub.push(marker);
    }
  }

  handleSessionClosed(err: Error): void {
    for (const sub of this.eventSubscribers) {
      sub.finish();
    }
    this.eventSubscribers.clear();
    this.failAllTurns(err);
  }

  handleTransportClosed(err: Error): void {
    for (const sub of this.eventSubscribers) {
      sub.fail(err);
    }
    this.eventSubscribers.clear();
    this.failAllTurns(err);
  }

  private failAllTurns(err: Error): void {
    for (const [, set] of this.activeTurns) {
      for (const handle of [...set]) {
        handle.fail(err);
      }
    }
    this.activeTurns.clear();
    for (const [, watcher] of this.queuedWatchers) {
      watcher.fail(err);
    }
    this.queuedWatchers.clear();
    this.candidateQueuedTurns.clear();
    this.clearPreReplyBuffer();
  }

  private addActiveHandle(turnId: string, handle: TurnHandle): void {
    let set = this.activeTurns.get(turnId);
    if (!set) {
      set = new Set();
      this.activeTurns.set(turnId, set);
    }
    set.add(handle);
  }

  private checkQueueRemoved(event: EventParams): void {
    const data = event.data as { action?: unknown; items?: Array<{ input_id?: unknown }> } | undefined;
    if (data?.action === "consumed") return;
    const remaining = new Set<string>();
    if (Array.isArray(data?.items)) {
      for (const item of data.items) {
        if (typeof item?.input_id === "string") {
          remaining.add(item.input_id);
        }
      }
    }
    for (const [inputId, watcher] of [...this.queuedWatchers]) {
      if (!remaining.has(inputId)) {
        this.queuedWatchers.delete(inputId);
        watcher.fail(new AbortError("queued prompt was removed before starting"));
      }
    }
    if (this.queuedWatchers.size === 0) {
      this.candidateQueuedTurns.clear();
    }
  }

  private bindQueuedWatcher(inputId: string, watcher: TurnHandle, turnId: string): void {
    this.queuedWatchers.delete(inputId);
    const candidate = this.candidateQueuedTurns.get(turnId);
    if (candidate?.lagged) {
      watcher.pushLagged({ ...candidate.lagged });
    }
    watcher.bindTurn(turnId);
    if (candidate) {
      for (const ev of candidate.events) {
        if (ev.type === "turn/completed") {
          watcher.pushTerminal(ev);
        } else {
          watcher.pushEvent(ev);
        }
      }
    }
    if (!watcher.ended) {
      this.addActiveHandle(turnId, watcher);
    }
    if (this.queuedWatchers.size === 0) {
      this.candidateQueuedTurns.clear();
    }
  }

  private appendCandidateEvent(turnId: string, event: EventParams): void {
    let bucket = this.candidateQueuedTurns.get(turnId);
    if (!bucket) {
      if (this.candidateQueuedTurns.size >= MAX_CANDIDATE_QUEUED_TURNS) {
        const oldestKey = this.candidateQueuedTurns.keys().next().value;
        if (oldestKey !== undefined) {
          this.candidateQueuedTurns.delete(oldestKey);
        }
      }
      bucket = { events: [], lagged: undefined, completed: false };
      this.candidateQueuedTurns.set(turnId, bucket);
    }
    if (bucket.events.length >= DEFAULT_MAX_BUFFER_SIZE) {
      const evicted = bucket.events.shift()!;
      const seq = typeof evicted.seq === "number" ? evicted.seq : 0;
      if (bucket.lagged) {
        bucket.lagged.from_seq = Math.min(bucket.lagged.from_seq, seq);
        bucket.lagged.to_seq = Math.max(bucket.lagged.to_seq, seq);
      } else {
        bucket.lagged = {
          type: "lagged",
          from_seq: seq,
          to_seq: seq,
          session_id: evicted.session_id,
          session_epoch: evicted.session_epoch,
        };
      }
    }
    bucket.events.push(event);
    if (event.type === "turn/completed") {
      bucket.completed = true;
    }
  }

  private pushPreReply(event: EventParams): void {
    if (this.preReplyBuffer.length >= DEFAULT_MAX_BUFFER_SIZE) {
      const evicted = this.preReplyBuffer.shift()!;
      const seq = typeof evicted.seq === "number" ? evicted.seq : 0;
      const turnId = typeof evicted.turn_id === "string" ? evicted.turn_id : undefined;
      if (turnId !== undefined) {
        const existing = this.preReplyDroppedByTurn.get(turnId);
        if (existing) {
          existing.from_seq = Math.min(existing.from_seq, seq);
          existing.to_seq = Math.max(existing.to_seq, seq);
        } else {
          this.preReplyDroppedByTurn.set(turnId, {
            type: "lagged",
            from_seq: seq,
            to_seq: seq,
            session_id: evicted.session_id,
            session_epoch: evicted.session_epoch,
          });
        }
      } else if (this.preReplyOverflowUnknown) {
        this.preReplyOverflowUnknown.from_seq = Math.min(
          this.preReplyOverflowUnknown.from_seq,
          seq,
        );
        this.preReplyOverflowUnknown.to_seq = Math.max(this.preReplyOverflowUnknown.to_seq, seq);
      } else {
        this.preReplyOverflowUnknown = {
          type: "lagged",
          from_seq: seq,
          to_seq: seq,
          session_id: evicted.session_id,
          session_epoch: evicted.session_epoch,
        };
      }
    }
    this.preReplyBuffer.push(event);
  }

  private mergePreReplyLagged(turnId: string): LaggedEvent | undefined {
    const byTurn = this.preReplyDroppedByTurn.get(turnId);
    const unknown = this.preReplyOverflowUnknown;
    if (!byTurn && !unknown) return undefined;
    if (byTurn && !unknown) return { ...byTurn };
    if (!byTurn && unknown) return { ...unknown };
    return {
      type: "lagged",
      from_seq: Math.min(byTurn!.from_seq, unknown!.from_seq),
      to_seq: Math.max(byTurn!.to_seq, unknown!.to_seq),
      session_id: byTurn!.session_id ?? unknown!.session_id,
      session_epoch: byTurn!.session_epoch ?? unknown!.session_epoch,
    };
  }

  private clearPreReplyBuffer(): void {
    this.preReplyBuffer.length = 0;
    this.preReplyDroppedByTurn.clear();
    this.preReplyOverflowUnknown = undefined;
  }
}

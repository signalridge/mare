import type { JsonRpcConnection } from "./connection.js";
import {
  AbortError,
  MareError,
  UnsupportedError,
  UsageError,
} from "./errors.js";
import {
  BoundedEventQueue,
  DEFAULT_MAX_BUFFER_SIZE,
  assertValidMaxBuffer,
  emptyDropRange,
  mergeDropSeq,
  mergeLaggedIntoRange,
  rangeToLaggedEvent,
  resetDropRange,
  type DropRange,
  type LaggedEvent,
} from "./event-queue.js";
import { eventFilterAllows, type EventsFilter } from "./events.js";
import type {
  AgentCancelResult,
  AgentDeleteQueuedParams,
  AgentListMessagesResult,
  AgentListQueueResult,
  BaselineSnapshotParams,
  EventParams,
  Lagged,
} from "./protocol.gen.js";
import {
  TurnHandle,
  getSessionEventMeta,
  getSessionEventSeq,
  type SessionEvent,
  type SessionEventsOptions,
  type SnapshotEvent,
  type TurnHandleHost,
  type TurnOptions,
} from "./turn.js";

function extractMessageInputId(event: EventParams): string | undefined {
  if (event.type !== "item/started" && event.type !== "item/completed") {
    return undefined;
  }
  const data = event.data as { item?: { message?: { input_id?: unknown } } } | undefined;
  const id = data?.item?.message?.input_id;
  return typeof id === "string" && id.length > 0 ? id : undefined;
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

/**
 * Per-session router with a single bounded unclaimed buffer shared by in-flight
 * `stream()` prompts and unbound queued handles.
 */
export class SessionTurnRouter implements TurnHandleHost {
  private readonly activeTurns = new Map<string, Set<TurnHandle>>();
  private readonly queuedWatchers = new Map<string, TurnHandle>();
  private readonly recoveringInputs = new Set<string>();
  private readonly eventSubscribers = new Set<BoundedEventQueue<SessionEvent>>();
  private readonly unclaimedBuffer: EventParams[] = [];
  private readonly droppedByTurn = new Map<string, DropRange>();
  private readonly droppedUnknown = emptyDropRange();
  private pendingPrompts = 0;
  private closedMode: "session" | "transport" | undefined;
  private closedError: Error | undefined;

  constructor(
    readonly sessionId: string,
    readonly connection: JsonRpcConnection,
    private readonly supportsFn: (method: string) => boolean,
    private readonly eventsFilter?: EventsFilter,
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
    this.pruneUnclaimedIfIdle();
  }

  createStartedHandle(turnId: string, maxBuffer?: number): TurnHandle {
    const cap = assertValidMaxBuffer(maxBuffer);
    const handle = new TurnHandle(this, {
      turnId,
      complete: true,
      isLateJoin: false,
      maxBuffer: cap,
    });
    this.replayUnclaimedForTurn(handle, turnId);
    if (!handle.ended) {
      this.addActiveHandle(turnId, handle);
    }
    return handle;
  }

  createQueuedHandle(inputId: string, maxBuffer?: number): TurnHandle {
    const cap = assertValidMaxBuffer(maxBuffer);
    const canObserveQueuedStart =
      eventFilterAllows(this.eventsFilter, "item/started") ||
      eventFilterAllows(this.eventsFilter, "item/completed");
    if (!canObserveQueuedStart) {
      throw new UsageError(
        `cannot follow queued prompt "${inputId}" when the events filter excludes both "item/started" and "item/completed"; include one of them or pass whenBusy: "reject"`,
      );
    }

    const handle = new TurnHandle(this, {
      inputId,
      complete: true,
      isLateJoin: false,
      maxBuffer: cap,
    });

    // If item/started or item/completed already arrived before the prompt reply, bind immediately.
    const matchedTurnId = this.findUnclaimedTurnForInput(inputId);
    if (matchedTurnId !== undefined) {
      this.replayUnclaimedForTurn(handle, matchedTurnId, true);
      if (!handle.ended) {
        this.addActiveHandle(matchedTurnId, handle);
      }
      return handle;
    }

    this.queuedWatchers.set(inputId, handle);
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
    if (this.closedMode !== undefined) {
      handle.fail(this.closedError!);
      return handle;
    }
    this.addActiveHandle(turnId, handle);
    return handle;
  }

  subscribeEvents(options?: SessionEventsOptions): AsyncIterable<SessionEvent> {
    const cap = assertValidMaxBuffer(options?.maxBuffer);
    return {
      [Symbol.asyncIterator]: (): AsyncIterator<SessionEvent> => {
        const queue = new BoundedEventQueue<SessionEvent>(
          cap,
          getSessionEventSeq,
          getSessionEventMeta,
        );
        if (this.closedMode === "session") {
          queue.finish();
        } else if (this.closedMode === "transport") {
          queue.fail(this.closedError!);
        } else {
          this.eventSubscribers.add(queue);
        }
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
      this.pruneUnclaimedIfIdle();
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

  recoverQueuedHandle(handle: TurnHandle, inputId: string): void {
    if (handle.turnId !== undefined || handle.ended) return;
    if (this.recoveringInputs.has(inputId)) return;
    this.recoveringInputs.add(inputId);

    void this.runQueuedRecovery(handle, inputId).finally(() => {
      this.recoveringInputs.delete(inputId);
    });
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

    if (this.pendingPrompts > 0 || this.queuedWatchers.size > 0) {
      this.pushUnclaimed(event);
      if (event.type === "turn/completed" && turnId !== undefined && this.pendingPrompts === 0) {
        this.pruneCompletedTurn(turnId);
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
    for (const [, watcher] of [...this.queuedWatchers]) {
      watcher.pushLagged({ ...marker });
    }
    if (this.pendingPrompts > 0 || this.queuedWatchers.size > 0) {
      mergeLaggedIntoRange(this.droppedUnknown, marker);
    }
  }

  handleSnapshot(snapshot: BaselineSnapshotParams): void {
    const marker: SnapshotEvent = { type: "snapshot", snapshot };
    for (const sub of this.eventSubscribers) {
      sub.push(marker);
    }
  }

  handleSessionClosed(err: Error): void {
    if (this.closedMode === undefined) {
      this.closedMode = "session";
      this.closedError = err;
    }
    for (const sub of this.eventSubscribers) {
      sub.finish();
    }
    this.eventSubscribers.clear();
    this.failAllTurns(err);
  }

  handleTransportClosed(err: Error): void {
    if (this.closedMode === undefined) {
      this.closedMode = "transport";
      this.closedError = err;
    }
    for (const sub of this.eventSubscribers) {
      sub.fail(err);
    }
    this.eventSubscribers.clear();
    this.failAllTurns(err);
  }

  private async runQueuedRecovery(handle: TurnHandle, inputId: string): Promise<void> {
    if (handle.turnId !== undefined || handle.ended) return;

    if (this.supports("agent.list_messages")) {
      let messagesResult: AgentListMessagesResult | undefined;
      try {
        messagesResult = (await this.connection.request("agent.list_messages", {
          session_id: this.sessionId,
        })) as AgentListMessagesResult;
      } catch (err) {
        if (handle.turnId === undefined && !handle.ended) {
          this.detachHandle(handle);
          handle.fail(err);
        }
        return;
      }
      if (handle.turnId !== undefined || handle.ended) return;
      const data = messagesResult?.data;
      if (Array.isArray(data)) {
        for (const msg of data) {
          if (msg && msg.input_id === inputId && typeof msg.turn_id === "string") {
            this.queuedWatchers.delete(inputId);
            handle.bindTurn(msg.turn_id);
            if (!handle.ended) {
              this.addActiveHandle(msg.turn_id, handle);
            }
            handle.resolveAfterGap(msg.turn_id);
            this.pruneUnclaimedIfIdle();
            return;
          }
        }
      }
    }

    if (this.supports("agent.list_queue")) {
      let queueResult: AgentListQueueResult | undefined;
      try {
        queueResult = (await this.connection.request("agent.list_queue", {
          session_id: this.sessionId,
        })) as AgentListQueueResult;
      } catch (err) {
        if (handle.turnId === undefined && !handle.ended) {
          this.detachHandle(handle);
          handle.fail(err);
        }
        return;
      }
      if (handle.turnId !== undefined || handle.ended) return;
      const data = queueResult?.data;
      if (Array.isArray(data) && data.some((item) => item?.input_id === inputId)) {
        return; // Still queued; wait for its item/started event.
      }
    }

    if (handle.turnId === undefined && !handle.ended) {
      this.detachHandle(handle);
      handle.fail(new MareError(`queued prompt "${inputId}" was not found after lagged events`));
    }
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
    this.clearUnclaimedBuffer();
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
    const data = event.data as
      | { action?: unknown; items?: Array<{ input_id?: unknown }> }
      | undefined;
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
    this.pruneUnclaimedIfIdle();
  }

  private bindQueuedWatcher(inputId: string, watcher: TurnHandle, turnId: string): void {
    this.queuedWatchers.delete(inputId);
    this.replayUnclaimedForTurn(watcher, turnId, true);
    if (!watcher.ended) {
      this.addActiveHandle(turnId, watcher);
    }
    this.pruneUnclaimedIfIdle();
  }

  private findUnclaimedTurnForInput(inputId: string): string | undefined {
    for (const event of this.unclaimedBuffer) {
      if (extractMessageInputId(event) === inputId && typeof event.turn_id === "string") {
        return event.turn_id;
      }
    }
    return undefined;
  }

  private replayUnclaimedForTurn(handle: TurnHandle, turnId: string, bind = false): void {
    const lagged = this.droppedLaggedForTurn(turnId);
    if (lagged) {
      handle.pushLagged(lagged);
    }
    if (bind) {
      handle.bindTurn(turnId);
    }
    for (const event of this.unclaimedBuffer) {
      if (event.turn_id !== turnId) continue;
      if (event.type === "turn/completed") {
        handle.pushTerminal(event);
      } else {
        handle.pushEvent(event);
      }
    }
  }

  private droppedLaggedForTurn(turnId: string): LaggedEvent | undefined {
    const combined = emptyDropRange();
    const byTurn = this.droppedByTurn.get(turnId);
    const byTurnMarker = byTurn ? rangeToLaggedEvent(byTurn) : undefined;
    const unknownMarker = rangeToLaggedEvent(this.droppedUnknown);
    if (byTurnMarker) mergeLaggedIntoRange(combined, byTurnMarker);
    if (unknownMarker) mergeLaggedIntoRange(combined, unknownMarker);
    return rangeToLaggedEvent(combined);
  }

  private pushUnclaimed(event: EventParams): void {
    if (this.unclaimedBuffer.length >= DEFAULT_MAX_BUFFER_SIZE) {
      const evicted = this.unclaimedBuffer.shift()!;
      const turnId = typeof evicted.turn_id === "string" ? evicted.turn_id : undefined;
      const seq = typeof evicted.seq === "number" ? evicted.seq : undefined;
      const meta = { session_id: evicted.session_id, session_epoch: evicted.session_epoch };
      if (turnId !== undefined) {
        let range = this.droppedByTurn.get(turnId);
        if (!range) {
          range = emptyDropRange();
          this.droppedByTurn.set(turnId, range);
        }
        mergeDropSeq(range, seq, meta);
      } else {
        mergeDropSeq(this.droppedUnknown, seq, meta);
      }
    }
    this.unclaimedBuffer.push(event);
  }

  private pruneCompletedTurn(turnId: string): void {
    for (let i = this.unclaimedBuffer.length - 1; i >= 0; i -= 1) {
      if (this.unclaimedBuffer[i]?.turn_id === turnId) {
        this.unclaimedBuffer.splice(i, 1);
      }
    }
    this.droppedByTurn.delete(turnId);
  }

  private pruneUnclaimedIfIdle(): void {
    if (this.pendingPrompts === 0 && this.queuedWatchers.size === 0) {
      this.clearUnclaimedBuffer();
    }
  }

  private clearUnclaimedBuffer(): void {
    this.unclaimedBuffer.length = 0;
    this.droppedByTurn.clear();
    resetDropRange(this.droppedUnknown);
  }
}

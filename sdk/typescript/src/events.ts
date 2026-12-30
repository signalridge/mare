import type { JsonRpcConnection } from "./connection.js";
import type {
  BaselineSnapshotParams,
  EventParams,
  EventsSubscribeParams,
  Lagged,
} from "./protocol.gen.js";

export interface EventsFilter {
  include?: string[];
  exclude?: string[];
}

function matchesEventPattern(pattern: string, eventType: string): boolean {
  if (pattern.endsWith("*")) {
    return eventType.startsWith(pattern.slice(0, -1));
  }
  return pattern === eventType;
}

/** Return whether mare's `events.subscribe` filter delivers `eventType`. */
export function eventFilterAllows(
  filter: EventsFilter | undefined,
  eventType: string,
): boolean {
  if (!filter) return true;
  if (filter.include !== undefined && !filter.include.some((p) => matchesEventPattern(p, eventType))) {
    return false;
  }
  if (filter.exclude !== undefined && filter.exclude.some((p) => matchesEventPattern(p, eventType))) {
    return false;
  }
  return true;
}

export interface SessionEventSink {
  onEvent(event: EventParams): void;
  onLagged(lagged: Lagged): void;
  onSnapshot(snapshot: BaselineSnapshotParams): void;
  onClose(err: Error): void;
}

export const EVENTS_SUBSCRIBE_RESERVED_MESSAGE =
  "event subscription is managed by the SDK; set the `events` option";

/**
 * Owns the single connection-wide `events.subscribe` call and routes `event`,
 * `lagged`, and `snapshot` notifications to registered `Session` objects by `session_id`.
 */
export class EventRouter {
  private readonly sessions = new Map<string, SessionEventSink>();
  private readonly offEvent: () => void;
  private readonly offLagged: () => void;
  private readonly offSnapshot: () => void;
  private readonly offClose: () => void;

  constructor(private readonly connection: JsonRpcConnection) {
    this.offEvent = connection.on("event", (params) => {
      const event = params as EventParams;
      const sessionId = event?.session_id;
      if (typeof sessionId !== "string") return;
      this.sessions.get(sessionId)?.onEvent(event);
    });
    this.offLagged = connection.on("lagged", (params) => {
      const lagged = params as Lagged;
      const sessionId = lagged?.session_id;
      if (typeof sessionId === "string") {
        this.sessions.get(sessionId)?.onLagged(lagged);
        return;
      }
      for (const sink of [...this.sessions.values()]) {
        sink.onLagged(lagged);
      }
    });
    this.offSnapshot = connection.on("snapshot", (params) => {
      const snapshot = params as BaselineSnapshotParams;
      const sessionId = snapshot?.session_id;
      if (typeof sessionId === "string") {
        this.sessions.get(sessionId)?.onSnapshot(snapshot);
        return;
      }
      for (const sink of [...this.sessions.values()]) {
        sink.onSnapshot(snapshot);
      }
    });
    this.offClose = connection.onClose((err) => {
      for (const sink of [...this.sessions.values()]) {
        sink.onClose(err);
      }
      this.sessions.clear();
    });
  }

  async subscribeAll(filter?: EventsFilter): Promise<void> {
    const params: EventsSubscribeParams = {
      scope: "all",
    };
    if (filter?.include !== undefined) {
      params.include = filter.include;
    }
    if (filter?.exclude !== undefined) {
      params.exclude = filter.exclude;
    }
    await this.connection.request("events.subscribe", params);
  }

  register(sessionId: string, sink: SessionEventSink): () => void {
    this.sessions.set(sessionId, sink);
    return () => {
      if (this.sessions.get(sessionId) === sink) {
        this.sessions.delete(sessionId);
      }
    };
  }

  unregister(sessionId: string): void {
    this.sessions.delete(sessionId);
  }

  dispose(): void {
    this.offEvent();
    this.offLagged();
    this.offSnapshot();
    this.offClose();
    this.sessions.clear();
  }
}

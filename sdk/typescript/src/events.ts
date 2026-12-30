import type { JsonRpcConnection } from "./connection.js";
import type { EventParams, EventsSubscribeParams } from "./protocol.gen.js";

export interface EventsFilter {
  include?: string[];
  exclude?: string[];
}

export type SessionEventHandler = (event: EventParams) => void;

export const EVENTS_SUBSCRIBE_RESERVED_MESSAGE =
  "event subscription is managed by the SDK; set the `events` option";

/**
 * Owns the single connection-wide `events.subscribe` call and routes `event`
 * notifications to registered `Session` objects by `session_id`.
 */
export class EventRouter {
  private readonly sessions = new Map<string, SessionEventHandler>();
  private readonly offEvent: () => void;

  constructor(private readonly connection: JsonRpcConnection) {
    this.offEvent = connection.on("event", (params) => {
      const event = params as EventParams;
      const sessionId = event?.session_id;
      if (typeof sessionId !== "string") return;
      const handler = this.sessions.get(sessionId);
      if (handler) {
        handler(event);
      }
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

  register(sessionId: string, handler: SessionEventHandler): () => void {
    this.sessions.set(sessionId, handler);
    return () => {
      if (this.sessions.get(sessionId) === handler) {
        this.sessions.delete(sessionId);
      }
    };
  }

  unregister(sessionId: string): void {
    this.sessions.delete(sessionId);
  }

  dispose(): void {
    this.offEvent();
    this.sessions.clear();
  }
}

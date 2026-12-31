import {
  PROTOCOL_VERSION,
  type Transport,
  type TransportCloseInfo,
} from "../src/index.js";

export interface JsonRpcIncoming {
  jsonrpc: string;
  id?: number | string;
  method?: string;
  params?: Record<string, unknown>;
  result?: unknown;
  error?: { code: number; message: string; data?: unknown };
}

export type ServerRequestHandler = (
  req: JsonRpcIncoming,
  server: FakeServer,
) => unknown | Promise<unknown>;

export class FakeServer implements Transport {
  readonly received: JsonRpcIncoming[] = [];
  readonly sentAfterClose: string[] = [];
  closeCalls = 0;

  private readonly messageListeners = new Set<(line: string) => void>();
  private readonly closeListeners = new Set<(info: TransportCloseInfo) => void>();
  private readonly callbackWaiters = new Map<
    string | number,
    { resolve: (msg: JsonRpcIncoming) => void; reject: (err: unknown) => void }
  >();
  private closed = false;
  private nextCallbackId = 1000;
  private handler: ServerRequestHandler;

  protocolVersion = PROTOCOL_VERSION;
  methods: string[] = [
    "initialize",
    "shutdown",
    "events.subscribe",
    "connection.set_capabilities",
    "session.create",
    "session.load",
    "session.fork",
    "session.list",
    "session.archive",
    "session.unarchive",
    "session.delete",
    "session.close",
    "options.set",
    "permissions.set",
    "agent.prompt",
    "agent.steer",
    "agent.wait",
    "agent.cancel",
    "agent.delete_queued",
    "agent.list_messages",
    "agent.list_queue",
  ];
  startupSession: Record<string, unknown> | undefined;
  lastInitParams: Record<string, unknown> | undefined;
  lastSubscribeParams: Record<string, unknown> | undefined;

  constructor(handler?: ServerRequestHandler) {
    this.handler = handler ?? ((req) => this.defaultHandle(req));
  }

  get isClosed(): boolean {
    return this.closed;
  }

  setHandler(handler: ServerRequestHandler): void {
    this.handler = handler;
  }

  defaultHandle(req: JsonRpcIncoming): unknown {
    switch (req.method) {
      case "initialize":
        this.lastInitParams = req.params;
        return {
          protocol_version: this.protocolVersion,
          server: { name: "fake-mare", version: "1.3.0" },
          capabilities: {
            methods: this.methods,
            callbacks: (req.params?.capabilities as Record<string, boolean>) ?? {
              callbacks: false,
              ui: false,
              approvals: false,
              elicitation: false,
            },
          },
          ...(this.startupSession ? { session: this.startupSession } : {}),
        };
      case "events.subscribe":
        this.lastSubscribeParams = req.params;
        return {
          mode: "live",
          session_epoch: "epoch-0",
          seq: 1,
        };
      case "connection.set_capabilities":
        return { capabilities: req.params?.capabilities };
      case "shutdown":
        return {};
      case "session.create":
        return {
          session_id: "sess-1",
          session_epoch: "epoch-1",
          cwd: "/tmp/fake",
          loaded: true,
          created_at_ms: 1,
          updated_at_ms: 1,
        };
      case "session.load":
        return {
          session_id: String(req.params?.session_id ?? "sess-1"),
          session_epoch: "epoch-1",
          cwd: "/tmp/fake",
          loaded: true,
          created_at_ms: 1,
          updated_at_ms: 1,
        };
      case "session.list":
      case "agent.list_messages":
      case "agent.list_queue":
        return { data: [] };
      case "session.fork":
        return {
          session_id: "sess-fork-1",
          session_epoch: "epoch-fork-1",
          cwd: "/tmp/fake",
          loaded: true,
          created_at_ms: 1,
          updated_at_ms: 1,
        };
      case "session.archive":
      case "session.unarchive":
      case "session.delete":
      case "options.set":
      case "agent.delete_queued":
        return {};
      case "session.close":
        return { closed: true };
      case "permissions.set":
        return {
          label: String(req.params?.name ?? "read-only"),
          partial: false,
          policy_revision: 1,
          preset: String(req.params?.name ?? "read-only"),
          capabilities: {
            read: true,
            write: false,
            exec: false,
            network: false,
            unconfined: false,
          },
        };
      case "agent.prompt":
        return { status: "started", turn_id: "turn-1" };
      case "agent.steer":
        return { input_id: "steer-1" };
      case "agent.wait":
        return {
          turn_id: String(req.params?.turn_id ?? "turn-1"),
          status: "completed",
          text: "hello from fake",
          started_at_ms: 1,
          completed_at_ms: 2,
          termination_reason: "completed",
        };
      case "agent.cancel":
        return { removed: [], turn_id: req.params?.turn_id };
      default:
        throw Object.assign(new Error(`unknown method \`${req.method}\``), {
          rpcCode: -32601,
          dataCode: "method_not_found",
        });
    }
  }

  send(line: string): void {
    if (this.closed) {
      this.sentAfterClose.push(line);
      return;
    }
    const msg = JSON.parse(line) as JsonRpcIncoming;
    this.received.push(msg);

    // Response to a server->client callback
    if (!msg.method && msg.id !== undefined) {
      const waiter = this.callbackWaiters.get(msg.id);
      if (waiter) {
        this.callbackWaiters.delete(msg.id);
        waiter.resolve(msg);
      }
      return;
    }

    // Notification from client
    if (msg.method && msg.id === undefined) {
      return;
    }

    // Request from client
    const id = msg.id!;
    Promise.resolve()
      .then(() => this.handler(msg, this))
      .then(
        (result) => {
          this.emitFrame({ jsonrpc: "2.0", id, result });
        },
        (err: unknown) => {
          const e = err as { rpcCode?: number; dataCode?: string; message?: string; data?: unknown };
          const code = typeof e?.rpcCode === "number" ? e.rpcCode : -32000;
          const dataCode = typeof e?.dataCode === "string" ? e.dataCode : "internal";
          const message = e instanceof Error ? e.message : String(err);
          this.emitFrame({
            jsonrpc: "2.0",
            id,
            error: {
              code,
              message,
              data: { code: dataCode, ...(e?.data !== undefined ? { data: e.data } : {}) },
            },
          });
        },
      );
  }

  onMessage(listener: (line: string) => void): () => void {
    this.messageListeners.add(listener);
    return () => {
      this.messageListeners.delete(listener);
    };
  }

  onClose(listener: (info: TransportCloseInfo) => void): () => void {
    this.closeListeners.add(listener);
    return () => {
      this.closeListeners.delete(listener);
    };
  }

  async close(): Promise<void> {
    this.closeCalls += 1;
    this.disconnect("closed");
  }

  disconnect(reason = "disconnected"): void {
    if (this.closed) return;
    this.closed = true;
    for (const [, waiter] of this.callbackWaiters) {
      waiter.reject(new Error(reason));
    }
    this.callbackWaiters.clear();
    const info: TransportCloseInfo = { reason };
    for (const listener of [...this.closeListeners]) {
      listener(info);
    }
  }

  emitFrame(frame: Record<string, unknown>): void {
    if (this.closed) return;
    const line = JSON.stringify(frame);
    for (const listener of [...this.messageListeners]) {
      listener(line);
    }
  }

  emitRawLine(line: string): void {
    if (this.closed) return;
    for (const listener of [...this.messageListeners]) {
      listener(line);
    }
  }

  emitNotification(method: string, params: Record<string, unknown>): void {
    this.emitFrame({ jsonrpc: "2.0", method, params });
  }

  sendCallback(
    method: string,
    params: Record<string, unknown>,
    id?: string | number,
  ): { id: string | number; response: Promise<JsonRpcIncoming> } {
    const reqId = id ?? this.nextCallbackId++;
    const response = new Promise<JsonRpcIncoming>((resolve, reject) => {
      this.callbackWaiters.set(reqId, { resolve, reject });
    });
    this.emitFrame({ jsonrpc: "2.0", id: reqId, method, params });
    return { id: reqId, response };
  }
}

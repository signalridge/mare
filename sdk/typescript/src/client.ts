import { randomUUID } from "node:crypto";
import { JsonRpcConnection } from "./connection.js";
import {
  IncompatibleServerError,
  MareRpcError,
  UnsupportedError,
  UsageError,
  attachRequestId,
} from "./errors.js";
import {
  EVENTS_SUBSCRIBE_RESERVED_MESSAGE,
  EventRouter,
  type EventsFilter,
} from "./events.js";
import {
  PROTOCOL_VERSION,
  type ApprovalRequestParams,
  type InitializeParams,
  type InitializeResult,
  type MareLiveSession,
  type Methods,
  type Notifications,
  type ServerInfo,
  type SessionCreateParams,
  type SessionLoadParams,
  type SetCapabilitiesParams,
} from "./protocol.gen.js";
import { Session, type ApprovalHandler, type SessionHost, type SessionOptions } from "./session.js";
import { StdioTransport, type StdioLaunchOptions } from "./transport/stdio.js";
import type { Transport } from "./transport/types.js";

const DEFAULT_SHUTDOWN_TIMEOUT_MS = 1000;

export interface ClientInfo {
  name: string;
  version?: string;
}

export interface CallOptions {
  signal?: AbortSignal;
}

export interface MareOptions {
  events?: EventsFilter;
  clientInfo?: ClientInfo;
  callbackTimeoutMs?: number;
  approvalTimeoutMs?: number;
  shutdownTimeoutMs?: number;
  onApproval?: ApprovalHandler;
}

export type MareSpawnOptions = StdioLaunchOptions & MareOptions;

export interface StartSessionOptions extends SessionOptions {
  cwd?: string;
  name?: string;
  requestId?: string;
}

export type ResumeSessionOptions = SessionOptions;

function isLiveSessionSnapshot(value: unknown): value is MareLiveSession {
  if (value === null || typeof value !== "object") return false;
  const obj = value as Record<string, unknown>;
  return typeof obj.session_id === "string" && typeof obj.session_epoch === "string";
}

function parseServerProtocol(err: MareRpcError): string {
  const match = /server speaks ([^\s)]+)/.exec(err.message);
  if (match && match[1]) return match[1];
  if (err.data && typeof err.data === "object" && "server_protocol" in err.data) {
    const v = (err.data as Record<string, unknown>).server_protocol;
    if (typeof v === "string") return v;
  }
  return "unknown";
}

export class Mare implements AsyncDisposable {
  readonly connection: JsonRpcConnection;
  private readonly eventRouter: EventRouter;
  private readonly sessions = new Map<string, Session>();
  private readonly shutdownTimeoutMs: number;
  private readonly clientApprovalHandler: ApprovalHandler | undefined;
  private readonly capabilities = {
    callbacks: false,
    ui: false,
    approvals: false,
    elicitation: false,
  };

  private _server: ServerInfo | undefined;
  private _protocolVersion: string | undefined;
  private _startupSession: Session | undefined;
  private methodSet = new Set<string>();
  private initialized = false;
  private closePromise: Promise<void> | undefined;
  private pendingCapabilityUpdate: Promise<void> | undefined;
  private pendingCapabilityError: unknown = undefined;
  private hasCapabilityError = false;

  private readonly hostAdapter: SessionHost;

  private constructor(
    private readonly transport: Transport,
    options: MareOptions,
  ) {
    this.shutdownTimeoutMs = options.shutdownTimeoutMs ?? DEFAULT_SHUTDOWN_TIMEOUT_MS;
    this.clientApprovalHandler = options.onApproval;
    this.capabilities.approvals = options.onApproval !== undefined;

    this.connection = new JsonRpcConnection(transport);
    this.eventRouter = new EventRouter(this.connection);
    this.hostAdapter = {
      connection: this.connection,
      supports: (method) => this.supports(method),
      ensureApprovalsCapability: () => this.ensureApprovalsCapability(),
      awaitPendingCapabilities: () => this.awaitPendingCapabilities(),
    };

    this.connection.setCallbackHandler("approval.request", async (params, ctx) => {
      const req = params as ApprovalRequestParams;
      const session = this.sessions.get(req.session_id);
      const handler = session?.approvalHandler ?? this.clientApprovalHandler;
      if (!handler) {
        return { decision: "deny", reason: "no approval handler installed" };
      }
      return handler(req, ctx);
    });
  }

  static async spawn(options: MareSpawnOptions = {}): Promise<Mare> {
    const transport = new StdioTransport(options);
    return Mare.fromTransport(transport, options);
  }

  static async fromTransport(
    transport: Transport,
    options: MareOptions = {},
  ): Promise<Mare> {
    const client = new Mare(transport, options);
    try {
      await client.handshake(options);
      await client.eventRouter.subscribeAll(options.events);
      return client;
    } catch (err) {
      await client.close();
      throw err;
    }
  }

  get server(): ServerInfo {
    if (!this._server) {
      throw new UsageError("client has not completed initialization");
    }
    return this._server;
  }

  get protocolVersion(): string {
    if (!this._protocolVersion) {
      throw new UsageError("client has not completed initialization");
    }
    return this._protocolVersion;
  }

  get startupSession(): Session | undefined {
    return this._startupSession;
  }

  supports(method: string): boolean {
    return this.methodSet.has(method);
  }

  call<M extends keyof Methods>(
    method: M,
    params?: Methods[M]["params"],
    options?: CallOptions,
  ): Promise<Methods[M]["result"]>;
  call(method: string, params?: unknown, options?: CallOptions): Promise<unknown>;
  call(method: string, params?: unknown, options?: CallOptions): Promise<unknown> {
    if (method === "events.subscribe") {
      return Promise.reject(new UsageError(EVENTS_SUBSCRIBE_RESERVED_MESSAGE));
    }
    return this.connection.request(method, params, options);
  }

  on<N extends keyof Notifications>(
    method: N,
    handler: (params: Notifications[N]) => void,
  ): () => void;
  on(method: string, handler: (params: unknown) => void): () => void;
  on(method: string, handler: (params: unknown) => void): () => void {
    return this.connection.on(method, handler);
  }

  async startSession(options: StartSessionOptions = {}): Promise<Session> {
    if (!this.supports("session.create")) {
      throw new UnsupportedError("session.create");
    }
    if (options.onApproval) {
      await this.ensureApprovalsCapability();
    }
    const requestId = options.requestId ?? randomUUID();
    const params: SessionCreateParams = {
      request_id: requestId,
    };
    if (options.cwd !== undefined) {
      params.cwd = options.cwd;
    }
    if (options.name !== undefined) {
      params.name = options.name;
    }

    let registered: Session | undefined;
    try {
      await this.connection.request("session.create", params, {
        onResult: (result) => {
          registered = this.registerSession(result as MareLiveSession, options);
        },
      });
    } catch (err) {
      throw attachRequestId(err, requestId);
    }
    return registered!;
  }

  async resumeSession(
    sessionId: string,
    options: ResumeSessionOptions = {},
  ): Promise<Session> {
    if (!this.supports("session.load")) {
      throw new UnsupportedError("session.load");
    }
    if (options.onApproval) {
      await this.ensureApprovalsCapability();
    }
    const params: SessionLoadParams = {
      session_id: sessionId,
    };

    let registered: Session | undefined;
    await this.connection.request("session.load", params, {
      onResult: (result) => {
        registered = this.registerSession(result as MareLiveSession, options);
      },
    });
    return registered!;
  }

  close(): Promise<void> {
    if (!this.closePromise) {
      this.closePromise = this.performClose();
    }
    return this.closePromise;
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }

  private async handshake(options: MareOptions): Promise<void> {
    const params: InitializeParams = {
      protocol_version: PROTOCOL_VERSION,
      client: options.clientInfo ?? { name: "mare-sdk-typescript" },
      capabilities: { ...this.capabilities },
    };
    if (options.callbackTimeoutMs !== undefined) {
      params.callback_timeout_ms = options.callbackTimeoutMs;
    }
    if (options.approvalTimeoutMs !== undefined) {
      params.approval_timeout_ms = options.approvalTimeoutMs;
    }

    let result: InitializeResult;
    try {
      result = (await this.connection.request("initialize", params, {
        onResult: (raw) => {
          const init = raw as InitializeResult;
          if (isLiveSessionSnapshot(init?.session)) {
            this._startupSession = this.registerSession(init.session);
          }
        },
      })) as InitializeResult;
    } catch (err) {
      if (err instanceof MareRpcError && err.dataCode === "unsupported_version") {
        throw new IncompatibleServerError(PROTOCOL_VERSION, parseServerProtocol(err));
      }
      throw err;
    }

    this._protocolVersion = result.protocol_version;
    this._server = result.server;
    this.methodSet = new Set(result.capabilities?.methods ?? []);
    this.initialized = true;
  }

  private registerSession(
    snapshot: MareLiveSession,
    options?: SessionOptions,
  ): Session {
    const existing = this.sessions.get(snapshot.session_id);
    if (existing) {
      existing.updateSnapshot(snapshot);
      if (options?.onApproval !== undefined) {
        existing.onApproval(options.onApproval);
      }
      return existing;
    }
    const session = new Session(this.hostAdapter, snapshot, options);
    this.sessions.set(session.id, session);
    this.eventRouter.register(session.id, (event) => {
      session.dispatchEvent(event);
    });
    return session;
  }

  private async ensureApprovalsCapability(): Promise<void> {
    if (this.capabilities.approvals) {
      return;
    }
    if (this.pendingCapabilityUpdate) {
      return this.pendingCapabilityUpdate;
    }
    if (!this.supports("connection.set_capabilities")) {
      throw new UnsupportedError("connection.set_capabilities");
    }
    this.hasCapabilityError = false;
    this.pendingCapabilityError = undefined;
    const nextCapabilities = { ...this.capabilities, approvals: true };
    const params: SetCapabilitiesParams = {
      capabilities: nextCapabilities,
    };
    const promise = this.connection
      .request("connection.set_capabilities", params)
      .then(() => {
        this.capabilities.approvals = true;
      })
      .catch((err: unknown) => {
        this.hasCapabilityError = true;
        this.pendingCapabilityError = err;
        throw err;
      })
      .finally(() => {
        if (this.pendingCapabilityUpdate === promise) {
          this.pendingCapabilityUpdate = undefined;
        }
      });
    this.pendingCapabilityUpdate = promise;
    return promise;
  }

  private async awaitPendingCapabilities(): Promise<void> {
    if (this.pendingCapabilityUpdate) {
      await this.pendingCapabilityUpdate;
    }
    if (this.hasCapabilityError) {
      const err = this.pendingCapabilityError;
      this.hasCapabilityError = false;
      this.pendingCapabilityError = undefined;
      throw err;
    }
  }

  private async performClose(): Promise<void> {
    if (this.initialized && !this.connection.isClosed) {
      let timer: ReturnType<typeof setTimeout> | undefined;
      try {
        await Promise.race([
          this.connection.request("shutdown", {}).catch(() => undefined),
          new Promise<void>((resolve) => {
            timer = setTimeout(resolve, this.shutdownTimeoutMs);
            timer.unref();
          }),
        ]);
      } finally {
        if (timer !== undefined) clearTimeout(timer);
      }
    }
    this.eventRouter.dispose();
    this.connection.dispose();
    await this.transport.close();
  }
}

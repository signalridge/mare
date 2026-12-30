import { randomUUID } from "node:crypto";
import { JsonRpcConnection, type CallbackContext } from "./connection.js";
import {
  IncompatibleServerError,
  MareRpcError,
  TransportClosedError,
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
  type BuiltinHookModes,
  type InitializeParams,
  type InitializeResult,
  type MareLiveSession,
  type McpElicitationParams,
  type McpElicitationResult,
  type Methods,
  type Notifications,
  type ServerInfo,
  type SessionArchiveResult,
  type SessionCreateParams,
  type SessionDeleteResult,
  type SessionForkParams,
  type SessionListParams,
  type SessionListResult,
  type SessionLoadParams,
  type SessionUnarchiveResult,
  type SetCapabilitiesParams,
  type StrictClientCapabilities,
  type UiConfirmParams,
  type UiConfirmResult,
  type UiEditorParams,
  type UiInputParams,
  type UiQuestionsParams,
  type UiQuestionsResult,
  type UiSelectParams,
  type UiSelectResult,
  type UiTextPromptResult,
} from "./protocol.gen.js";
import {
  RegistrationRegistry,
  type HookHandler,
  type HookNonStopValue,
  type HookOptions,
  type HookReturnForMode,
  type HookStop,
  type Registration,
  type ToolDefinition,
} from "./registrations.js";
import { Session, type ApprovalHandler, type SessionHost, type SessionOptions } from "./session.js";
import { StdioTransport, type StdioLaunchOptions } from "./transport/stdio.js";
import type { Transport } from "./transport/types.js";
import {
  DEFAULT_WS_CONNECT_TIMEOUT_MS,
  WebSocketTransport,
  type WebSocketTransportOptions,
} from "./transport/websocket.js";

const DEFAULT_SHUTDOWN_TIMEOUT_MS = 1000;

export interface ClientInfo {
  name: string;
  version?: string;
}

export interface CallOptions {
  signal?: AbortSignal;
}

export type ElicitationHandler = (
  req: McpElicitationParams,
  ctx: CallbackContext,
) => McpElicitationResult | Promise<McpElicitationResult>;

export interface UiHandlers {
  select?: ((req: UiSelectParams, ctx: CallbackContext) => UiSelectResult | Promise<UiSelectResult>) | undefined;
  input?: ((req: UiInputParams, ctx: CallbackContext) => UiTextPromptResult | Promise<UiTextPromptResult>) | undefined;
  confirm?: ((req: UiConfirmParams, ctx: CallbackContext) => UiConfirmResult | Promise<UiConfirmResult>) | undefined;
  editor?: ((req: UiEditorParams, ctx: CallbackContext) => UiTextPromptResult | Promise<UiTextPromptResult>) | undefined;
  questions?: ((req: UiQuestionsParams, ctx: CallbackContext) => UiQuestionsResult | Promise<UiQuestionsResult>) | undefined;
}

export interface MareOptions {
  events?: EventsFilter;
  clientInfo?: ClientInfo;
  callbackTimeoutMs?: number;
  approvalTimeoutMs?: number;
  shutdownTimeoutMs?: number;
  onApproval?: ApprovalHandler;
  onElicitation?: ElicitationHandler;
  ui?: UiHandlers;
}

export type MareSpawnOptions = StdioLaunchOptions & MareOptions;
export type MareConnectOptions = WebSocketTransportOptions & MareOptions;

export interface StartSessionOptions extends SessionOptions {
  cwd?: string;
  name?: string;
  requestId?: string;
}

export type ResumeSessionOptions = SessionOptions;

export interface ForkSessionOptions extends SessionOptions {
  beforeItemId?: string;
  name?: string;
  requestId?: string;
}

const UI_KEYS = ["select", "input", "confirm", "editor", "questions"] as const;
type UiKey = (typeof UI_KEYS)[number];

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

function capabilitiesEqual(a: StrictClientCapabilities, b: StrictClientCapabilities): boolean {
  return (
    a.callbacks === b.callbacks &&
    a.ui === b.ui &&
    a.approvals === b.approvals &&
    a.elicitation === b.elicitation
  );
}

export class Mare implements AsyncDisposable {
  readonly connection: JsonRpcConnection;
  private readonly eventRouter: EventRouter;
  private readonly registrations: RegistrationRegistry;
  private readonly sessions = new Map<string, Session>();
  private readonly shutdownTimeoutMs: number;
  private clientApprovalHandler: ApprovalHandler | undefined;
  private elicitationHandler: ElicitationHandler | undefined;
  private readonly uiHandlers: Partial<UiHandlers> = {};
  private sentCapabilities: StrictClientCapabilities = {
    callbacks: false,
    ui: false,
    approvals: false,
    elicitation: false,
  };
  private pendingSessionApprovals = 0;

  private _server: ServerInfo | undefined;
  private _protocolVersion: string | undefined;
  private _startupSession: Session | undefined;
  private methodSet = new Set<string>();
  private initialized = false;
  private closing = false;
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
    this.elicitationHandler = options.onElicitation;

    this.connection = new JsonRpcConnection(transport);
    this.eventRouter = new EventRouter(this.connection);
    this.registrations = new RegistrationRegistry(this.connection, {
      supports: (method) => this.supports(method),
      flushCapabilities: () => this.flushCapabilities(),
      scheduleCapabilitySync: () => this.scheduleCapabilitySync(),
    });
    this.hostAdapter = {
      connection: this.connection,
      eventsFilter: options.events,
      supports: (method) => this.supports(method),
      syncCapabilities: () => this.scheduleCapabilitySync(),
      awaitPendingCapabilities: () => this.awaitPendingCapabilities(),
      onSessionClosed: (sessionId) => this.handleSessionClosed(sessionId),
      registerTool: (def) => this.tool(def),
      registerHook: (event, handler, opts) => this.registrations.registerHook(event, handler, opts),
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

    if (options.onElicitation !== undefined) {
      this.applyElicitationHandler(options.onElicitation);
    }
    if (options.ui !== undefined) {
      this.applyUiHandlers(options.ui);
    }
  }

  static async spawn(options: MareSpawnOptions = {}): Promise<Mare> {
    const transport = new StdioTransport(options);
    return Mare.fromTransport(transport, options);
  }

  static async connect(options: MareConnectOptions): Promise<Mare> {
    const connectTimeoutMs = options.connectTimeoutMs ?? DEFAULT_WS_CONNECT_TIMEOUT_MS;
    const deadline = Date.now() + connectTimeoutMs;
    const transport = await WebSocketTransport.connect(options);
    const remainingMs = Math.max(1, deadline - Date.now());
    let timer: ReturnType<typeof setTimeout> | undefined;
    let timedOut = false;
    const fromTransportPromise = Mare.fromTransport(transport, options);
    try {
      return await Promise.race([
        fromTransportPromise,
        new Promise<never>((_, reject) => {
          timer = setTimeout(() => {
            timedOut = true;
            reject(
              new TransportClosedError(
                `WebSocket handshake to ${transport.toString()} timed out after ${connectTimeoutMs}ms`,
              ),
            );
          }, remainingMs);
          timer.unref();
        }),
      ]);
    } catch (err) {
      if (timedOut) {
        fromTransportPromise.catch(() => undefined);
        await transport.close();
      }
      throw err;
    } finally {
      if (timer !== undefined) clearTimeout(timer);
    }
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

  onApproval(handler: ApprovalHandler | undefined): void {
    this.clientApprovalHandler = handler;
    this.scheduleCapabilitySync();
  }

  onElicitation(handler: ElicitationHandler | undefined): void {
    this.applyElicitationHandler(handler);
    this.scheduleCapabilitySync();
  }

  ui(handlers: UiHandlers): void {
    this.applyUiHandlers(handlers);
    this.scheduleCapabilitySync();
  }

  tool(def: ToolDefinition): Promise<Registration> {
    return this.registrations.registerTool(def);
  }

  hook<E extends string>(
    event: E,
    handler: HookHandler<
      E extends keyof BuiltinHookModes
        ? HookReturnForMode<BuiltinHookModes[E]>
        : HookNonStopValue | HookStop<unknown> | PromiseLike<HookNonStopValue | HookStop<unknown>>
    >,
    options?: HookOptions,
  ): Promise<Registration> {
    return this.registrations.registerHook(event, handler, options);
  }

  async startSession(options: StartSessionOptions = {}): Promise<Session> {
    if (!this.supports("session.create")) {
      throw new UnsupportedError("session.create");
    }
    const reservesApproval = options.onApproval !== undefined;
    if (reservesApproval) this.pendingSessionApprovals += 1;
    try {
      await this.syncCapabilitiesForSessionOption(options);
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
    } finally {
      if (reservesApproval) {
        this.pendingSessionApprovals -= 1;
        this.scheduleCapabilitySync();
      }
    }
  }

  async resumeSession(
    sessionId: string,
    options: ResumeSessionOptions = {},
  ): Promise<Session> {
    if (!this.supports("session.load")) {
      throw new UnsupportedError("session.load");
    }
    const reservesApproval = options.onApproval !== undefined;
    if (reservesApproval) this.pendingSessionApprovals += 1;
    try {
      await this.syncCapabilitiesForSessionOption(options);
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
    } finally {
      if (reservesApproval) {
        this.pendingSessionApprovals -= 1;
        this.scheduleCapabilitySync();
      }
    }
  }

  async forkSession(
    sessionId: string,
    options: ForkSessionOptions = {},
  ): Promise<Session> {
    if (!this.supports("session.fork")) {
      throw new UnsupportedError("session.fork");
    }
    const reservesApproval = options.onApproval !== undefined;
    if (reservesApproval) this.pendingSessionApprovals += 1;
    try {
      await this.syncCapabilitiesForSessionOption(options);
      const requestId = options.requestId ?? randomUUID();
      const params: SessionForkParams = {
        session_id: sessionId,
        request_id: requestId,
      };
      if (options.beforeItemId !== undefined) {
        params.before_item_id = options.beforeItemId;
      }
      if (options.name !== undefined) {
        params.name = options.name;
      }

      let registered: Session | undefined;
      try {
        await this.connection.request("session.fork", params, {
          onResult: (result) => {
            registered = this.registerSession(result as MareLiveSession, options);
          },
        });
      } catch (err) {
        throw attachRequestId(err, requestId);
      }
      return registered!;
    } finally {
      if (reservesApproval) {
        this.pendingSessionApprovals -= 1;
        this.scheduleCapabilitySync();
      }
    }
  }

  listSessions(params?: SessionListParams): Promise<SessionListResult> {
    if (!this.supports("session.list")) {
      return Promise.reject(new UnsupportedError("session.list"));
    }
    return this.connection.request("session.list", params ?? {}) as Promise<SessionListResult>;
  }

  archiveSession(sessionId: string): Promise<SessionArchiveResult> {
    if (!this.supports("session.archive")) {
      return Promise.reject(new UnsupportedError("session.archive"));
    }
    return this.connection.request("session.archive", {
      session_id: sessionId,
    }) as Promise<SessionArchiveResult>;
  }

  unarchiveSession(sessionId: string): Promise<SessionUnarchiveResult> {
    if (!this.supports("session.unarchive")) {
      return Promise.reject(new UnsupportedError("session.unarchive"));
    }
    return this.connection.request("session.unarchive", {
      session_id: sessionId,
    }) as Promise<SessionUnarchiveResult>;
  }

  /** Irreversible: deletes the session directly with no client-side confirmation guard. */
  deleteSession(sessionId: string): Promise<SessionDeleteResult> {
    if (!this.supports("session.delete")) {
      return Promise.reject(new UnsupportedError("session.delete"));
    }
    return this.connection.request("session.delete", {
      session_id: sessionId,
    }) as Promise<SessionDeleteResult>;
  }

  close(): Promise<void> {
    if (!this.closePromise) {
      this.closing = true;
      this.closePromise = this.performClose();
    }
    return this.closePromise;
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }

  private applyElicitationHandler(handler: ElicitationHandler | undefined): void {
    this.elicitationHandler = handler;
    this.connection.setCallbackHandler(
      "mcp.elicitation",
      handler ? (params, ctx) => handler(params as McpElicitationParams, ctx) : undefined,
    );
  }

  private applyUiHandlers(handlers: UiHandlers): void {
    for (const key of UI_KEYS) {
      if (!Object.prototype.hasOwnProperty.call(handlers, key)) continue;
      const fn = handlers[key];
      if (fn) {
        this.setUiCallback(key, fn);
      } else {
        delete this.uiHandlers[key];
        this.connection.setCallbackHandler(`ui.${key}`, undefined);
      }
    }
  }

  private setUiCallback(key: UiKey, fn: NonNullable<UiHandlers[UiKey]>): void {
    (this.uiHandlers as Record<UiKey, unknown>)[key] = fn;
    this.connection.setCallbackHandler(`ui.${key}`, (params, ctx) =>
      (fn as (req: unknown, ctx: CallbackContext) => unknown)(params, ctx),
    );
  }

  private desiredCapabilities(): StrictClientCapabilities {
    let hasApproval =
      this.clientApprovalHandler !== undefined || this.pendingSessionApprovals > 0;
    if (!hasApproval) {
      for (const session of this.sessions.values()) {
        if (session.approvalHandler !== undefined) {
          hasApproval = true;
          break;
        }
      }
    }
    const hasUi = UI_KEYS.some((key) => this.uiHandlers[key] !== undefined);
    return {
      callbacks: this.registrations.wantsCallbacks,
      ui: hasUi,
      approvals: hasApproval,
      elicitation: this.elicitationHandler !== undefined,
    };
  }

  private async handshake(options: MareOptions): Promise<void> {
    const initialCaps = this.desiredCapabilities();
    const params: InitializeParams = {
      protocol_version: PROTOCOL_VERSION,
      client: options.clientInfo ?? { name: "mare-sdk-typescript" },
      capabilities: { ...initialCaps },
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
    const active = result.capabilities?.callbacks;
    this.sentCapabilities = {
      callbacks: active?.callbacks ?? initialCaps.callbacks,
      ui: active?.ui ?? initialCaps.ui,
      approvals: active?.approvals ?? initialCaps.approvals,
      elicitation: active?.elicitation ?? initialCaps.elicitation,
    };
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
    this.eventRouter.register(session.id, {
      onEvent: (event) => session.dispatchEvent(event),
      onLagged: (lagged) => session.dispatchLagged(lagged),
      onSnapshot: (snap) => session.dispatchSnapshot(snap),
      onClose: (err) => session.dispatchClose(err),
    });
    return session;
  }

  private handleSessionClosed(sessionId: string): void {
    this.sessions.delete(sessionId);
    this.eventRouter.unregister(sessionId);
    this.registrations.onSessionClosed(sessionId);
    this.scheduleCapabilitySync();
  }

  private async syncCapabilitiesForSessionOption(options: SessionOptions): Promise<void> {
    if (!options.onApproval || this.sentCapabilities.approvals) return;
    await this.flushCapabilities();
  }

  private scheduleCapabilitySync(): void {
    if (!this.initialized || this.closing || this.connection.isClosed) return;
    if (capabilitiesEqual(this.desiredCapabilities(), this.sentCapabilities)) return;
    void this.flushCapabilities().catch(() => {
      // Surfaced on the next awaited session/turn operation via awaitPendingCapabilities().
    });
  }

  private flushCapabilities(override?: StrictClientCapabilities): Promise<void> {
    if (!this.initialized || this.closing || this.connection.isClosed) {
      return Promise.resolve();
    }
    const target = override ?? this.desiredCapabilities();
    if (capabilitiesEqual(target, this.sentCapabilities) && !this.pendingCapabilityUpdate) {
      return Promise.resolve();
    }
    if (this.pendingCapabilityUpdate) {
      return this.pendingCapabilityUpdate;
    }
    if (!this.supports("connection.set_capabilities")) {
      const err = new UnsupportedError("connection.set_capabilities");
      this.hasCapabilityError = true;
      this.pendingCapabilityError = err;
      return Promise.reject(err);
    }

    this.hasCapabilityError = false;
    this.pendingCapabilityError = undefined;
    let firstTarget: StrictClientCapabilities | undefined = target;

    const runLoop = async (): Promise<void> => {
      while (!this.closing && !this.connection.isClosed) {
        const next = firstTarget ?? this.desiredCapabilities();
        firstTarget = undefined;
        if (capabilitiesEqual(next, this.sentCapabilities)) {
          return;
        }
        const params: SetCapabilitiesParams = { capabilities: { ...next } };
        await this.connection.request("connection.set_capabilities", params);
        this.sentCapabilities = { ...next };
      }
    };

    const promise = runLoop()
      .catch((err: unknown) => {
        if (this.closing || this.connection.isClosed) return;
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
    this.registrations.dispose();
    this.connection.dispose();
    this.eventRouter.dispose();
    this.sessions.clear();
    await this.transport.close();
  }
}

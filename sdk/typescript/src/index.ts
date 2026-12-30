export {
  Mare,
  type CallOptions,
  type ClientInfo,
  type MareOptions,
  type MareSpawnOptions,
  type ResumeSessionOptions,
  type StartSessionOptions,
} from "./client.js";
export type { CallbackContext } from "./connection.js";
export {
  AbortError,
  BusyError,
  IncompatibleServerError,
  MareError,
  MareRpcError,
  REJECTED_BEFORE_COMMIT_CODES,
  TransportClosedError,
  UnsupportedError,
  UsageError,
  isRejectedBeforeCommit,
  type TransportClosedDetails,
} from "./errors.js";
export type { EventsFilter } from "./events.js";
export {
  Session,
  type ApprovalHandler,
  type RunOptions,
  type SessionOptions,
  type TurnResult,
} from "./session.js";
export { StdioTransport, type StdioLaunchOptions } from "./transport/stdio.js";
export type { Transport, TransportCloseInfo } from "./transport/types.js";
export {
  MARE_VERSION,
  PROTOCOL_VERSION,
  type AgentPromptParams,
  type AgentPromptResult,
  type AgentWaitParams,
  type AgentWaitResult,
  type ApprovalRequestParams,
  type ApprovalRequestResult,
  type BuiltinHookModes,
  type Callbacks,
  type ClientNotifications,
  type ErrorCode,
  type EventEnvelope,
  type EventParams,
  type InitializeParams,
  type InitializeResult,
  type MareLiveSession,
  type Methods,
  type Notifications,
  type PublicEvent,
  type ServerInfo,
  type SessionCreateParams,
  type SessionLoadParams,
  type UnknownEvent,
} from "./protocol.gen.js";

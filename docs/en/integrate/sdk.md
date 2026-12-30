# TypeScript SDK

The official TypeScript SDK lives in [`sdk/typescript`](../../../sdk/typescript/README.md) inside the mare repository and wraps [mare RPC 3.3](rpc.md) with wire types generated directly from `mare rpc schema` (`scripts/gen_sdk.py`). It has **zero runtime dependencies** and requires **Node.js >= 22**.

> **Status (v1):** The package is currently private (`"private": true`) in this repository and is not yet published to npm. This v1 covers spawning mare over stdio, custom transports, typed and untyped `call()`, SDK-owned event subscription, `startSession`/`resumeSession`, `Session.run`, and approval callbacks. Turn streaming, steering, host tools, hooks, WebSocket attach, and the Python SDK are planned follow-up steps.

## Build and run locally

From the repository root:

```sh
just sdk
```

Or inside `sdk/typescript`:

```sh
npm ci --prefer-offline --ignore-scripts --no-audit --no-fund
npm run build
npm test
```

Compiled JavaScript and `.d.ts` declarations are written to `sdk/typescript/dist/`. Tests run against the compiled output in `dist-test/` and use this repository's debug binary (`MARE_BIN` or `target/debug/mare`) with the scripted `faux` provider.

## Spawning mare vs custom transports

Use `Mare.spawn()` to launch `mare --rpc` over stdio pipes:

```ts
import { Mare } from "@signalridge/mare-sdk";

await using mare = await Mare.spawn({
  model: "faux/echo",
  persist: false,
  onApproval: async (req) => ({ decision: "deny", reason: "interactive approval disabled" }),
});

const session = await mare.startSession();
const result = await session.run("Summarize this repository.");
console.log(result.text ?? "");
```

Binary lookup order is `mareBin`, then `$MARE_BIN`, then `mare` on `PATH`. Launch options map directly onto existing CLI flags (`cwd` → `-C`, `model` → `--model`, `permission` → `--permission`, `approvalPolicy` → `--approval-policy`, `trust` → `--trust` / `--no-trust`, `persist: false` → `--no-session`, `set` → `--set k=v`, plus extra `args`). `home` sets `MARE_HOME`. When `env` is supplied, it **replaces** the child environment instead of inheriting it.

Use `Mare.fromTransport(transport, options)` to run the same handshake and RPC peer over any custom transport implementing `{ send, onMessage, onClose, close }`.

## Sessions and `run()`

- `mare.startSession({ cwd?, name?, requestId?, onApproval? })` calls `session.create` with a `request_id` (UUID by default) and registers the `Session` synchronously when the reply arrives.
- `mare.resumeSession(sessionId, { onApproval? })` calls `session.load`. A missing session ID fails with an error and never falls back to creating a new session.
- `session.run(input, { outputSchema?, parse?, signal?, requestId?, effort? })` sends `agent.prompt` with `when_busy: "reject"` and a `request_id`, then waits with `agent.wait`:
  - **Structured output:** When `outputSchema` is passed, mare validates the final output server-side. `run()` returns `wait`'s result unchanged (`structured` included). When `parse` is given, it runs only on completed turns with `structured !== undefined` and stores its return value in `result.parsed`. The SDK does not repair invalid output; failed turns pass through with `parse` uncalled.
  - **Busy turns:** `when_busy: "reject"` surfaces busy sessions as `BusyError` (safe to retry after the turn finishes). To queue a prompt instead, use `mare.call("agent.prompt", { session_id, input, when_busy: "queue" })`.
  - **Cancellation:** Aborting `signal` before start throws `AbortError` without sending `agent.prompt`. Aborting during a turn sends `agent.cancel` for that `turn_id` and rejects with `AbortError`.

## Event subscription

In mare, `events.subscribe` is connection-wide state: one explicit per-session `events.subscribe` narrows the whole connection and drops every other session's scope-all subscription.

To prevent callers from silently cutting other sessions' streams, the SDK owns `events.subscribe`:

1. Immediately after `initialize`, the SDK sends **one** live-only `events.subscribe { scope: "all", include?, exclude? }`. Pass `events: { include, exclude }` on `Mare.spawn` / `Mare.fromTransport` to set the filter.
2. `session.create` and `session.load` rely on mare's default auto-subscribe (the SDK never passes `subscribe: false` and never sends per-session subscribes).
3. `event` notifications are routed by `session_id` to their `Session`. Raw `mare.on("event", ...)` still observes every event on the connection, including events for sessions not registered through `startSession`/`resumeSession`.
4. Calling `mare.call("events.subscribe", ...)` is reserved and fails locally with `UsageError`. If you need direct control over `events.subscribe`, use a custom transport directly; doing so replaces the SDK's routing.

## Approvals

Install a client-level handler via `onApproval` on `Mare.spawn` / `Mare.fromTransport`, and override it per session via `onApproval` on `startSession` / `resumeSession` or `session.onApproval(handler)`.

- `approval.request` routes to the matching `Session`'s handler, else the client handler.
- The SDK only declares `capabilities.approvals: true` when a handler is installed. Without a handler, mare does not send `approval.request` and denies approvals automatically.
- Adding a session handler when `capabilities.approvals` was initially `false` calls `connection.set_capabilities` with all four capability booleans.
- If a handler throws, the SDK responds with a bounded JSON-RPC error without stack traces or environment data; mare treats that error, timeouts, and disconnects as `deny`.
- If mare sends `$/cancel_request` for a pending approval, the handler's `ctx.signal` aborts and any late return value is dropped.

## Calling methods and plugin services

`mare.call()` has two overloads:

- **Typed overload** over built-in catalog methods (`Methods`), generated from `mare rpc schema`.
- **Untyped overload** `call(method: string, params?: unknown)` for plugin services registered at runtime (including services added after `initialize`, such as after `/reload`).

Because plugin services can appear after `initialize`, the untyped overload is not gated locally by `supports()`; mare's `-32601` (`method_not_found`) response is authoritative and surfaces as `MareRpcError`. Use `mare.supports(method)` or `mare.call("services.list")` when you want to check availability first.

## Errors and safe resends

All errors inherit from `MareError`:

- `MareRpcError`: carries `code`, `dataCode` (`error.data.code`), `data`, `retryableBeforeCommit`, and optional `requestId`.
- `BusyError`: subclass of `MareRpcError` when `dataCode === "busy"`.
- `TransportClosedError`: includes bounded `stderrTail` (up to 64 KiB), `exitCode`, `signal`, and optional `requestId`.
- `IncompatibleServerError`: thrown when the server reports a different RPC protocol major version (child process is reaped).
- `UnsupportedError`: thrown locally by typed wrappers when `supports(method)` is `false`.
- `UsageError`: invalid SDK usage, such as calling the reserved `events.subscribe` method.
- `AbortError`: caller aborted via `AbortSignal`.

The SDK never retries requests automatically. For `agent.prompt` and `session.create`, a `request_id` is always sent (caller's `requestId` or a generated UUID). Errors outside mare's rejected-before-commit list (`isRejectedBeforeCommit(code)`) and `TransportClosedError` carry `requestId`. When retrying against the same host, resend with the same `requestId` so mare can deduplicate. After spawning a new stdio process (receipts are process-local), check `agent.list_messages` or `session.list` before resending.

## Version compatibility

The SDK speaks protocol `3.3` (`PROTOCOL_VERSION`). A server with a different major version fails handshake with `IncompatibleServerError`. A server with an older minor version is accepted; `mare.supports(method)` checks `initialize.result.capabilities.methods`, and typed wrappers throw `UnsupportedError` before sending if a method is absent.

## Closing

`mare.close()` is idempotent (concurrent calls share the same shutdown promise) and implements `[Symbol.asyncDispose]`:

1. Send `shutdown` (bounded by `shutdownTimeoutMs`, default 1000 ms).
2. Close stdin so mare exits cleanly.
3. On Unix, send `SIGTERM` (bounded by `killTimeoutMs`, default 1000 ms).
4. Send `SIGKILL` if the process is still alive (bounded wait).

`close()` resolves once the child has exited, and a closed client rejects subsequent requests with `TransportClosedError`.

## See also

- [RPC guide](rpc.md) — full protocol specification and minimal stdlib Python client
- [RPC reference](../reference/rpc.md) — generated catalog of methods, callbacks, notifications, and error codes
- [`sdk/typescript/README.md`](../../../sdk/typescript/README.md) — package quickstart

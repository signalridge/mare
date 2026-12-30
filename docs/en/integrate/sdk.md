# Client SDKs (TypeScript and Python)

The official client SDKs live in [`sdk/typescript`](../../../sdk/typescript/README.md) and [`sdk/python`](../../../sdk/python/README.md) inside the mare repository and wrap [mare RPC 3.3](rpc.md) with wire types generated directly from `mare rpc schema` (`scripts/gen_sdk.py`). Both have **zero runtime dependencies**. TypeScript requires **Node.js >= 22**; Python requires **Python >= 3.11** (asyncio core, `mare_sdk`).

> **Status:** Both packages are currently private in this repository and not yet published to npm or PyPI. The TypeScript SDK covers stdio spawn, WebSocket connect (`mare --web`), custom transports, typed and untyped `call()`, SDK-owned event subscription, `startSession`/`resumeSession`/`forkSession`, session lifecycle ops, `Session.run`, streaming `TurnHandle`, dynamic `approval`/`elicitation`/`ui.*` callbacks, host tools (`tool()`), and runtime-mode hooks (`hook()`). The Python SDK (`mare_sdk`) mirrors the full API in `snake_case` and `asyncio`, plus an optional WebSocket extra (`mare-sdk[ws]`) and a synchronous facade (`mare_sdk.sync`). Packaging and publishing for both packages are planned follow-up steps.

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

For Python only (from the repository root):

```sh
PYTHONPATH=sdk/python/src python3 -X dev -W error -m unittest discover -s sdk/python/tests
```

Compiled TypeScript JavaScript and `.d.ts` declarations are written to `sdk/typescript/dist/`. Both test suites use this repository's debug binary (`MARE_BIN` or `target/debug/mare`) with the scripted `faux` provider.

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

Python (`asyncio`, `snake_case`):

```python
import mare_sdk

async with await mare_sdk.spawn(
    model="faux/echo",
    persist=False,
    on_approval=lambda _req, _ctx: {"decision": "deny", "reason": "interactive approval disabled"},
) as mare:
    session = await mare.start_session()
    result = await session.run("Summarize this repository.")
    print(result.get("text") or "")
```

Binary lookup order is `mareBin`/`mare_bin`, then `$MARE_BIN`, then `mare` on `PATH` (`mare.exe` on Windows). Launch options map directly onto existing CLI flags (`cwd` → `-C`, `model` → `--model`, `permission` → `--permission`, `approvalPolicy`/`approval_policy` → `--approval-policy`, `trust` → `--trust` / `--no-trust`, `persist: false`/`persist=False` → `--no-session`, `set`/`set_options` → `--set k=v`, plus extra `args`). `home` sets `MARE_HOME`. When `env` is supplied, it **replaces** the child environment instead of inheriting it.

Use `Mare.fromTransport(transport, options)` (TypeScript) or `mare_sdk.from_transport(transport, ...)` (Python) to run the same handshake and RPC peer over any custom transport implementing `send`, `onMessage`/`on_message`, `onClose`/`on_close`, and `close`.

## Connecting to `mare --web` over WebSocket

Use `Mare.connect()` to attach to a running `mare --web` listener (`ws://` or `wss://` ending in `/rpc`):

```ts
import { Mare } from "@signalridge/mare-sdk";

await using mare = await Mare.connect({
  url: "ws://127.0.0.1:7432/rpc",
  tokenFile: process.env.MARE_TOKEN_FILE,
});

const session = await mare.startSession();
const result = await session.run("Summarize this repository.");
console.log(result.text ?? "");
```

- **Runtime requirement:** Works without a custom `socketFactory` on **Node.js >= 22** (global `WebSocket` was unflagged in Node.js 22.0.0 and marked stable in 22.4.0, using Undici's `headers` option).
- **Token handling:** Pass either `token` or `tokenFile` (never both). `tokenFile` is read at connect time; read errors name the file path and never its content. Tokens and URL userinfo (username and password) are stripped or redacted from error messages, close reasons, and `toString()`.
- **Header vs query auth:** By default (`authTransport: "auto"`), the SDK sends `Authorization: Bearer <token>` whenever the runtime or `socketFactory` supports handshake headers (Node.js >= 22, Bun, or custom `socketFactory`), and falls back to `?token=` only otherwise. Passing `authTransport: "header"` fails with `UsageError` if handshake headers are unavailable. **Warning:** `?token=` query strings can be recorded in proxy and server access logs; prefer header auth whenever available.
- **Auth failure & no reconnect:** Close code `4001` rejects or closes with `AuthError`. When the token file is rotated externally (for example via `mare token rotate`), an already-open WebSocket connection is closed with `4001` on the server's next revocation check — the next inbound frame (`Text`, `Ping`, or `Pong`), outbound frame, or server keepalive ping tick (default `15 s`); in-process rotation wakes the pump via its watch channel. Refused connections, wrong paths (HTTP 404), TLS errors, and servers that never answer fail within `connectTimeoutMs` (default `10000` ms) with a bounded error message. Note that Node's global `WebSocket` reports HTTP handshake rejections (including 401/404) as generic close code `1006` without exposing the HTTP status. There is **no automatic reconnect**: when the socket closes, all pending calls and active iterators end just as with stdio.
- **Limits:** Matches stdio and server `MAX_LINE`: `64 MiB` max inbound/outbound UTF-8 message size (`maxMessageBytes`, close `1009`), binary frames rejected with close `1003`, and `64 MiB` outbound `bufferedAmount` cap (`maxBufferedBytes`, close `1013`).
- **Closing:** `mare.close()` disconnects only that WebSocket client and never terminates the `mare --web` server or sessions owned by other clients.

See [`examples/websocket-connect.ts`](../../../sdk/typescript/examples/websocket-connect.ts) for a complete example.

## Sessions and `run()`

- `mare.startSession({ cwd?, name?, requestId?, onApproval? })` calls `session.create` with a `request_id` (UUID by default) and registers the `Session` synchronously when the reply arrives.
- `mare.resumeSession(sessionId, { onApproval? })` calls `session.load`. A missing session ID fails with an error and never falls back to creating a new session.
- `mare.forkSession(sessionId, { beforeItemId?, name?, requestId?, onApproval? })` calls `session.fork` with a `request_id` (UUID by default) and registers the forked `Session` synchronously when the reply arrives. Resending with the same `requestId` on the same host returns the original fork instead of creating a duplicate.
- `mare.listSessions(params?)`, `mare.archiveSession(id)`, `mare.unarchiveSession(id)`, and `mare.deleteSession(id)` are one-line wrappers over the corresponding RPC methods. **Delete is irreversible** and adds no client-side confirmation guard.
- `session.setOptions(values)`, `session.setPermission(name, { confirm? })`, and `session.close({ ifUnused? })` wrap `options.set`, `permissions.set`, and `session.close`. When `session.close()` actually closes the session (`result.closed !== false`), active `events()` iterators finish, pending turn handles fail with `TransportClosedError`, and client capabilities are updated if that session held the last approval handler.
- `session.run(input, { outputSchema?, parse?, signal?, requestId?, effort? })` sends `agent.prompt` with `when_busy: "reject"` and a `request_id`, then waits with `agent.wait`:
  - **Structured output:** When `outputSchema` is passed, mare validates the final output server-side. `run()` returns `wait`'s result unchanged (`structured` included). When `parse` is given, it runs only on completed turns with `structured !== undefined` and stores its return value in `result.parsed`. The SDK does not repair invalid output; failed turns pass through with `parse` uncalled.
  - **Busy turns:** `when_busy: "reject"` surfaces busy sessions as `BusyError` (safe to retry after the turn finishes). To queue a prompt instead, use `session.stream(input, { whenBusy: "queue" })` or `mare.call("agent.prompt", { session_id, input, when_busy: "queue" })`.
  - **Cancellation:** Aborting `signal` before start throws `AbortError` without sending `agent.prompt`. Aborting during a turn sends `agent.cancel` for that `turn_id` and rejects with `AbortError`.

## Streaming turns, steering, and `events()`

Use `session.stream(input, { whenBusy?, outputSchema?, effort?, requestId?, signal?, maxBuffer? })` to obtain a `TurnHandle`:

```ts
import { isEvent, isLaggedEvent } from "@signalridge/mare-sdk";

const turn = await session.stream("Refactor the parser.");
for await (const ev of turn) {
  if (isEvent(ev, "item/delta") && typeof ev.data.delta === "string") {
    process.stdout.write(ev.data.delta);
  } else if (isLaggedEvent(ev)) {
    console.error(`missed events ${ev.from_seq}..${ev.to_seq}`);
  }
}
const result = await turn.wait();
```

- **Pre-reply buffering:** Per [RPC limits](rpc.md#limits), mare can deliver `turn/started` and early events before the `agent.prompt` reply arrives. While a `stream()` prompt is in flight on a session, the router buffers unclaimed events and hands only the new `turn_id`'s events (in order) to the new `TurnHandle`. Events from other or earlier turns are excluded.
- **Queued prompts:** When `when_busy` is `"queue"` (the default for `stream()`) or a compaction is running, `agent.prompt` returns `{ status: "queued", input_id }`. The returned `TurnHandle` tracks `queue/changed` and `item/started`/`item/completed` carrying that `input_id`, binds to its real `turn_id` once started, replays buffered `turn/started` events, and resolves `wait()` against that real turn. Calling `turn.cancel()` while still queued calls `agent.delete_queued`. If the queued input is removed before starting, the iterator and `wait()` reject with `AbortError`. When the turn before it fails or is halted, mare keeps the prompt in the queue without starting it: resume with `mare.call("agent.continue", { session_id })` or cancel the handle.
- **Late join:** `session.turn(turnId, { maxBuffer? })` attaches to future events only and starts with `complete === false`. Iterating probes `agent.wait` with `timeout_ms: 0` so an already-ended turn finishes cleanly without hanging and a non-existent turn throws `MareRpcError`.
- **Bounded buffers and `lagged`:** Every `TurnHandle` and `session.events()` queue is capped at `maxBuffer` (default `1024`). When a slow reader falls behind, older events are merged into a `{ type: "lagged", from_seq, to_seq }` marker and `handle.complete` becomes `false`; `turn/completed` is reserved separately so the iterator still ends. When a server `lagged` notification arrives on a bound turn, the handle uses `agent.wait` (no polling) so the iterator still ends even if `turn/completed` fell in the gap. For an unbound queued prompt, the router checks `agent.list_messages` (for `input_id` + `turn_id`) and `agent.list_queue`: if found in messages it binds and finishes via `agent.wait`; if still queued it keeps waiting; if absent from both it ends with `MareError` rather than hanging.
- **Events filter:** If `events` (`include`/`exclude`) omits `turn/completed`, `TurnHandle` ends cleanly via `agent.wait` (no polling) after all matching admitted events arrive. If `events` omits both `item/started` and `item/completed`, a queued response cannot be observed on the stream and `stream()` fails immediately with `UsageError` — include one of them or pass `whenBusy: "reject"`.
- **Single reader:** Each `TurnHandle` supports one `for await` reader. Starting a second iteration throws `UsageError`; use `session.events()` or `session.turn(id)` for another reader.
- **Early break:** Breaking out of `for await` detaches the listener immediately and releases its buffer **without cancelling the turn**. Call `turn.cancel({ halt?, clearQueue? })` to cancel it.
- **Controls:** `turn.steer(input, { requestId?, clientId?, source? })` sends `agent.steer` with `expected_turn_id` and `request_id` (throws `UsageError` if the prompt is still queued). `session.steer(...)` and `session.cancel(...)` expose the session-level calls.
- **`session.events({ maxBuffer? })`** streams every event of the session (`PublicEvent`, `UnknownEvent`, `{ type: "lagged", ... }`, and `{ type: "snapshot", snapshot }`). `TurnHandle` ignores `snapshot` markers and delivers unknown plugin/future events unchanged.
- **Termination:** Every turn outcome ends the iterator and settles `wait()` — normal completion, error, interrupt, cancel by another client, refused prompt, `session.close()`, `mare.close()`, lost connection, or process exit (`TransportClosedError`). On disconnect or close, any already-buffered unread events drain first before the error is thrown.

See [`examples/stream-steer.ts`](../../../sdk/typescript/examples/stream-steer.ts) for a complete streaming and steering example.

## Approvals, elicitation, and UI callbacks

Install client-level handlers via `Mare.spawn` / `Mare.fromTransport` (`onApproval`, `onElicitation`, `ui`) or update them dynamically with `mare.onApproval(handler)`, `mare.onElicitation(handler)`, and `mare.ui({ select?, input?, confirm?, editor?, questions? })`. Per-session approval overrides are set via `startSession` / `resumeSession` / `forkSession` or `session.onApproval(handler)`.

- `approval.request` routes to the matching `Session`'s handler, else the client handler.
- `mare.ui(...)` merges the supplied keys; passing `undefined` removes that handler.
- Capabilities (`approvals`, `ui`, `elicitation`) are announced **only** while at least one handler for that category is installed. Adding or removing handlers updates mare dynamically via `connection.set_capabilities` (with all four booleans, serialized in order). Without a handler, mare does not send the callback and does not wait for an answer.
- If any callback handler throws or rejects, the SDK answers with a bounded JSON-RPC error without stack traces or environment data; mare treats that error, timeouts, and disconnects as denial/cancellation rather than hanging.
- If mare sends `$/cancel_request` for a pending callback, the handler's `ctx.signal` aborts and any late return value is dropped.

## Host tools and hooks

Register host tools with `mare.tool(def)` (`scope: "all"`) or `session.tool(def)` (`scope: "session"`), and subscribe to hooks with `mare.hook(event, handler, opts?)` or `session.hook(event, handler, opts?)`. Both return a `Registration` with an idempotent `release()` method (also `[Symbol.asyncDispose]`). The SDK enables `capabilities.callbacks` dynamically while any registration is active and withdraws it when the last one is released.

> **Security warning:** Host tools run in **your** process with your process's permissions, completely **outside mare's sandbox**. Every RPC-registered host tool is forced to `unconfined = true` regardless of `sideEffect`. Under both `read-only` and `auto` permission presets, mare still asks for approval (`approval.request` with `unconfined: true`) before running a host tool unless a matching session/saved rule allows it ("Allow and remember" saves a permanent global tool-level allow rule) or the preset is `full-access`. Moreover, `mare.tool()` / `mare.hook()` (`scope: "all"`) registers on **every active session of that server**, including sessions started by other clients — your process will run calls from sessions you did not start. Use `session.tool()` / `session.hook()` (or `{ session }`) to keep a registration scoped to one session.

- **Tool return values & errors:** `execute(args, ctx)` may return a string, an array of content blocks (`text`/`image`), a `{ content, is_error?, terminate?, details? }` object, `undefined` (sent as `{ content: "" }`), or any JSON-serializable value (JSON-encoded into `content`). If `execute` throws or rejects, the SDK returns `{ content: <bounded message>, is_error: true }` without stack traces. Each call ends exactly once.
- **Progress updates:** `ctx.progress(partial)` sends `callback.update`. Updates after the call settles or is aborted are ignored, and each call is capped at `maxProgressUpdates` (default `1024`, matching the server's update channel capacity).
- **Abort & timeout:** `ctx.signal` aborts on `$/cancel_request`, `reg.release()`, `session.close()`, connection loss, or `timeoutMs`. Late resolutions or rejections after abort or timeout are ignored without unhandled rejections. Note: `turn.cancel()` (`mode: "cancel"`) stops the turn and sends `$/cancel_request` immediately; `turn.cancel({ halt: true })` (`mode: "halt"`) is designed to let the running tool finish and then end the turn, so a host tool that never returns holds a halted turn until its timeout (`timeoutMs` or `callback_timeout_ms`).
- **Scope & session reopen:** `mare.tool()` / `mare.hook()` (`scope: "all"`) remain on the connection, apply to every active session on the server (including sessions created by other clients), and are automatically re-injected onto newly created or resumed sessions on that server while the connection stays open. `session.tool()` / `session.hook()` (`scope: "session"`) are removed when that session closes and are **not** restored on `resumeSession()`; re-register them if needed. All registrations owned by a connection are released on disconnect. Duplicate names without `replace: true`, invalid names (must match `^[A-Za-z0-9_-]+$`, 1–64 chars), and invalid schemas fail with the server's `MareRpcError`.
- **Hooks follow runtime `mode`:** mare sends the event's dispatch `mode` with each `callback.call` (`{ event, mode, args }`). The SDK shapes the handler's return value strictly from that runtime `mode` (`BuiltinHookModes` is a compile-time typing hint that also rejects `stop()` on non-waterfall built-in modes at compile time):
  - `emit`: return value ignored (`null` sent). The producer waits until the callback returns or `timeout_ms` expires.
  - `serial` / `parallel` / `policy`: `{ value }` (returning `undefined` sends `{}`, which abstains for `policy` or returns `nil`).
  - `waterfall`: returning `undefined` sends `{ next: true }`, a plain value sends `{ next: true, value }`, and `stop(value)` sends `{ value }` to short-circuit remaining listeners (`stop()` requires a non-null value and throws `UsageError` on any mode other than `waterfall`).
  - Unknown mode: the SDK does not guess and answers a JSON-RPC error naming the mode.
- **Failure semantics:** `policy` hooks **fail closed** (errors, timeouts, disconnects, or invalid answers count as `deny`). `serial`, `parallel`, and `waterfall` propagate errors/timeouts/disconnects to the dispatch. Process-local events (such as `agent/queue`) are rejected by the server with `-32602` (`invalid_arguments`). Plugin-declared events outside the `--clean` catalog work identically as long as the plugin exposes them for remote participation.

See [`examples/tools-and-hooks.ts`](../../../sdk/typescript/examples/tools-and-hooks.ts) for a complete example.

## Event subscription

In mare, `events.subscribe` is connection-wide state: one explicit per-session `events.subscribe` narrows the whole connection and drops every other session's scope-all subscription.

To prevent callers from silently cutting other sessions' streams, the SDK owns `events.subscribe`:

1. Immediately after `initialize`, the SDK sends **one** live-only `events.subscribe { scope: "all", include?, exclude? }`. Pass `events: { include, exclude }` on `Mare.spawn` / `Mare.fromTransport` to set the filter.
2. `session.create`, `session.load`, and `session.fork` rely on mare's default auto-subscribe (the SDK never passes `subscribe: false` and never sends per-session subscribes).
3. `event`, `lagged`, and `snapshot` notifications are routed by `session_id` to their `Session`. Raw `mare.on("event", ...)` still observes every event on the connection, including events for sessions not registered through `startSession`/`resumeSession`/`forkSession`.
4. Calling `mare.call("events.subscribe", ...)` is reserved and fails locally with `UsageError`. If you need direct control over `events.subscribe`, use a custom transport directly; doing so replaces the SDK's routing.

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
- `UsageError`: invalid SDK usage, such as calling the reserved `events.subscribe` method or steering a queued prompt before its turn starts.
- `AbortError`: caller aborted via `AbortSignal` or queued prompt was cancelled/removed before starting.
- `AuthError`: WebSocket authentication failed (close code `4001`, missing/empty `tokenFile`). Carries optional `closeCode` and `reason` and never includes the token.

The SDK never retries requests automatically. For `agent.prompt`, `agent.steer`, `session.create`, and `session.fork`, a `request_id` is always sent (caller's `requestId` or a generated UUID). Errors outside mare's rejected-before-commit list (`isRejectedBeforeCommit(code)`) and `TransportClosedError` carry `requestId`. When retrying against the same host, resend with the same `requestId` so mare can deduplicate. After spawning a new stdio process (receipts are process-local), check `agent.list_messages` or `session.list` before resending.

## Version compatibility

The SDK speaks protocol `3.3` (`PROTOCOL_VERSION`). A server with a different major version fails handshake with `IncompatibleServerError`. A server with an older minor version is accepted; `mare.supports(method)` checks `initialize.result.capabilities.methods`, and typed wrappers throw `UnsupportedError` before sending if a method is absent.

## Closing

`mare.close()` is idempotent (concurrent calls share the same shutdown promise) and implements `[Symbol.asyncDispose]`:

1. Send `shutdown` (bounded by `shutdownTimeoutMs`, default 1000 ms).
2. Close stdin so mare exits cleanly.
3. On Unix, send `SIGTERM` (bounded by `killTimeoutMs`, default 1000 ms).
4. Send `SIGKILL` if the process is still alive (bounded wait).

`close()` resolves once the child has exited, fails any active turn handles and `events()` iterators with `TransportClosedError`, and rejects subsequent requests with `TransportClosedError`.

## See also

- [RPC guide](rpc.md) — full protocol specification and minimal stdlib Python client
- [RPC reference](../reference/rpc.md) — generated catalog of methods, callbacks, notifications, and error codes
- [`sdk/typescript/README.md`](../../../sdk/typescript/README.md) — TypeScript package quickstart
- [`sdk/python/README.md`](../../../sdk/python/README.md) — Python package quickstart

### Python API

The Python SDK (`mare_sdk`) mirrors the TypeScript API in `snake_case` using `asyncio` and Python 3.11+ `TypedDict` types generated from the same catalog (with `py.typed` included). All examples live under `sdk/python/examples/`: [`basic.py`](../../../sdk/python/examples/basic.py), [`stream_steer.py`](../../../sdk/python/examples/stream_steer.py), [`tools_and_hooks.py`](../../../sdk/python/examples/tools_and_hooks.py), [`websocket_connect.py`](../../../sdk/python/examples/websocket_connect.py), and [`sync_basic.py`](../../../sdk/python/examples/sync_basic.py).

- **Core names:** `spawn`, `connect`, `from_transport`, `start_session`, `resume_session`, `fork_session`, `list_sessions`, `archive_session`, `unarchive_session`, `delete_session`, `on_approval`, `on_elicitation`, `ui(...)`, `tool`, `hook`, `call`, `on`, `supports`, `close`; `Session` adds `run`, `stream`, `turn`, `events`, `steer`, `cancel`, `set_options`, `set_permission`, `on_approval`, `tool`, `hook`, `close`; `TurnHandle` adds `async for ev in handle`, `steer`, `cancel(halt=...)`, `wait`, `turn_id`, `input_id`, `complete`, `ended`, `status`.
- **Predicates and errors:** `is_event`, `is_lagged_event`, `is_snapshot_event`, `MareError`, `MareRpcError`, `BusyError`, `TransportClosedError`, `IncompatibleServerError`, `UnsupportedError`, `UsageError`, `AbortError`, `AuthError`.
- **Cancellation:** cancelling an awaited `call()` sends `$/cancel_request`; cancelling `run()` sends `agent.cancel`; breaking out of `async for ev in turn` detaches without cancelling the turn. In the `asyncio` client, a sync approval/elicitation/UI/hook handler blocks the event loop; use `async def` if it awaits or blocks.
- **Process group:** `StdioTransport` spawns `mare` in its own process group (`start_new_session=True` on POSIX, `CREATE_NEW_PROCESS_GROUP` on Windows) so terminal `Ctrl+C` lets a host handling `SIGINT` cancel the turn instead of killing `mare`. On POSIX, `close()` signals the whole process group.

#### Python host tools

```python
async def echo(args: dict[str, Any], ctx: mare_sdk.ToolExecutionContext) -> str:
    ctx.progress({"step": "formatting"})
    return f"host:{args['text']}"

async with await mare.tool(
    name="echo",
    description="Echo text from the host process.",
    side_effect="read",
    parameters={"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
    execute=echo,
) as reg:
    result = await session.run("Call echo.")
```

- `parameters` is a plain `dict` (no `pydantic` dependency).
- **Host tools run in your Python process, outside mare's sandbox** (`unconfined = true` regardless of `side_effect`). `mare.tool()` applies to every active session on the server, including sessions started by other clients; use `session.tool()` to scope to one session.
- Sync `execute` functions run on their own daemon thread so blocking calls never stall the event loop. Python cannot forcibly kill a thread: poll `ctx.is_cancelled` or wait on `ctx.cancel_event` so cancelled or timed-out tools exit promptly.
- `ctx.progress(partial)` is thread-safe, snapshots the payload when called, ignores updates after the call ends or cancels, and enforces `max_progress_updates` (default `1024`).

#### Python hooks

```python
def guard(args: list[Any], ctx: mare_sdk.HookContext) -> object:
    if ctx.mode == "waterfall":
        return mare_sdk.stop({"text": "short-circuited"})
    return {"decision": "deny", "reason": "blocked"}

async with await mare.hook("tool/before", guard) as reg:
    ...
```

- Answers are built from the runtime `mode` sent by mare: `emit` ignores the return value; `serial`/`parallel`/`policy` treat `None` as `{}` (abstain) and wrap any other value in `{"value": value}`; `waterfall` treats `None` as `{"next": True}`, plain values as `{"next": True, "value": value}`, and `mare_sdk.stop(value)` (non-`None` only) as `{"value": value}`.
- An unknown `mode` or `stop()` outside `waterfall` raises `UsageError`.

#### Python WebSocket (`mare-sdk[ws]`)

```python
async with await mare_sdk.connect(url="ws://127.0.0.1:7432/rpc", token_file=path) as mare:
    session = await mare.start_session()
    print((await session.run("Hello")).get("text") or "")
```

- Install the optional extra with `pip install "mare-sdk[ws]"` (`websockets>=15,<18`). Importing `mare_sdk` never imports `websockets`; calling `connect()` without it raises `ImportError` telling you what to install.
- By default (`proxy=None`), ambient proxy variables (`HTTP_PROXY`, `HTTPS_PROXY`, `WS_PROXY`, `WSS_PROXY`, `ALL_PROXY`) are bypassed for loopback hosts (`127.0.0.1`, `localhost`, `::1`, `::ffff:127.0.0.1`) so tokens never go to a proxy for local servers. Remote hosts follow environment proxies unless `proxy=False` is passed; pass `proxy=True` or a proxy URL to opt in explicitly.
- Redirects (3xx) are never followed, `connect_timeout_ms` covers both the WebSocket upgrade and the `initialize` handshake, and `4001` raises `AuthError`. Exact HTTP handshake statuses (such as `HTTP 404`) are reported in `TransportClosedError`.
- Live WebSocket tests skip with install instructions when `websockets` is missing. CI installs the pinned, hashed `sdk/python/requirements-ws.txt` and sets `MARE_REQUIRE_WS_TESTS=1` so tests never skip.

#### Python synchronous client (`mare_sdk.sync`)

```python
from mare_sdk import sync

with sync.spawn(persist=False, on_approval=lambda req, ctx: {"decision": "allow"}) as mare:
    session = mare.start_session()
    print(session.run("Summarize this repo.").get("text") or "")
```

- Drives the async client on one private daemon event-loop thread (`spawn`, `connect`, `from_transport`, `Mare`, `Session`, `TurnHandle`, `Registration`). Multiple caller threads may share one client safely.
- Pressing `Ctrl+C` (`KeyboardInterrupt`) during `run()` cancels the active turn and raises `KeyboardInterrupt` promptly; because `mare` runs in its own process group, subsequent calls on the same client keep working.
- Sync `on_approval`, `on_elicitation`, `ui`, and `hook` handlers run on their own daemon threads, so blocking calls like `input("allow? ")` do not stall other threads, keep WebSocket pings alive, and may call the facade again (for example `session.set_permission(...)`) without deadlocking.
- Calling `mare_sdk.sync` from inside a running `asyncio` event loop raises `UsageError`. Exiting without `close()` triggers an `atexit` shutdown of open clients and signals running sync tools via `ctx.is_cancelled`; because tools run on daemon threads, a stuck tool does not block interpreter exit (it stops abruptly when the process exits).
- Do **not** share a live `mare_sdk.sync.Mare` across `os.fork()` or `multiprocessing` `"fork"` mode; create clients inside each child process or use `"spawn"`.
- When stopping iteration early, wrap `with iter(turn) as it:` (or call `.close()`) to detach immediately without cancelling the turn.
- Not yet included in Python (planned follow-up): PyPI packaging and publishing.

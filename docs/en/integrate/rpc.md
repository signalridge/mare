# RPC

`mare --rpc` runs mare as a JSON-RPC 2.0 server on stdin and stdout, so any program that can start a process and read lines can drive sessions, register tools and hooks, and answer approvals. This page covers the transport, the handshake, the method groups, the callbacks mare sends back, and the peer socket.

## Start the server

```sh
mare --rpc --no-session
```

`--mode rpc` is the same thing. Every message is one JSON object on one line. stdout carries protocol messages only; logs go to the log file (see [Files](../reference/files.md)). The process serves one host over stdin and stdout: there is no port and no authentication, because only the parent process holds the pipe.

Closing stdin (or a read error) ends the session, cancels the active turn and exits with code 0. For one-shot prompts use headless mode instead (see [Headless mode](../use/headless.md)).

Print the JSON Schemas for the protocol with:

```sh
mare rpc schema > mare-rpc.schema.json
```

The output is a catalog, not a schema for one whole message. Its top-level keys are `envelope`, `methods`, `callbacks`, `notifications`, `clientNotifications`, `errors` and `headless`, plus `protocolVersion`. Entries point at each other with `$ref`, so resolve them against the complete catalog. Field names use `snake_case` consistently across all wire payloads (`protocol_version`, `callback_timeout_ms`, `turn_id`, `session_id`, `registration_id`, events, and contract service methods).

## A minimal client

This Python client starts mare, runs the handshake, sends one prompt and waits for the answer. It uses the standard library only.

```python
import json
import subprocess

proc = subprocess.Popen(
    ["mare", "--rpc", "--no-session"],
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1,
)
next_id = 0


def send(msg):
    msg["jsonrpc"] = "2.0"
    proc.stdin.write(json.dumps(msg) + "\n")
    proc.stdin.flush()


def handle(msg):
    """Notifications and callbacks that arrive while we wait for a response."""
    method = msg["method"]
    if method == "event":
        print("event", msg["params"]["type"])
    elif method == "approval.request":
        send({"id": msg["id"], "result": {"decision": "deny"}})
    elif "id" in msg:  # a callback we did not declare support for
        send({"id": msg["id"], "error": {"code": -32601, "message": "not supported"}})


def call(method, params=None):
    global next_id
    next_id += 1
    rid = next_id
    send({"id": rid, "method": method, "params": params or {}})
    for line in proc.stdout:
        msg = json.loads(line)
        if "method" in msg:
            handle(msg)
        elif msg.get("id") == rid:
            if "error" in msg:
                raise RuntimeError(msg["error"])
            return msg["result"]
    raise RuntimeError("mare closed stdout")


call("initialize", {
    "protocol_version": "3.0",
    "client": {"name": "demo", "version": "0.1"},
    "capabilities": {"approvals": True},
})
result = call("prompt", {"text": "Summarize this repository", "wait": True})
print(result["result"]["text"])
call("shutdown")
proc.wait()
```

Requests from mare (callbacks) carry an `id` and a `method`; your client must answer each one. Notifications have a `method` and no `id`. The loop above handles both while it waits for its own response.

## Handshake

`initialize` must be the first request and runs at most once per connection. Any other request except `shutdown` fails with `-32600` until an `initialize` has succeeded on the connection. Use `connection.set_capabilities` to change capabilities later on the same connection.

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{
  "protocol_version":"3.0",
  "client":{"name":"my-host","version":"1.0"},
  "capabilities":{"callbacks":true,"ui":true,"approvals":true,"elicitation":false},
  "callback_timeout_ms":30000,
  "approval_timeout_ms":120000}}
```

| Param | Meaning |
|---|---|
| `protocol_version` | Required `major.minor`. Missing, null, non-string, malformed, or different major fails with `invalid_arguments` / `unsupported_version` (and lets you retry `initialize`). |
| `client` | `{name, version?}`, informational. |
| `capabilities` | The callbacks you answer: `callbacks` (`callback.call` for tools, hooks, services, providers, web and renderers), `ui`, `approvals`, `elicitation`. All default to `false`. mare never sends a callback you did not declare. |
| `callback_timeout_ms` | Deadline for ordinary callbacks (ms). Default 30000, clamped to `1..=3600000`. |
| `approval_timeout_ms` | Deadline for human approvals. Without it an approval waits with no deadline. |

The result has `protocol_version`, `server` (`{name, version}`), `capabilities`, and (when the process opened a session at startup) `session_id`, `session_epoch`, and `session`:

| Field | Meaning |
|---|---|
| `methods` | Host-to-mare methods this connection may call. |
| `callbacks` | The subset of your declared capabilities that is active. `ui`, `approvals` and `elicitation` are `false` on a peer connection. |
| `session_id` | Optional startup session id opened by the process. Pass it as `session_id` on session-scoped calls. |

Minor versions add optional fields, methods and events. Removing or renaming something bumps the major version. There is no `2.x` compatibility layer in `3.0` (see [Migrating from 2.x to 3.0](#migrating-from-2x-to-30)).

## Host to mare methods

| Group | Methods |
|---|---|
| Sessions | `session.create`, `session.load` `{session_id}`, `session.get` `{session_id}`, `session.fork` `{session_id, before_item_id?}`, `session.list`, `session.list_items` `{session_id}`, `session.add_record`, `session.list_records`, `session.archive`, `session.unarchive`, `session.delete`, `session.rewind`, `session.search`, `session.snapshot`, `session.close` |
| Prompting | `agent.prompt` `{session_id, input}`, `agent.wait` `{session_id, turn_id?}`, `agent.steer` `{session_id, input}`, `agent.cancel` `{session_id}`, `agent.continue` `{session_id}`, `agent.get` `{session_id}`, `agent.list_messages` `{session_id}`, `agent.list_queue` / `agent.update_queued` / `agent.delete_queued`, `compact.run` `{session_id, instructions?}` |
| State | `state.get`, `state.snapshot`, `state.compare_exchange`, `status.get`, `models.list`, `flags.list`, `flags.get`, `workspace.get` `{cwd}`, `workspace.set_trust` `{cwd, trusted, save?}`, `commands.run` `{line}` |
| Options | `options.get` `{keys?, describe?}`, `options.set` `{values}`, `config.describe` `{keys?}` |
| Extension | `events.list`, `events.subscribe` `{session_id?, session_epoch?, last_seq?, include?, exclude?}`, `baseline.read`, `tools.register` `{tools, scope?, session_id?}`, `hooks.subscribe` `{event, callbacks: ["handle"], ...}`, `providers.register` |
| Services | `services.list`, `services.register`, `registrations.release` `{registration_id}`; every remote contract method directly as `service.method` (`theme.*`, `llm.*`, `usage.get`, `web.*`, `ui.*`; see `mare rpc schema`) |
| Output recovery | `spill.list_backends`, `spill.save`, `spill.read`, `spill.delete` |
| Lifecycle | `initialize`, `shutdown` |
| Peer | `peer.info`, `peer.message` (see [Peer sockets](#peer-sockets)) |

### Prompting

`prompt` takes `{session_id?, text, attachments?, content?, wait?, requestId?, outputSchema?}` and returns `{started, queued, turnId?, result?}`.

- Without `wait`, the response arrives at once and you follow progress through `event` notifications. With `wait: true`, it arrives after the turn and `result` holds `{text, messages, usage, structured?, error?}`.
- If the agent is busy, the prompt is queued as a follow-up: `queued: true` and no `turnId`.
- `attachments` items are `{kind?, path?, data?, mime?, url?, name?}` with `kind` one of `file`, `image`, `video`, `audio`. Video or audio input fails with `unsupported`.
- `requestId` makes the call idempotent per session. Repeating it with the same content returns the first `turnId` with `duplicate: true` and starts no turn. The same id with different content fails with `request_id_conflict`. An empty id, or one longer than 1024 UTF-8 bytes, is rejected with `-32602` before anything runs.

`steer` injects text into the running turn. `follow_up` queues it for after the turn. `abort` interrupts the turn and cancels any pending `callback.call`.

### Options

`options.get` redacts sensitive values (credentials, provider keys and headers), the same as `/config`. With `describe: true` it returns, for each key, `{effective, default?, source?, description?, type?, deprecated?, sensitive, redacted}`. `options.set {values: {model: "...", effort: "..."}}` is the RPC form of setting `mare.o.<name>`. See [Options](../configure/options.md).

### Host tools

```json
{"jsonrpc":"2.0","id":2,"method":"tools.register","params":{"tools":[
  {"name":"lookup","description":"Look up a ticket","readonly":true,
   "parameters":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}}]}}
```

Registered tools sit beside the built-ins and return `{ids}`. You need `capabilities.callbacks: true`; mare invokes registered tools through `callback.call` with `callback: "execute"` and `arguments: {name, call_id, arguments, idempotency_key?, cwd?}`, expecting `{content, is_error?, terminate?}`. While in flight, stream partial progress with `callback.update {id, partial}` using the `callback.call` JSON-RPC request `id`. Release a registration with `registrations.release {registration_id}` (which returns `{}`); registrations a connection holds are also removed when it disconnects.

### Hooks

`hooks.subscribe {event, prepend?, timeout_ms?, scope?, session_id?, callbacks: ["handle"]}` requires `capabilities.callbacks: true` and returns `{registration_id}` (release via `registrations.release`). `prepend: true` puts the listener before earlier listeners. `agent/queue` and `status/changed` use `emit`; `request/prepare` uses `serial`; `request/build`, `tool/result`, and `tool/rewrite` use `waterfall`. Decision points such as `request/ready`, `tool/before`, `tool/approval`, and `net/approval` use `policy`. All modes invoke the `handle` callback via `callback.call` with `arguments: {event, mode, args}`.

## Callbacks from mare

mare sends these as requests. Answer each with a result or an error.

| Callback | Params | Result |
|---|---|---|
| `callback.call` | `{registration_id, callback, session_id?, turn_id?, call_id?, caller_id?, arguments}` | Declared return value for the registration: for tools `{content, is_error?, terminate?}` (when every result of a batch sets `terminate: true`, the run stops unless `agent/turn-stopping` continues); for hooks `null`, `{"next":true}`, or `{"value":...}`; for registered services/providers/web/renderers their declared JSON result |
| `approval.request` | `{kind: "tool"\|"network", approval_id?, call_id?, tool?, arguments, command?, diff?, host?, cwd, reason?, side_effect?, unconfined, proposed_amendment?, requested_permissions?, scope?}` | `{decision, permissions?, scope?, amendment?, reason?}` |
| `mcp.elicitation` | `{server, request_id?, mode?, message, requested_schema?, url?, elicitation_id?, _meta?}` | `{action, content?}` |
| `ui.select` | `{title, body?, items: [{label, detail?}], selected?}` | `{index}` (`null` = cancelled) |
| `ui.input` | `{title, placeholder?, secret?}` | `{text}` (`null` = cancelled) |
| `ui.confirm` | `{prompt, default?}` | `{confirmed}` |
| `ui.editor` | `{title, prefill}` | `{text}` (`null` = cancelled) |
| `ui.questions` | `{questions}` | `{answers}` |

For a long-running `callback.call` (such as a host tool or registered provider stream), send client-to-mare `callback.update` notifications `{id, partial}`, where `id` is the pending `callback.call` request `id` and `partial` is a JSON value (for tools an object such as `{"output": "..."}`).

### Approvals

`approval.request` is sent only to the primary connection that declared `capabilities.approvals`. The `decision` values are:

| Decision | Effect |
|---|---|
| `allow` | Run it once. |
| `allow_session` | Run it; the permissions plugin remembers the grant for the session. |
| `allow_amend` | Run it and pass `amendment` to the permissions plugin to persist as a rule. |
| `deny` | Refuse. |
| `abort` | Refuse and end the current turn. |

No answer, an invalid answer, a timeout or a disconnect counts as `deny`. A decision value mare does not know is rejected and treated as `deny`. Network access needs an explicit affirmative answer; listeners that abstain do not grant it.

### Hook answers

For `waterfall`, reply `{"next":true}` to continue unchanged, `{"next":true,"value":...}` to rewrite and pass to the next listener, or `{"value":...}` to short-circuit; `{}` is `invalid_result`. For `tool/rewrite`, `value` is the call object with its `arguments` field, for example `{"value":{"id":"call-1","name":"tool","arguments":{"key":"new"}}}`. For `policy`, put the decision in `value`, for example `{"value":{"decision":"allow"}}` (also `ask` or `deny`, with optional vote fields). An absent value abstains; an unknown decision or field, other invalid answers, timeouts, disconnects, or withdrawal of `capabilities.callbacks` deny. The first deny stops dispatch.

### Cancellation and timeouts

mare sends `$/cancelRequest {id}` when a callback is no longer active. Dismiss its UI and ignore any later answer. Ordinary callbacks time out after `callback_timeout_ms`. On a timeout or disconnect:

| Callback class | Result |
|---|---|
| Host tools | A tool error. |
| Policy hooks and `approval.request` | `deny`. |
| `serial` and `waterfall` hooks | The error propagates to the dispatch. |
| UI calls | Cancelled. |

## Notifications

| Notification | Params | Notes |
|---|---|---|
| `event` | `{type, data, session_id?, session_epoch?, seq, turn_id?}` | `turn_id` matches the `prompt` result. `seq` increments contiguously per `(session_id, session_epoch)`. |
| `snapshot` | `{session_id?, session_epoch, seq, baseline_id, retained, parts}` | Sent immediately after `events.subscribe` when `mode = "baseline"`, and immediately after `lagged` for an evicted cursor. |
| `lagged` | `{from_seq, to_seq}` | Evicted cursor gap before the host cuts and sends a fresh `snapshot`. |
| `dropped` | `{count}` | Count of unretained `lossy` or refused events omitted from the stream. |
| `status/changed` | `{state, message, session, cwd, model, pid, seq}` | `state` is `idle`, `working` or `blocked`. Sent to every connection regardless of `events.subscribe`, and also selectable via `events.subscribe`. Ignore a `seq` lower than the last one you saw. |
| `ui.notify` | `{text, ...}` | A message for the user. |
| `stream.failed` | `{error}` | The event stream is incomplete and the connection will close. |
| `$/cancelRequest` | `{id}` | A callback was cancelled. |
| `peer.message_status` | see below | Peer sockets only. |

By default `event` carries the same public events as `mare --json` (see [JSON event stream](json-stream.md)). The `public_events` option adds plugin event names for both. `events.subscribe {include: [...]}` opts into more JSON kernel events by name or `prefix*`. Process-local and provider-private events are never delivered.

### Resuming and baselines

When `events.subscribe` answers `mode = "baseline"` (or after `lagged` + a new `snapshot` at `seq = S`), apply `snapshot.retained` and reconcile state in this order:

1. **Buffer live events** (`seq >= S + 1`) arriving while baseline pages are fetched.
2. **Page each part** in `snapshot.parts` (`"entries"`, `"active_items"`) via `baseline.read { baseline_id, part, cursor? }` until `next_cursor` is omitted. If any call returns `{ status = "stale" }` (idle >= 60 s, epoch change, superseded, or completed), re-subscribe to obtain a fresh baseline.
3. **Apply buffered events** after reading the baseline, checking that any `item/delta.offset` (or block content offset) equals your local length; on mismatch, rebuild cleanly by calling `events.subscribe` without `last_seq`.

## Errors

Every error has `error.data.code`, a name from one vocabulary shared with Lua error values; `error.data.data` carries that code's additional data. The number only groups them: the five standard JSON-RPC numbers, `-32800` for cancellation and `-32000` for everything else. A service's own codes are `<service>.<name>`, declared by its contract and listed by `services.list`; an undeclared or unencodable error is `internal` with a bounded message. The full list is in the [RPC reference](../reference/rpc.md#error-codes).

| `data.code` | Number | Meaning |
|---|---|---|
| `parse_error` | `-32700` | Parse error. |
| `invalid_request` | `-32600` | Invalid request: also a call before `initialize`, a duplicate in-flight id, or a line over the size limit. |
| `method_not_found` | `-32601` | Unknown method, or a method not allowed on a peer socket. |
| `invalid_arguments` | `-32602` | Invalid params. |
| `internal` | `-32603` | Internal error; the message is bounded and carries no raw error value. |
| `cancelled` | `-32800` | Cancelled (`$/cancelRequest`, owner release, shutdown). |
| `overloaded` | `-32000` | More than 256 requests in flight. |
| `busy` | `-32000` | A per-connection limit or the peer inbound queue is full. |
| `unsupported_version` | `-32000` | Unsupported protocol version. |
| `request_id_conflict` | `-32000` | A `prompt` `request_id` was reused with different content. |
| `unsupported` | `-32000` | Unsupported capability or media input; `data.data.capability` names it. |
| `timed_out`, `disconnected`, `denied` | `-32000` | Service call timeout, callback disconnect, refusal for this connection. A remote implementation's error without a structured code is `internal`. |

## Limits

- A request line may be 64 MiB. A longer line is skipped and answered with `-32600`.
- Per connection, at most 4096 selected events and 64 MiB of serialized event records are admitted, and the output queue holds at most 4096 lines and 64 MiB. A record or line over its budget fails that connection.
- Selected events are fixed when admitted. A change to `events.subscribe` applies to later events.
- A response is queued after events that were already admitted.
- If an event cannot be encoded or delivered, mare sends `stream.failed` while output is still writable. If it is not, EOF or a truncated line is the signal.
- A failed or closed stdout cancels the active turn. A failed peer does not cancel the shared session.

## Peer sockets

Outbound peer clients are constructed in Lua through `mare.peers` (owned by the `peers` plugin contract; idle waiting uses `status/changed`). Each message identifies the session current at send time in `from.session_id`.

An interactive session also listens on `<state>/peers/<pid>.sock`, and `--rpc` or headless runs do too when started with `--peer`. Other programs of the same user can talk to it. The socket speaks a least-privilege subset of this protocol:

- The socket is mode 0600 in a 0700 directory. mare checks the connecting process's user id and disconnects other users. On Windows the transport is a named pipe owned by the current user, with a random name written to the endpoint file at the socket path.
- A peer may call `initialize`, `peer.info`, `status.get`, `peer.message`, `events.subscribe` (explicitly `status/changed` only), and `shutdown` (which ends only that connection). Everything else fails with `-32601` (or `denied` for broader `events.subscribe` filters).
- To allow more, list method names or `prefix*` entries, and `"events"` for the event stream, in the `peer` option:

```lua
mare.setup {
  peer = { name = "main", allow = { "prompt", "tools.register", "events" } },
}
```

A peer granted `options.set` may change `model` and `effort` only with the `llm.set_model` / `llm.set_effort` grants, and any other option only if its definition declares it grantable to peers (`peer = true`; today `reduce_motion`). Everything else is owner-only.

`peer = false` turns the socket off. A peer never takes over the UI or approvals. Request lines on the peer socket are limited to 1 MiB, and at most 32 inbound messages wait for the user at once.

| Method | Params | Result |
|---|---|---|
| `peer.info` | `{}` | `{name, pid, cwd, version, allowed}` |
| `status.get` | `{}` | The unified status, the same shape as `status/changed`. |
| `peer.message` | `{from: {name?, pid?, cwd?, session_id?}, text, queue_only?, policy?}` | `{id, status}` |

What the sender says about itself in `from` and `policy` is shown to the receiving user and never grants anything. An empty `text` fails with `-32602`. A message is held until the receiving user accepts or rejects it, and the answer arrives as a `peer.message_status {id, status}` notification with `delivered` or `rejected`. A delivered message reaches the agent as a follow-up inside a data boundary that marks it as coming from another session.

### Send a message from the shell

```sh
mare peer send --to main "tests are green on the integration branch"
printf 'see the diff in /tmp/x.patch' | mare peer send --to main
```

`--to` takes a socket path or a registered session name. Without it, mare uses `$MARE_PEER_SOCKET`, which tools and hooks started by a mare session inherit. The command prints the resulting status (`held`, `delivered` or `handled`) and exits 0 when the receiver accepted the message. Text comes from the arguments, or from stdin when there are none.

## Migrating from 2.x to 3.0

Protocol `3.0` is a clean break with no `2.x` compatibility shims:

| Area | Removed in 3.0 | Replacement in 3.0 |
|---|---|---|
| Handshake | `"protocolVersion": "2.x"`, `capabilities.{tools, hooks, services}` | `"protocol_version": "3.0"`, `capabilities.callbacks: true` (covers all registered callbacks), `connection.set_capabilities`. `initialize` returns startup session info in `session` + `session_epoch`. |
| Reverse callbacks | `tool.call`, `hook.call`, `hook.notify`, `hooks.next`, `service.call`, `provider.stream`, `web.call`, `message.validate`, `message.render`, `entry.render`, `markdown.transform_call` | Uniform `callback.call {registration_id, callback, session_id?, turn_id?, call_id?, caller_id?, arguments}` |
| Streaming progress | `tool.update`, `provider.stream_delta` | Client notification `callback.update {id, partial}` keyed by the active `callback.call` `id` |
| Registration release | `tools.unregister`, `hooks.unregister`, `services.unregister`, `events.unsubscribe`, `fs.unwatch`, etc., `{removed}` result | Uniform `registrations.release {registration_id}` returning `{}` (`EmptyResult`) |
| Service invocation | `services.call {service, method, arguments}` | Call every remote contract method directly as `service.method` |
| Sessions & addressing | `session.new`, `session.resume`, `session.entries`, `session.messages`, `session.record`, `session.records`, `generation` | `session.create`, `session.load`, `session.list_items`, `agent.list_messages`, `session.add_record`, `session.list_records`; pass `session_id` explicitly and use `session_epoch` + `seq` for stream replay/resync |
| Protocol events | `agent/start`, `agent/end`, `agent/turn-*`, `agent/message*`, `agent/tool-*`, `agent/stream`, `agent/error`, `llm/retry`, `session/entry`, `session/start`, `pkg/done` | `turn/started`, `turn/completed`, `step/*`, `item/{started,delta,completed}`, `queue/changed`, `subagent/*`, `session/started`, `pkg/completed`; Lua listeners take `(data, ev)` with `ev.next(...)` |
| Peers | `peer.client_*`, `peer.idle_*`, `peer.notify_when_idle` | `status/changed` under `events.subscribe` and `status.get` |

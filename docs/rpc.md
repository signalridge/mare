# mare RPC (protocol 1.3)

`mare --rpc` is mare's only programming interface: any language that can spawn a process and
read/write lines gets what an SDK would offer — custom tools, hooks, UI callbacks (SPEC §5.8).

- **Transport**: JSON-RPC 2.0, one message per line on stdin/stdout. stdout carries protocol
  messages only (logs go to the log file). No ports, no auth: only the parent process talks to it.
- **Schema**: `mare rpc schema` prints the JSON Schema of every type (generated from
  `crates/mare-protocol`, snapshot-tested). Field names are camelCase.
- **Versioning**: `major.minor`. New optional fields, methods and events bump the minor;
  removals or renames bump the major. `initialize` rejects a different major.
- **Example client**: [`crates/mare-cli/tests/rpc_client.py`](../crates/mare-cli/tests/rpc_client.py)
  (stdlib only; also the integration test).

## Peer socket (SPEC §5.11)

Interactive sessions (and `--rpc`/headless runs started with `--peer`) also serve this exact
protocol on `<state>/peers/<pid>.sock` (default state dir `~/.local/state/mare`; mode 0600, so only
the current user can connect). Any number of clients may connect at once; each connection has its
own ctx, and the tools and hooks it registered are removed when it disconnects. A socket client is
a secondary frontend: it never takes over the session's UI (`callbacks.ui` is reported `false`)
and `shutdown` only ends that connection.

Each such session registers `<state>/peers/<pid>.json`:
`{name, pid, cwd, socket, mode, started, status}` where `status` is the unified state of §5.10
(rewritten as it changes, at most every 200 ms). The entry and socket are removed on exit; stale
entries of dead processes are pruned whenever the registry is listed. `mare.setup { peer = false }`
opts out; `peer = { name = "…" }` names the session. Lua: `mare.peers.list()` / `mare.peers.self()`.

## Handshake

```json
→ {"jsonrpc":"2.0","id":1,"method":"initialize","params":{
     "protocolVersion":"1.3","client":{"name":"my-host"},
     "capabilities":{"tools":true,"hooks":true,"ui":true,"approvals":true},"callbackTimeoutMs":30000}}
← {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"1.3",
     "server":{"name":"mare","version":"…"},"capabilities":{"methods":[…],"callbacks":{…}}}}
```

Capabilities declare which callbacks the host answers. Undeclared callbacks are never sent.

## Host → mare

| method | params | notes |
|---|---|---|
| `session.new` / `session.resume` / `session.fork` / `session.list` | `{}` / `{session}` / `{beforeEntry?}` / `{all?}` | session management |
| `prompt` | `{text, attachments?: [{path? \| data?, mime?}], wait?}` | returns `{started, queued, turnId?, result?}`; `wait: true` answers after the turn; while busy the prompt is queued as a follow-up (`queued: true`, no `turnId`) |
| `session.messages` | `{}` | `{messages}`: the model-visible conversation |
| `session.entries` | `{}` | `{entries, leaf?}`: every session entry (tree: `id` / `parent`) |
| `models.list` | `{}` | `{models: [{ref, …}], current?}` |
| `steer` / `follow_up` | `{text}` | inject into the running turn / queue for after it |
| `abort` | `{}` | interrupt; a pending `tool.call` is cancelled |
| `options.get` / `options.set` | `{keys?}` / `{values: {model: "…", effort: "…"}}` | same as `mare.o.<name>` |
| `command.run` | `{text: "/compact"}` | slash commands |
| `state.get` | `{}` | session, model, usage, busy, jobs |
| `compact` | `{instructions?}` | |
| `events.subscribe` | `{include?, exclude?}` | filter the `event` notifications by type |
| `tools.register` | `{tools: [{name, description, parameters, readonly?, snippet?}]}` | host tools, equal to built-ins |
| `hooks.subscribe` | `{hooks: [{event, mode: "emit"\|"bail"\|"waterfall"\|"policy", priority?}]}` | kernel events; `tool/before` and `tool/approval` are always `policy` (fail-closed) |
| `shutdown` | `{}` | clean exit |

## mare → host

- `event` notification `{type, data, sessionId?, turnId?, seq}`: `turnId` matches the `prompt`
  result of the run the event belongs to; `seq` strictly increases per connection. By default only the public events of `mare --json`
  (`mare_protocol::headless::PUBLIC_EVENTS`: turn start/end, text deltas, reasoning summaries, tool
  start/update/end, jobs, usage, errors); `events.subscribe { include = [...] }` can also opt into
  internal kernel events by name or `prefix*`.
- `ui.notify` notification `{text, …}`.
- `status/changed` notification: the unified agent state (SPEC §5.10) `{state: "idle"|"working"|"blocked",
  message, session: {id, path, resume}, cwd, model, pid, seq}`; sent to every connection regardless of
  `events.subscribe`. `seq` is strictly increasing — ignore updates older than the last one seen.
- Requests (callbacks), answered by the host:

| callback | params | result |
|---|---|---|
| `tool.call` | `{name, callId, arguments}` | `{content, isError?}` |
| `approval.request` | `{kind: "tool"\|"network", callId?, tool?, arguments, command?, diff?, host?, cwd, reason?, sideEffect?, unconfined, proposedAmendment?}` | `{decision: "allow"\|"allow_session"\|"allow_amend"\|"deny"\|"abort", amendment?, reason?}` — sent when the host declared `capabilities.approvals` (primary connection only) |
| `hook.call` | `{event, mode, args}` | `{value?}`: absent/null = don't intervene; bail: first non-null wins (e.g. `tool/before` → `{"block": "reason"}`); waterfall: replaces the value; policy: `{"decision": "allow"\|"allow_session"\|"allow_amend"\|"ask"\|"deny"\|"abort", "reason", "amendment"?}` — a timeout, disconnect or invalid answer counts as deny |
| `ui.select` | `{title, items: [{label, detail?}], selected?}` | `{index}` (null = cancelled) |
| `ui.input` | `{title, placeholder?, secret?}` | `{text}` (null = cancelled) |
| `ui.confirm` | `{prompt, default?}` | `{confirmed}` |

**Approvals.** When a tool call needs approval (a `tool/before` vote of `ask`) or a sandboxed
command wants a host outside the network allow list, mare sends `approval.request`. Decisions
(Codex `ReviewDecision`): `allow` runs it once; `allow_session` and `allow_amend` (with an
`amendment`, a rule for the permissions plugin to persist) run it and are reported as
`tool/approval-result` / `net/approval-result` events for the permissions plugin to cache —
core keeps only the per-session network host cache; `deny` refuses; `abort` refuses and ends the
current turn. No answer, an invalid answer or a disconnect counts as `deny`. A denied call is
never re-run automatically.

Each request runs in its own task, so a long `prompt` never blocks callbacks. Callbacks time out
after `callbackTimeoutMs` (default 30 s): tools then return an error, hooks count as "no
intervention", UI calls as cancelled. Tools and hooks registered by a connection are removed when
it disconnects.

## Errors

Standard JSON-RPC codes (`-32700` parse, `-32600` invalid request, `-32601` unknown method,
`-32602` invalid params, `-32603` internal) plus `-32001` busy.

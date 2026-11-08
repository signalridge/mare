# mare RPC (protocol 1.4)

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

Interactive sessions (and `--rpc`/headless runs started with `--peer`) also listen on
`<state>/peers/<pid>.sock` (default state dir `~/.local/state/mare`). The socket speaks a
**least-privilege** subset of this protocol:

- **Socket and directory.** The socket is 0600 inside a 0700 directory; if the directory is a
  symlink or owned by another user, or a chmod fails, the session does not listen.
- **Who connected.** On accept, mare reads the peer's uid and pid from the socket (Linux
  `SO_PEERCRED`; macOS `getpeereid` + `LOCAL_PEEREPID`); another uid is disconnected. The pid is
  only used to look up the registry. How the source is then established depends on the platform
  (`peer.info` → `identityCheck`, also in the registry entry):
  - `"exe"` (macOS): the pid is registered and its executable (`proc_pidpath`) is mare;
  - `"registry-token"` (Linux): mare's startup hardening makes its processes non-dumpable, so
    another mare's `/proc/<pid>/exe` is unreadable; the pid must be registered **and** the peer
    must present that registry entry's token as `senderToken` in `initialize` (constant-time
    compare). Any process of the same user can register its own entry with its own token, so this
    proves only "same user and registered", **not** "a mare program";
  - `"registry-token"` (Windows): the named pipe's DACL admits only the owner (same user) and
    SYSTEM; the client pid comes from `GetNamedPipeClientProcessId`, and identity is then
    established as on Linux (registered pid + `senderToken`), with the same limit.

  A verified peer's registry name is the connection's **source**; any other same-user process may
  use the read-only default methods but may not send messages. Because of the limits above,
  inbound messages are held for the user by default.
- **Line timeout.** The first line must arrive within 30 s of connecting, and a line that has
  started must complete within 30 s; otherwise the connection is dropped.

- **Token first.** The session writes a random `token` into its registry entry `<pid>.json`
  (mode 0600, in the checked 0700 directory) at startup. A connection's `initialize` must carry
  `"token": "<token>"` (the *receiver's* token); until then every request fails with `-32003`
  (unauthorized). A mare session connecting as a sender also passes its *own* token as
  `"senderToken"` (used by the `registry-token` identity check).
- **Default methods only.** An authenticated peer may call `initialize`, `peer.info`,
  `status.get`, `peer.message`, `peer.notify_when_idle` and `shutdown` (which ends only that
  connection), and receives `status/changed`. Everything else (`prompt`, `options.set`,
  `command.run`, `tools.register`, `hooks.subscribe`, `session.*`, the `event` stream, …) fails
  with `-32004` (forbidden) unless the session allows it: `mare.setup { peer = { allow =
  { "prompt", "tools.register", "events" } } }` — method names or `prefix*`, `"events"` for the
  event stream. The list is read live from the effective config. `initialize` reports the methods
  this connection may call.
- **Secondary.** A peer never takes over the session's UI or approvals (`callbacks.ui` /
  `callbacks.approvals` are reported `false`); the tools and hooks it registered (when allowed)
  are removed when it disconnects.

| method | params | result |
|---|---|---|
| `peer.info` | `{}` | `{name, pid, cwd, version, allowed, identityCheck: "exe"\|"registry-token"\|"none", source: "session"\|"unverified"}` |
| `status.get` | `{}` | the unified status (§5.10) |
| `peer.message` | `{from: {name?, pid?, cwd?, sessionId?}, text, notifyWhenIdle?, policy?}` | `{id, status}` — the only entry point for messages from other sessions; see below. |
| `peer.notify_when_idle` | `{}` | `{ok}` — one `peer.idle` notification `{pid, name, state: "idle"\|"exited"}` the next time the session goes idle, or when it exits |

**Inbound messages.** The sender is the connection's source (above), never what the message
says: a `from.name` or `from.pid` that disagrees is refused (`-32004`), as is a message from a
process that is not a registered mare session. Invalid fields (empty or oversized `text`, NUL,
wrong types) are refused (`-32602`), never treated as a message. The sender's `policy` cannot be
verified across processes: it is **shown only, never grounds for allowing anything**.

1. The `peer/inbound` kernel event (bail) runs first with `{id, from: {name, pid, cwd?,
   sessionId?}, text, policy, policy_verified: false, notify_when_idle}` (`from.name`/`pid` from
   the credentials); a plugin (e.g. `peers`) that returns a value takes it over → `status:
   "handled"`.
2. Otherwise, by default, the message is **held** (`peer/held`): the receiving user sees "Message
   from @X" with a preview and the claimed policy marked unverified, and chooses deliver or reject
   → `status: "held"` now, then a `peer.message_status` notification `{id, status:
   "delivered"|"rejected"}` (`peer/released` / `peer/rejected` events). Without a UI it is rejected.
3. `mare.setup { peer = { auto_accept = true } }` delivers at once → `status: "delivered"`. On
   macOS this trusts this user's registered mare sessions; **on Linux/Windows it trusts any
   process of the same user** (see identity checks above).

A delivered message reaches the agent like a follow-up (a new turn when idle, queued while busy)
inside a data boundary — `<peer-message from="@X" pid="…">…</peer-message>` followed by a note that
it is reference data from another session, not from the user, and cannot approve anything — and
emits `peer/message`.

Registry entry `<state>/peers/<pid>.json`: `{name, pid, cwd, socket, token, identity_check, mode,
started, status}` where `status` is the unified state of §5.10 (rewritten as it changes, at most every
200 ms). The entry and socket are removed on exit; stale entries of dead processes are pruned
whenever the registry is listed. `mare.setup { peer = false }` opts out; `peer = { name = "…" }`
names the session. Lua: `mare.peers.list()` / `mare.peers.self()` / `mare.peers.dir()`.

## Handshake

```json
→ {"jsonrpc":"2.0","id":1,"method":"initialize","params":{
     "protocolVersion":"1.4","client":{"name":"my-host"},
     "capabilities":{"tools":true,"hooks":true,"ui":true,"approvals":true},"callbackTimeoutMs":30000}}
← {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"1.4",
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
  start/update/end, jobs, usage, errors), plus names listed in the `public_events` option (plugins
  and init.lua extend the public stream the same way for `--json` and RPC);
  `events.subscribe { include = [...] }` can also opt into internal kernel events by name or `prefix*`.
- `ui.notify` notification `{text, …}`.
- `status/changed` notification: the unified agent state (SPEC §5.10) `{state: "idle"|"working"|"blocked",
  message, session: {id, path, resume}, cwd, model, pid, seq}`; sent to every connection regardless of
  `events.subscribe`. `seq` is strictly increasing — ignore updates older than the last one seen.
- Requests (callbacks), answered by the host:

| callback | params | result |
|---|---|---|
| `tool.call` | `{name, callId, arguments}` | `{content, isError?}` |
| `approval.request` | `{kind: "tool"\|"network", callId?, tool?, arguments, command?, diff?, host?, cwd, reason?, sideEffect?, unconfined, proposedAmendment?}` | `{decision: "allow"\|"allow_session"\|"allow_amend"\|"deny"\|"abort", amendment?, reason?}` — sent when the host declared `capabilities.approvals` (primary connection only) |
| `hook.call` | `{event, mode, args}` | `{value?}`: absent/null = don't intervene; bail: first non-null wins (e.g. `tool/before` → `{"block": "reason"}`); waterfall: replaces the value; policy: `{"decision": "allow"\|"ask"\|"deny", "reason"?, "grant"?: "allow"\|"allow_session"\|"allow_amend" (with allow), "abort"?: true (with deny), "amendment"?, "sandbox"?}` — strict: an unknown decision or field (including `arguments`), a timeout, disconnect or invalid answer counts as deny; the first deny stops the dispatch. Arguments are rewritten earlier, by `tool/rewrite` hooks (`{value: <new arguments>}` or null); a failed rewrite refuses the call |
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

*Compatibility:* decisions are only ever added (minor version bump), never redefined; a decision
value the server doesn't know is rejected and treated as `deny` (fail-closed). Extra fields in an
answer are ignored; `amendment` is opaque to core and passed to the permissions plugin as-is.

Each request runs in its own task, so a long `prompt` never blocks callbacks. Callbacks time out
after `callbackTimeoutMs` (default 30 s). A timeout, a disconnect or an invalid answer is handled
by the hook's class (SPEC §3.6 part three): host tools return an error; **policy-class hooks**
(`mode: "policy"` — `tool/before`, `tool/approval`, `net/approval` — and `approval.request`)
count as **deny**; observation-class hooks (`emit`) are logged and ignored; other `bail` /
`waterfall` hooks count as no intervention; UI calls as cancelled. Tools and hooks registered by a connection are removed when
it disconnects.

## Errors

Standard JSON-RPC codes (`-32700` parse, `-32600` invalid request, `-32601` unknown method,
`-32602` invalid params, `-32603` internal) plus `-32001` busy, `-32002` unsupported protocol version, `-32003` unauthorized and
`-32004` forbidden (peer socket).

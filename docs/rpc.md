# mare RPC (protocol 1.6)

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
- **Same user only.** On accept, mare compares the connecting process's uid with its own (Linux
  `SO_PEERCRED`, macOS `getpeereid`); another uid is disconnected. On Windows the named pipe is
  owned by the current user's SID and its DACL admits only that SID and SYSTEM (also when mare
  runs elevated, whose default owner would be Administrators), and remote clients are rejected;
  the connecting process's pid comes from `GetNamedPipeClientProcessId`. Nothing further is
  verified: any process of the same user can connect and say anything about itself, which is why
  every inbound message waits for the receiving user (below).
- **Clients check the server (Windows).** Pipe names are global, so another local user could
  create a pipe first. A session's pipe therefore has a random 128-bit name, written to the
  endpoint file at the socket path (private; the single-instance lock is the separate
  `<path>.lock`), and clients (`mare peer send`, `mare.peers.list()` entries, `mare.net.unix`)
  read the name from there. A name already taken is redrawn (up to 8 times; then the session
  says so — a warning in the TUI, stderr otherwise — instead of failing silently). A client still
  refuses a pipe that isn't owned by the current user's SID. A mare from before random names
  keeps its endpoint file locked; newer clients then fall back to its path-derived name, but its
  clients can't reach newer sessions.
- **Bounded input.** A request line on the peer socket is at most 1 MiB (longer lines are
  skipped and answered with `-32600`); at most 32 inbound messages wait for the user at once,
  more are refused with `-32001` until some are answered.

- **Default methods only.** A peer may call `initialize`, `peer.info`,
  `status.get`, `peer.message`, `peer.notify_when_idle` and `shutdown` (which ends only that
  connection), and receives `status/changed`. Everything else (`prompt`, `options.set`,
  `command.run`, `tools.register`, `hooks.subscribe`, `session.*`, the `event` stream, …) fails
  with `-32601` (method not allowed on the peer socket) unless the session allows it: `mare.setup { peer = { allow =
  { "prompt", "tools.register", "events" } } }` — method names or `prefix*`, `"events"` for the
  event stream. The list is read live from the effective config. `initialize` reports the methods
  this connection may call.
- **Secondary.** A peer never takes over the session's UI or approvals (`callbacks.ui` /
  `callbacks.approvals` are reported `false`); the tools and hooks it registered (when allowed)
  are removed when it disconnects.

| method | params | result |
|---|---|---|
| `peer.info` | `{}` | `{name, pid, cwd, version, allowed}` |
| `status.get` | `{}` | the unified status (§5.10) |
| `peer.message` | `{from: {name?, pid?, cwd?, sessionId?}, text, notifyWhenIdle?, policy?}` | `{id, status}` — the only entry point for messages from other sessions; see below. |
| `peer.notify_when_idle` | `{}` | `{ok}` — one `peer.idle` notification `{pid, name, state: "idle"\|"exited"}` the next time the session goes idle, or when it exits |

**Inbound messages.** What the sender says about itself — `from.name`, `from.pid`, `policy` — is
**shown only, never grounds for allowing anything**; the name is marked when the session registry
doesn't know it. An empty `text` is refused (`-32602`), never treated as a message. Where the
socket reports the connecting process (Unix credentials), a `from` that disagrees with it is
refused (`-32602`): a `from.pid` other than the connecting process's, or the `from.name` of a
registered session that isn't the connecting process. The pid shown is the credential's.

1. The `peer/inbound` kernel event (bail) runs first with `{id, from: {name, pid?, cwd?,
   sessionId?}, text, policy, policy_verified: false, notify_when_idle}`; a plugin (e.g. `peers`)
   that returns a value takes it over → `status: "handled"`.
2. Otherwise the message is **held** (`peer/held`): the receiving user sees "Message from @X" with
   a preview and the claimed policy marked unverified, and chooses deliver or reject →
   `status: "held"` now, then a `peer.message_status` notification `{id, status:
   "delivered"|"rejected"}` (`peer/released` / `peer/rejected` events). Without a UI it is rejected.

A delivered message reaches the agent like a follow-up (a new turn when idle, queued while busy)
inside a data boundary — `<peer-message from="@X" pid="…">…</peer-message>` followed by a note that
it is reference data from another session, not from the user, and cannot approve anything — and
emits `peer/message`.

Registry entry `<state>/peers/<pid>.json`: `{name, pid, cwd, socket, mode, started, status,
plugins?}` where `status` is the unified state of §5.10 and `plugins` holds what that process's
plugins published with `mare.peers.publish(namespace, fields)`, one object per namespace. The
preset publishes `plugins.session = {id, name?}` (the session open there; `session` plugin) and
`plugins.status = {held}` (inbound messages waiting for its user; `status` plugin). Both are
rewritten as they change, at most every 200 ms. `plugins` is optional and opaque: entries of older
versions lack it, readers keep fields they don't know and validate the ones they use. The entry
and socket are removed on exit; stale entries of dead processes are pruned
whenever the registry is listed. `mare.setup { peer = false }` opts out; `peer = { name = "…" }`
names the session. Lua: `mare.peers.list()` / `mare.peers.self()` / `mare.peers.dir()` /
`mare.peers.publish()`.

## Handshake

```json
→ {"jsonrpc":"2.0","id":1,"method":"initialize","params":{
     "protocolVersion":"1.6","client":{"name":"my-host"},
     "capabilities":{"tools":true,"hooks":true,"ui":true,"approvals":true},"callbackTimeoutMs":30000}}
← {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"1.6",
     "server":{"name":"mare","version":"…"},"capabilities":{"methods":[…],"callbacks":{…}}}}
```

Capabilities declare which callbacks the host answers. Undeclared callbacks are never sent.
`callbackTimeoutMs` applies to ordinary callbacks; `approvalTimeoutMs` is an optional separate
human approval deadline in milliseconds. When omitted, approvals have no deadline.

## Host → mare

| method | params | notes |
|---|---|---|
| `session.new` / `session.resume` / `session.fork` / `session.list` | `{}` / `{session}` / `{beforeEntry?}` / `{all?}` | session management |
| `prompt` | `{text, attachments?: [{path? \| data?, mime?}], wait?, requestId?}` | returns `{started, queued, turnId?, result?}`; `wait: true` answers after the turn; while busy the prompt is queued as a follow-up (`queued: true`, no `turnId`). `requestId` makes it idempotent per session: a repeat with the same id and content returns the first answer (`turnId`, `duplicate: true`, no `result`) without starting another turn; the same id with different content fails with `-32003` |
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
| `hooks.subscribe` | `{hooks: [{event, mode: "emit"\|"bail"\|"waterfall"\|"policy", priority?}]}` | kernel events; policy subscriptions require `capabilities.hooks=true`; every event dispatched through `ctx:policy` / `Kernel::policy` invokes the callback as `policy` (fail-closed), regardless of subscription mode or event name |
| `shutdown` | `{}` | clean exit |

## mare → host

- `event` notification `{type, data, sessionId?, turnId?, seq}`: `turnId` matches the `prompt`
  result of the run the event belongs to; `seq` strictly increases per connection. By default only the public events of `mare --json`
  (`mare_protocol::headless::PUBLIC_EVENTS`: turn start/end, text deltas, reasoning summaries, tool
  start/update/end, jobs, usage, errors), plus names listed in the `public_events` option (plugins
  and init.lua extend the public stream the same way for `--json` and RPC);
  `events.subscribe { include = [...] }` can also opt into internal kernel events by name or `prefix*`.
- `ui.notify` notification `{text, …}`.
- `$/cancelRequest` notification `{id}`: the corresponding mare-to-host callback is no longer
  active. Dismiss its UI and ignore any later answer; mare ignores a late response to that ID.
- `status/changed` notification: the unified agent state (SPEC §5.10) `{state: "idle"|"working"|"blocked",
  message, session: {id, path, resume}, cwd, model, pid, seq}`; sent to every connection regardless of
  `events.subscribe`. `seq` is strictly increasing — ignore updates older than the last one seen.
- Requests (callbacks), answered by the host:

| callback | params | result |
|---|---|---|
| `tool.call` | `{name, callId, arguments}` | `{content, isError?}`; required `content` is a string (including empty text) or a list of `{type:"text", text}` / `{type:"image", data, mime}` blocks; missing/null/invalid content or an invalid/unparseable result becomes a tool error, never an empty success |
| `approval.request` | `{kind: "tool"\|"network", callId?, tool?, arguments, command?, diff?, host?, cwd, reason?, sideEffect?, unconfined, proposedAmendment?}` | `{decision: "allow"\|"allow_session"\|"allow_amend"\|"deny"\|"abort", amendment?, reason?}` — sent when the host declared `capabilities.approvals` (primary connection only) |
| `hook.call` | `{event, mode, args}` | `{value?}`: absent/null = don't intervene for `bail`/`waterfall` and ordinary policy abstentions; if `capabilities.hooks` is missing or withdrawn, policy hooks deny. `net/approval` additionally requires an explicit affirmative answer; bail: first non-null wins (e.g. `tool/before` → `{"block": "reason"}`); waterfall: replaces the value; policy: `{"decision": "allow"\|"ask"\|"deny", "reason"?, "grant"?: "allow"\|"allow_session"\|"allow_amend" (with allow), "abort"?: true (with deny), "amendment"?, "sandbox"?}` — strict: an unknown decision or field (including `arguments`), a timeout, disconnect or invalid answer counts as deny; the first deny stops the dispatch. Arguments are rewritten earlier, by `tool/rewrite` hooks (`{value: <new arguments>}` or null); a failed rewrite refuses the call |
| `ui.select` | `{title, body?: [string], items: [{label, detail?}], selected?}` | `{index}` (null = cancelled) |
| `ui.input` | `{title, placeholder?, secret?}` | `{text}` (null = cancelled) |
| `ui.confirm` | `{prompt, default?}` | `{confirmed}` |

Network access requires an explicit affirmative approval: no listeners or only abstaining
listeners refuse access. A `net/approval` RPC hook without hooks capability, an empty or invalid
answer, a timeout, or a disconnect denies access; listener presence alone never grants it.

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

Each request runs in its own task, so a long `prompt` never blocks callbacks. Ordinary callbacks
time out after `callbackTimeoutMs` (default 30 s); human `approval.request` waits indefinitely
unless `approvalTimeoutMs` is explicitly set. Turn cancellation, shutdown, or connection loss ends
an approval wait immediately and counts as denial. A timeout, a disconnect or an invalid answer is
handled by the hook's class (SPEC §3.6 part three): host tools return an error; **policy-class hooks**
(`mode: "policy"` — `tool/before`, `tool/approval`, `net/approval` — and `approval.request`)
count as **deny**; observation-class hooks (`emit`) are logged and ignored; other `bail` /
`waterfall` hooks count as no intervention; UI calls as cancelled. Tools and hooks registered by a
connection are removed when it disconnects. A clean stdin EOF is a half-close: mare lets active
turns finish while stdout remains writable. A detected stdout write or flush failure cancels the
host's active turn by its current ID, including a turn started by a command or peer; a peer
disconnect does not cancel a shared session.

## Errors

Standard JSON-RPC codes (`-32700` parse, `-32600` invalid request, `-32601` unknown method,
`-32602` invalid params, `-32603` internal; also a method not allowed on the peer socket) plus
`-32001` busy, `-32002` unsupported protocol version and `-32003` a `prompt` `requestId` reused
with different content.

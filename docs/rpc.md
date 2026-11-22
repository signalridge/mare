# mare RPC (protocol 3.0)

`mare --rpc` is mare's only programming interface: any language that can spawn a process and
read/write lines gets what an SDK would offer — custom tools, hooks, UI callbacks (SPEC §5.8).

- **Transport**: JSON-RPC 2.0, one message per line on stdin/stdout. stdout carries protocol
  messages only (logs go to the log file). No ports, no auth: only the parent process talks to it.
- **Schema**: `mare rpc schema` prints a catalog of JSON Schemas (generated from
  `crates/mare-protocol`, snapshot-tested), not a schema for one whole wire message. For example,
  `#/notifications/event` describes event notification parameters and `#/headless/line` describes
  a headless line. Resolve each entry's `$ref` against the complete catalog, including when an
  entry is extracted. Protocol field names use `snake_case` consistently across the wire.
- **Versioning**: `major.minor` (two non-negative integers separated by `.`). New optional fields,
  methods and events bump the minor; removals or renames bump the major. `initialize` requires
  `protocol_version` (exactly once per connection) and rejects missing, non-string, malformed, or
  different explicit major versions (`unsupported_version`); there is no `2.x` compatibility layer. Requests other than `initialize`
  and `shutdown` are rejected (`-32600`) until an `initialize` handshake succeeds on that
  connection (including after a rejected `initialize`). Subsequent capability updates use `connection.set_capabilities`.
- **RPC guides & references**: [English](en/integrate/rpc.md), [中文](zh/integrate/rpc.md), [日本語](ja/integrate/rpc.md).

Built-in events have discriminated Rust payload types and schemas; known names are checked before delivery even when selected as extensions. Public payloads must be losslessly JSON-encodable; an unencodable selected event fails that subscription. Unknown names and additional JSON fields remain open.

In headless JSON, `session`, `turn.failed`, `settled`, `lagged`, and `dropped` are reserved for frontend records. If a selected plugin event uses one of these names, the run reports a stream failure and exits nonzero; use another name for the extension.

`jobs/changed` carries the JSON job record; the full job, including its handle, is available only through the process-local `jobs/internal-changed` event. Public `model/changed` carries `ref`, `provider`, and `id`; the full model and executable parameter mappings are available only through process-local `llm/model-changed`. These process-only events are ordinary events (there is no separate local channel): their producers emit them as any event and listeners register with `ctx:on` (or `mare.on` in `init.lua`); they are on the process-only list (`mare_protocol::headless::PROCESS_ONLY`), so they never reach a frontend stream or an RPC hook. No process-local value reaches headless, RPC, or peer taps, including wildcard subscriptions. Other unencodable extension values fail the subscription.

When a tool call finishes, `item/completed` carries an `item` of type `tool_call` with the submitted model-visible result in model call order: `call` requires non-empty `id` and `name` (matching `item.call_id`); `message` requires `role` (`"tool_result"`), array `content`, and non-empty `tool_call_id` matching `item.call_id` (extension fields remain open). `result_status` is `success`, `error`, `denied`, `cancelled`, or `persist-failed`, while `execution_status` remains `unknown`. `denied` means execution was refused before the tool ran; `cancelled` means cancellation stopped or interrupted the call; `persist-failed` means the result message or completion marker was not persisted. These statuses do not establish whether side effects occurred.

A connection admits at most 4096 selected/tracking events and 64 MiB of serialized event records; its output queue holds at most 4096 lines and 64 MiB, including the line currently being written. A single record or line exceeding its budget fails that connection. Selected events are fixed when admitted; a subscription change takes effect for subsequent events. A response is queued after already admitted events have been forwarded. If an event cannot be encoded or delivered, `stream.failed` reports an incomplete stream when output remains writable; if the output cannot accept the control record, EOF or a truncated line is the failure signal. A failed peer does not cancel the shared run. A failed primary output or primary stdin EOF/read error closes the main connection and cancels its active turn; peer disconnects only themselves. Completion means a line was accepted by the OS, not that the client processed or persisted it.

Headless JSON uses a separate queue bounded by 4096 records, without a per-record byte cap. `delivery = "required"` records (`turn/*`, `step/*`, `item/started`, `item/delta`, `item/completed`, `subagent/*`) wait for room; `lossy` records may be dropped, with `lagged {from_seq, to_seq}` or `dropped {count}` markers sent accordingly. Queue overflow alone does not abort the headless run. The count bound does not bound the size of an individual record or concurrent producers.

## Peer socket (SPEC §5.11)

Outbound peer clients are constructed in Lua through `mare.peers` (owned by the `peers` plugin
contract; core RPC no longer exposes `peer.client_*` methods). External RPC callers observe idle
transitions via `status/changed` under `events.subscribe`. Each message's `from.session_id` is the
session current when it is sent.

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
  more are refused with `busy` until some are answered.

- **Default methods only.** A peer may call `initialize`, `peer.info`,
  `status.get`, `peer.message`, `events.subscribe` (explicitly
  `status/changed` only), and `shutdown` (which ends only that connection). Everything else
  (`prompt`, `options.set`, `commands.run`, `tools.register`, `hooks.subscribe`, `session.*`,
  wildcard or other `events.subscribe` filters, …) fails with `-32601` (method not allowed on the
  peer socket) or `denied` unless the session allows it: `mare.setup { peer = { allow =
  { "prompt", "tools.register", "events" } } }` — method names or `prefix*`, `"events"` for the
  event stream, `"events.subscribe"` for arbitrary event filters. The list is read live from the
  effective config. `initialize` reports the methods this connection may call.
- **Secondary.** A peer never takes over the session's UI or approvals (`callbacks.ui` /
  `callbacks.approvals` are reported `false`); the tools and hooks it registered (when allowed)
  are removed when it disconnects.

| method | params | result |
|---|---|---|
| `peer.info` | `{}` | `{name, pid, cwd, version, allowed}` |
| `status.get` | `{}` | the unified status (§5.10) |
| `peer.message` | `{from: {name?, pid?, cwd?, session_id?}, text, queue_only?, policy?}` | `{id, status}` — the only entry point for messages from other sessions; see below. |

**Inbound messages.** What the sender says about itself — `from.name`, `from.pid`, `policy` — is
**shown only, never grounds for allowing anything**; the name is marked when the session registry
doesn't know it. An empty `text` is refused (`-32602`), never treated as a message. Where the
socket reports the connecting process (Unix credentials), a `from` that disagrees with it is
refused (`-32602`): a `from.pid` other than the connecting process's, or the `from.name` of a
registered session that isn't the connecting process. The pid shown is the credential's.

1. The `peer/inbound` kernel event (bail) runs first with `{id, from: {name, pid?, cwd?,
   session_id?}, text, policy, policy_verified: false}`; a plugin (e.g. `peers`)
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
     "protocol_version":"3.0","client":{"name":"my-host"},
     "capabilities":{"callbacks":true,"ui":true,"approvals":true,"elicitation":true},"callback_timeout_ms":30000}}
← {"jsonrpc":"2.0","id":1,"result":{"protocol_version":"3.0",
     "server":{"name":"mare","version":"…"},
     "capabilities":{"methods":[…],"callbacks":{…}},
     "session_id":"…","session_epoch":"…","session":{…}}}
```

Capabilities declare which callbacks the host answers, and the server reports which methods and
callbacks are active. Undeclared callbacks are never sent. `initialize` runs at most once per
connection (subsequent changes use `connection.set_capabilities`). `session` describes the session opened
at startup, if any (pass its `session_id` on session-scoped calls and optional `expected_epoch` when guarding against close/reload).
`callback_timeout_ms` applies to ordinary callbacks; `approval_timeout_ms` is an optional separate
human approval deadline in milliseconds. When omitted, approvals have no deadline.

## Host → mare

Every host-to-mare RPC method, parameter schema, result type, and contract service method is generated from `mare rpc schema` in [English](en/reference/rpc.md), [日本語](ja/reference/rpc.md), and [中文](zh/reference/rpc.md); see [JSON-RPC](en/integrate/rpc.md) for usage notes, examples, and the `2.x → 3.0` migration guide.

Remote event modes: `agent/queue` and `status/changed` use `emit`; `request/prepare` uses `serial`; `request/build`, `tool/result`, and `tool/rewrite` use `waterfall`. Decision points such as `request/ready`, `tool/before`, `tool/approval`, and `net/approval` use `policy`. All modes invoke the subscribed `handle` callback through `callback.call` (`callback: "handle"`, `arguments: {event, mode, args}`). On the cordis tree, `priority` does not order listeners; use `prepend`.

Host → mare notifications (no `id`, no response; also accepted from an allowed peer connection for its own in-flight `callback.call`):

| notification | params | notes |
|---|---|---|
| `callback.update` | `{id, partial}` | incremental progress for an active `callback.call` identified by request `id` (for host tools `partial` matches `ToolUpdatePartial`, e.g. `{output?: string, …}`, emitted via `tctx.update(partial)`). Unknown `id`, invalid payloads, updates after completion/cancellation, or updates from another/disconnected connection are ignored |
| `ui.markdown_changed` | `{document_id, session_id}` | client-side markdown invalidation notice |

## mare → host

- `event` notification `{type, data, session_id?, session_epoch?, seq, turn_id?, ignorable?}`: `turn_id` matches the `prompt`
  result of the run the event belongs to; `seq` increments contiguously per `(session_id, session_epoch)`. By default only the public events of `mare --json`
  (built-in `turn/*`, `step/*`, `item/*`, `queue/changed`, `notice`, `subagent/*`, plus contract events with `expose = "both"`), plus names listed in the `public_events` option (plugins
  and init.lua extend the public stream the same way for `--json` and RPC);
  `events.subscribe { include = [...] }` can also opt into additional JSON kernel events by name or `prefix*`;
  process-local (`PROCESS_ONLY` / `pipeline/*`) and `expose = "spi"` event names are never available to frontend taps.
- `snapshot` notification `{session_id?, session_epoch, seq, baseline_id, retained, parts}`: emitted after `events.subscribe` returns `mode = "baseline"`, or after `lagged`.
- `lagged` / `dropped` notifications: `{from_seq, to_seq}` / `{count}` when an event cursor or lossy queue drops records.
- `ui.notify` notification `{text, …}`.
- `$/cancelRequest` notification `{id}`: the corresponding mare-to-host callback is no longer
  active. Dismiss its UI and ignore any later answer; mare ignores a late response to that ID.
- `status/changed` notification: the unified agent state (SPEC §5.10) `{state: "idle"|"working"|"blocked",
  message, session: {id, path, resume}, cwd, model, pid, seq}`; sent to every connection regardless of
  `events.subscribe` and also delivered on the `event` stream. `seq` is strictly increasing — ignore updates older than the last one seen.
- `fs/changed` notification: `{watch_id, changed_paths, truncated?}` for active `fs.watch` subscriptions (entries including `.git` are filtered against `can_read`; `truncated: true` when the snapshot exceeds 8192 readable entries).
- Requests (callbacks), answered by the host:

| callback | params | result |
|---|---|---|
| `callback.call` | `{registration_id, callback, session_id?, turn_id?, call_id?, caller_id?, arguments}` | Invokes one contract callback on a registration this connection holds. Host tools (`callback: "execute"`, `arguments: {name, call_id, arguments, idempotency_key?, cwd?}`) return `{content, is_error?, terminate?}` (missing/invalid `content` becomes a tool error; when every result of a tool batch sets `terminate: true`, the run stops unless `agent/turn-stopping` continues; while in-flight, stream progress via `callback.update`). Hooks (`callback: "handle"`) return `null` for `emit`, or `{"next":true}` / `{"next":true,"value":...}` / `{"value":...}` for `waterfall`/`policy` (`{}` is `invalid_result`). Registered services, providers, web search/fetch, and renderers return their declared JSON result |
| `approval.request` | `{kind: "tool"\|"network", approval_id?, call_id?, tool?, arguments, command?, diff?, host?, cwd, reason?, side_effect?, unconfined, proposed_amendment?, requested_permissions?, scope?}` | `{decision: "allow"\|"allow_session"\|"allow_amend"\|"deny"\|"abort", permissions?, scope?, amendment?, reason?}` — sent when the host declared `capabilities.approvals` (primary connection only) |
| `mcp.elicitation` | `{server, request_id?, mode?, message, requested_schema?, url?, elicitation_id?, _meta?}` | `{action: "accept"\|"decline"\|"cancel", content?}` — sent when the host declared `capabilities.elicitation` (primary connection only) |
| `ui.select` | `{title, body?: [string], items: [{label, detail?}], selected?}` | `{index}` (null = cancelled) |
| `ui.input` | `{title, placeholder?, secret?}` | `{text}` (null = cancelled) |
| `ui.confirm` | `{prompt, default?}` | `{confirmed}` |
| `ui.editor` | `{title, prefill}` | `{text}` (null = cancelled) |
| `ui.questions` | `{questions}` | `{answers}` |

Policy votes use `decision: "allow"|"ask"|"deny"`; an allow may carry `grant` as `"allow"`,
`"allow_session"`, or `"allow_amend"`, and a deny may carry `abort: true`. Unknown decisions or
fields (including `arguments`) count as deny, and the first deny stops dispatch.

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
time out after `callback_timeout_ms` (default 30 s, clamped to `1..=3600000` ms); human `approval.request` waits indefinitely
unless `approval_timeout_ms` is explicitly set. Turn cancellation, shutdown, or connection loss ends
an approval wait immediately and counts as denial. A timeout, a disconnect or an invalid answer is
handled by the hook's class (SPEC §3.6 part three): host tools return an error; **policy-class hooks**
(`mode: "policy"` — `tool/before`, `tool/approval`, `net/approval` — and `approval.request`)
count as **deny**; `serial` and `waterfall` callback failures propagate to the dispatch, and UI calls
are cancelled. `emit` hooks are one-way notifications. Tools and hooks registered by a
connection are removed when it disconnects. Stdin EOF or a read error closes the primary
connection, cancels its active turn, and shuts down the RPC service; one-shot prompts should use
headless `-p`. A detected stdout write or flush failure cancels the host's active turn by its
current ID, including a turn started by a command or peer. A peer disconnect does not cancel a
shared session.

## Errors

Every error carries `error.data.code`, a name from the vocabulary Lua error values use, and
`error.data.data` for that code's additional data (SPEC 5.8.1). The number only groups codes: the
five standard JSON-RPC numbers (`-32700` parse_error, `-32600` invalid_request, including calls
before a successful `initialize`, `-32601` method_not_found, also a method not allowed on the
peer socket, `-32602` invalid_arguments, `-32603` internal), `-32800` cancelled, and `-32000`
for every other code: `overloaded`, `busy`, `unsupported_version`, `request_id_conflict`,
`unsupported` (`data.data.capability`), `timed_out`, `disconnected`, `denied`, the
state namespace codes, and a service's own `<service>.<name>` codes. `mare rpc schema` lists them
under `errors`.

### Recoverable spill output

`spill.list_backends {}` lists registered spill backends as `{data: [{name, selected}]}`.
`spill.save {session_id, content, backend?}` returns `{handle,size}` for private UTF-8 recovery text owned by `session_id`. `spill.read {session_id, handle, offset?, limit?, cursor?}` returns `{content,more,next_byte}` with at most 2000 lines / 50 KiB. `offset` is one-based; `cursor` is a byte position returned as `next_byte`, allowing exact recovery of a very long UTF-8 line. `spill.remove {session_id, handle}` invalidates the saved result. Resume and disconnect retain spill output until removed; there is no automatic expiry.

Handles from another session, removed handles and arbitrary paths are refused. These methods honor `session_id`'s explicit denied reads and read restrictions; save fails when its recovery directory cannot be read. RPC requires `session_id` and never accepts or returns a host filesystem path. These methods use `access = "primary"`, so peer connections are refused with `denied`. The local Lua equivalents are `mare.spill.save/read/remove` and `ctx.spill:save_owned/read_owned/remove_owned`; Lua's save result also includes a path for local filesystem interoperability.

`spill.save {session_id, data_base64, backend?}` stores raw bytes using strict padded standard base64, at most
8 MiB decoded (11,184,812 encoded characters); malformed/noncanonical base64 is refused.
It returns the same `{handle,size}` as text storage, with the same `session_id` ownership,
private files, deny-read enforcement and explicit `spill.remove` lifecycle.
`spill.read {session_id, handle, encoding: "base64", cursor?, limit?}` returns `{data_base64,more,next_byte,size}`;
`cursor` is a zero-based byte position, and `limit` defaults to 1 MiB (maximum 8 MiB).
At EOF `data_base64` is empty and `more` is false; beyond EOF is an error. These methods never expose
host paths, do not infer MIME/image validity, and reject peer connections (`access = "primary"` -> `denied`).
The Lua equivalents `mare.spill.save_bytes/read_bytes` and `ctx.spill:save_bytes/read_bytes` use binary Lua strings directly.
Text APIs remain compatible: byte reads accept text handles; UTF-8 text reads reject invalid
binary text. Disconnect/resume retain spill output; a fork's different owner cannot read it.


### Service contracts and domain methods

Domain methods come from service contracts (SPEC 5.8.1), not from per-domain RPC code. A
contract method declares doc, params and result JSON Schemas, the positional Lua order (a
trailing "..." collects the remaining parameters into the final opts table), expose
(lua by default, spi, both, remote), access (primary by default, or peer) and scope (host,
workspace or session). The kernel derives the JSON adapter from the contract; providers write
no per-method handlers. Every both/remote method is an RPC method named service.method
(theme.select, llm.set_model, usage.get) and is listed in mare rpc schema and
initialize.capabilities.methods. Session-scoped methods take a required `session_id` naming an
open session; there is no implicit current session on the wire. `initialize` returns the session
the process opened at start as `session` (`session.id` / `session.session_epoch`). The call is bound to that session instance and holds it: a switch attempted while it runs is
refused (`retry`), a reverse `callback.call` for a session-scoped method carries `session_id`, and a
call that finds its session changed anyway returns `error.data.code` `stale_session`.

Results follow the contract: lists are `{data, next_cursor?}`, a mutation returns the resource
or `{}` (`EmptyResult`), and a Lua `nil, message` is an error. A registering method (`theme.register`,
`theme.register_override`) returns a disposer in Lua and `{registration_id}` to JSON callers;
`registrations.release {registration_id}` releases it and answers `{}` once it is withdrawn
(idempotent if already released or unknown), and closing the connection releases all of them. Values that cannot be encoded fail the call.

Lua callers go through the same contract: service methods reached through injected fields or
`ctx:get` are checked against their schemas and resolved with the provider they call. The guard refuses
remote-only methods and raises errors as values
`{code, message, data?}` that print as `"code: message"` (a Lua call of the method and calls
inside `mare.exec.run` raise the same value). `spi` methods are provider plumbing, not shipped with the
public types. Service errors carry `error.data.code` from the one vocabulary in `errors` below
(`invalid_arguments`, `invalid_result`, `method_not_found`, `unavailable`, `cancelled`, `timed_out`,
`disconnected`, `denied`, `internal`, `unknown_session`, `stale_session`, ...) or a code the service
declares, and its data in `error.data.data`.

`services.list` returns each visible service's remote methods with their contract entries; invoke remote contract methods directly as `service.method` (`services.call` is removed in `3.0`). Lua provides a service as a `mare.Service` class (`ctx:plugin(Class)`;
the contract comes from the plugin's `contracts` or the constructor's options) and calls its
methods on the service itself (`ctx.<name>:method(...)`).

A host declares `capabilities.callbacks: true`, then `services.register {name, methods, replace?, scope?, session_id?}`.
Service names are lowercase letters, digits, `_` and `-`, and never a protocol root (`services`,
`service`, `registrations`, `initialize`, `shutdown`, `events`, `event`, `callback`, `peer`). For a service that
already has a contract (built in, declared by a plugin, or registered earlier) the remote
implements that contract, and only when every method can cross the wire (no `spi` methods, no
registering methods, every method typed; so `theme` and `llm` cannot be provided remotely yet): omit `parameters`, `result`, `param_order`, `expose`, `access` and `scope` (or repeat them exactly):
they come from the contract. For a new service each method declares `parameters`,
`result`, `param_order?`, `optional?`, `doc?` and the contract model's `expose?` (`both`, the default for a
registration; `remote`; `lua`), `access?` (`primary`, the default: never grantable to a peer, even by a
broad `peer.allow` pattern; or `peer`) and `scope?` (`host`, the default; `workspace`; `session`: callers
pass `session_id` and the callback carries the session it is bound to); `param_order` names declared properties in positional
Lua order and properties it leaves out travel in a trailing `opts` table (never overriding a
positional one). A remote backend is unconfined: that is a property of the provider, not of the
contract. Replacement is explicit. Registration returns `{id, name}`; `registrations.release {registration_id}` releases it. Reverse callbacks arrive as `callback.call {registration_id, callback: <method>, session_id?, turn_id?, call_id?, caller_id?, arguments}`. `caller_id` is correlation, never
a permission grant. Reply with the declared JSON result or a JSON-RPC error. A reply requires
exactly one result/error; explicit `result: null` differs from a missing member.

Peers: an access = primary method is never callable by a peer, whatever peer.allow says. An
access = peer method is callable when peer.allow grants its name (theme.select, theme.*); the
protocol's default peer methods never grant a service method. Everything a peer's request
reaches (nested service calls, plumbing, event listeners, and every task it starts: spawns,
timers, select branches) runs for that peer under default deny: a contract method runs only if it
is a remote method the peer was granted, performs a public operation the peer was granted
(`authorizes`: session restoration and its default fallbacks need llm.set_model and
llm.set_effort, checked before the session is published), or is an internal read marked
`access = "peer"`. options.set model/effort need llm.set_model/llm.set_effort; any other option is writable by a
peer only when its definition declares `peer = true` (today: reduce_motion). `commands.run` is
never granted to a peer: a slash command can do anything the user can. prompt, steer, follow_up,
abort and compact.run hand work to the agent: their grant is the authorization, and the turn runs
as the agent's own work.
Registering a service also requires service-register:<name> and the callback capability.
Remote code is unconfined and cannot bypass a local sandbox through a wrapper.
Provider/caller disposal, capability withdrawal and disconnect cancel pending calls; late
replies are ignored. $/cancelRequest {id} cancels the exact cooperative call on that
connection, including its reverse callback wait.

Errors are `invalid_arguments` for arguments, `method_not_found` for unavailable methods,
`invalid_result` for results, `timed_out`, `disconnected`, `denied` (confinement or access) and
`cancelled`. A provider's error keeps its code and `data` when the code is a core code or one its
contract declares (`errors`, shown by `services.list`); anything else is `internal` with a
bounded message and no raw error value. Completed side effects are not rolled back. Reply loss is an unknown outcome,
never an automatic retry. A wire request ID is not a durable operation identity.

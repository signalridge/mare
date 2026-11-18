# mare RPC (protocol 2.3)

`mare --rpc` is mare's only programming interface: any language that can spawn a process and
read/write lines gets what an SDK would offer — custom tools, hooks, UI callbacks (SPEC §5.8).

- **Transport**: JSON-RPC 2.0, one message per line on stdin/stdout. stdout carries protocol
  messages only (logs go to the log file). No ports, no auth: only the parent process talks to it.
- **Schema**: `mare rpc schema` prints a catalog of JSON Schemas (generated from
  `crates/mare-protocol`, snapshot-tested), not a schema for one whole wire message. For example,
  `#/notifications/event` describes event notification parameters and `#/headless/line` describes
  a headless line. Resolve each entry's `$ref` against the complete catalog, including when an
  entry is extracted. RPC field names are camelCase; event payloads use their documented names.
- **Versioning**: `major.minor` (two non-negative integers separated by `.`). New optional fields,
  methods and events bump the minor; removals or renames bump the major. `initialize` rejects a
  malformed version or a different explicit major with `unsupported_version`; omitting `protocolVersion` selects
  the server's current 2.3 contract and is not 1.x negotiation. Requests other than `initialize`
  and `shutdown` are rejected (`-32600`) until an `initialize` handshake succeeds on that
  connection (including after a rejected `initialize`).
- **Example client**: [`crates/mare-cli/tests/rpc_client.py`](../crates/mare-cli/tests/rpc_client.py)
  (stdlib only; also the integration test).

Built-in events have discriminated Rust payload types and schemas; known names are checked before delivery even when selected as extensions. Public payloads must be losslessly JSON-encodable; an unencodable selected event fails that subscription. Unknown names and additional JSON fields remain open. The four known `agent/stream` variants have checked fields; provider-defined variants remain open.

In headless JSON, `session`, `turn.failed`, `settled`, and `lagged` are reserved for frontend records. If a selected plugin event uses one of these names, the run reports a stream failure and exits nonzero; use another name for the extension.

`jobs/changed` carries the JSON job record; the full job, including its handle, is available only through the process-local `jobs/internal-changed` event. Public `model/changed` carries `ref`, `provider`, and `id`; the full model and executable parameter mappings are available only through process-local `llm/model-changed`. These process-only events are ordinary events (there is no separate local channel): their producers emit them as any event and listeners register with `ctx:on` (or `mare.on` in `init.lua`); they are on the process-only list (mare-protocol headless), so they never reach a frontend stream or an RPC hook. No process-local value reaches headless, RPC, or peer taps, including wildcard subscriptions. Other unencodable extension values fail the subscription.

`agent/tool-result` reports the in-memory submitted model-visible tool result in model call order. `call` requires non-empty `id` and `name`; `message` requires `role` (`"tool_result"`), array `content`, and non-empty `tool_call_id` matching `call.id` (extension fields remain open). `result_status` is `success`, `error`, `denied`, `cancelled`, or `persist-failed`, while `execution_status` remains `unknown`. `denied` means execution was refused before the tool ran; `cancelled` means cancellation stopped or interrupted the call; `persist-failed` means the result message or completion marker was not persisted. These statuses do not establish whether side effects occurred. If submission is interrupted, missing results are unconfirmed. Existing `agent/tool-end` remains an earlier, potentially truncated execution result and is absent on some paths.

A connection admits at most 4096 selected/tracking events and 64 MiB of serialized event records; its output queue holds at most 4096 lines and 64 MiB, including the line currently being written. A single record or line exceeding its budget fails that connection. Selected events are fixed when admitted; a subscription change takes effect for subsequent events. A response is queued after already admitted events have been forwarded. If an event cannot be encoded or delivered, `stream.failed` reports an incomplete stream when output remains writable; if the output cannot accept the control record, EOF or a truncated line is the failure signal. A failed peer does not cancel the shared run. A failed primary output or primary stdin EOF/read error closes the main connection and cancels its active turn; peer disconnects only themselves. `seq` orders notifications only within one connection and is not a replay cursor. Completion means a line was accepted by the OS, not that the client processed or persisted it.

Headless JSON uses a separate queue bounded by 4096 records, without a per-record byte cap. Selected `agent/stream`, `agent/message`, `agent/tool-result`, `agent/turn-end`, and `agent/end` records wait for room; selected best-effort records may be dropped, with a `lagged {skipped}` record sent before the next accepted event and any trailing count sent before the terminal record. Queue overflow alone does not abort the headless run. The count bound does not bound the size of an individual record or concurrent producers.

## Peer socket (SPEC §5.11)

Outbound `peer.client_connect` handles belong to the RPC connection, survive session switches,
and close on `peer.client_close` or RPC disconnection. Each message's `from.sessionId` is the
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
     "protocolVersion":"2.3","client":{"name":"my-host"},
     "capabilities":{"tools":true,"hooks":true,"ui":true,"approvals":true,"elicitation":true},"callbackTimeoutMs":30000}}
← {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2.3",
     "server":{"name":"mare","version":"…"},
     "capabilities":{"methods":[…],"callbacks":{…},"video":false,"realtime":false,"media":{"video":false,"realtimeAudio":false,"voices":[]}}}}
```

Capabilities declare which callbacks the host answers, and the server reports which methods,
callbacks, and optional media/realtime capabilities (`video`, `realtime`, `media`) are actually
available (`false` when no supporting backend/model exists). Undeclared callbacks are never sent.
`callbackTimeoutMs` applies to ordinary callbacks; `approvalTimeoutMs` is an optional separate
human approval deadline in milliseconds. When omitted, approvals have no deadline.

## Host → mare

| method | params | notes |
|---|---|---|
| `session.new` / `session.resume` / `session.fork` / `session.list` | `{}` / `{session}` / `{beforeEntry?}` / `{all?}` | session management; new/resume/fork return `{id?, path?, name?, generation?}` |
| `prompt` | `{text, attachments?: [{kind?: "file"\|"image"\|"video", path?, data?, mime?, url?, name?}], content?: [ContentPart], wait?, requestId?, outputSchema?}` | returns `{started, queued, turnId?, result?}`; `outputSchema` (a JSON Schema, checked up front: `-32602` if malformed or the agent is busy) is passed to the provider and the final answer is parsed and validated: `result.structured` on success, `error_kind: "invalid_output"` on failure; `wait: true` answers after the turn; while busy the prompt is queued as a follow-up (`queued: true`, no `turnId`). Video/audio attachments or content parts are explicitly rejected with `unsupported` (`unsupported`) when no capable backend/model is available. `requestId` makes it idempotent per session: a repeat with the same id and content returns the first answer (`turnId`, `duplicate: true`, no `result`) without starting another turn; the same id with different content fails with `request_id_conflict`; an empty id or one over 1024 UTF-8 bytes is rejected with `-32602` before anything runs |
| `prompt.try` | `{text, sessionId, generation, attachments?: [{path? \| data?, mime?}], options?: {system?, tools?, source?}}` | atomic idle admission; starts a turn immediately when idle and `{sessionId, generation}` match (`{status: "started", turn_id}`), or rejects without enqueueing (`status: "busy" \| "stale" \| "rejected"`, `error?`) |
| `session.messages` | `{}` | `{messages}`: the model-visible conversation |
| `session.entries` | `{}` | `{entries, leaf?}`: every session entry (tree: `id` / `parent`) |
| `session.record` | `{kind, data, sessionId, generation, sync?, persist?}` | `{written, durable, sessionId, generation}`: owner-bound custom record (`sync` waits for fsync and rejects disabled/read-only/unstable sessions) |
| `session.records` | `{kind, sessionId, generation}` | `[…]`: custom records of `kind` for the expected session owner |
| `models.list` | `{}` | `{models: [{ref, …}], current?}` |
| `mcp.servers` | `{}` | `{servers: [{name, state, source?, tier?, transport?, target?, tools, error?, missing?}], errors}` |
| `mcp.list` | `{server?, connect?}` | `{tools: [{server, name, registeredName?, description?, inputSchema?, tier?, schemaError?}]}` |
| `mcp.connect` / `mcp.reconnect` | `{server}` | `{ok, server, error?}` |
| `mcp.resources` | `{server?, connect?}` | `{resources, resourceTemplates}` |
| `mcp.read` | `{server, uri}` | `{contents}` |
| `mcp.prompts` | `{server?, connect?}` | `{prompts}` |
| `mcp.get` | `{server, name, arguments?}` | `{description?, messages}` |
| `steer` / `follow_up` | `{text}` | inject into the running turn / queue for after it |
| `abort` | `{requestId?}` | interrupt; returns `{ok, cancelled}`; a pending `tool.call` is cancelled. With `requestId`, commits a durable `session/operation` receipt atomically with the inbox clear so retrying the same `requestId` after output loss or restart replays the complete cancelled inputs without cancelling a newer turn or clearing newer queue entries; clients must still preserve raw input in case a call fails before commit or omits `requestId` |
| `options.get` / `options.set` | `{keys?, describe?}` / `{values: {model: "…", effort: "…"}}` | same as `mare.o.<name>`; `options.get` always redacts sensitive fields (`config_sensitive`, `providers` keys/headers/query, credentials) matching `/config`; `describe: true` returns `{effective, default?, source?, description?, type?, deprecated?, sensitive, redacted}` per key |
| `config.describe` | `{keys?}` | `{options: {<key>: OptionDescriptor}, warnings?}`: redacted config metadata, provenance, and redacted warnings |
| `command.run` | `{text: "/compact"}` | slash commands |
| `state.get` | `{}` | session, model, usage, busy, jobs |
| `state.snapshot` | `{namespace}` | Read isolated durable application state, distinct from agent `state.get`. Returns `{status:"ok",snapshot:{namespace,revision,exists,value}}` or `{status:"rejected",error:{code,message}}`; absent/deleted data has `exists:false` and null value, with tombstone revision retained. |
| `state.compare_exchange` | `{namespace,expected_revision,value,delete?}` | Same typed result as Lua: `ok` after durable replacement, `conflict` with the current snapshot and no write, or `rejected`. Strict JSON preserves null/empty containers. Deletion requires null and preserves a monotonic revision. Cancellation before publication prevents it; after publication admission, loss/cancellation cannot promise rollback. `unknown_state` requires reread/reconciliation, never a fabricated success. |
| `compact` | `{instructions?}` | |
| `events.subscribe` | `{include?, exclude?}` | filter the `event` notifications by type |
| `tools.register` | `{tools: [{name, description, parameters, readonly?, snippet?}]}` | atomic batch registration of host tools (equal to built-ins); returns `{ok, ids}` |
| `tools.unregister` | `{ids: [string]}` | revoke host tools registered on this connection; returns `{ok, removed}` |
| `hooks.subscribe` | `{hooks: [{event, mode, prepend?}]}` | atomic batch subscription; all subscriptions require `capabilities.hooks=true`; `prepend` runs before earlier listeners; see the event modes below; returns `{ok, ids}` |
| `hooks.unsubscribe` | `{ids: [string]}` | revoke hook subscriptions registered on this connection; returns `{ok, removed}` |
| `realtime.start` | `{model?, outputModality?: "audio"\|"text", voice?, transport?, instructions?}` | start a realtime audio session; returns `unsupported` (`data.data.capability` = `"realtime"`) when no realtime audio backend is available |
| `realtime.append` | `{sessionId?, audio?: {data, sampleRate, numChannels, format?, samplesPerChannel?, itemId?}, text?}` | append audio/text to a realtime session; returns `unsupported` when no realtime audio backend is available |
| `realtime.stop` | `{sessionId?, reason?}` | stop a realtime audio session; returns `unsupported` (`data.data.capability` = `"realtime"`) when no realtime audio backend is available |
| `fs.read` / `fs.write` | `{path, maxBytes?}` / `{path, dataBase64, atomic?, createNew?}` | policy-constrained file read/write (enforces active sandbox + `deny_read`, `RESOLVE_BENEATH`, and active snapshot capture) |
| `fs.list` / `fs.stat` | `{path}` | policy-constrained directory listing (filtered by `can_read`) and file metadata (`isFile`, `isDirectory`, `size`, `createdAtMs`, `modifiedAtMs`, `mode?`, `nlink?`) |
| `fs.watch` / `fs.unwatch` | `{path}` / `{watchId}` | connection-scoped policy-filtered file/tree watching (`{watchId, path, truncated?}`; `truncated: true` if >8192 readable entries; includes `.git` unless denied by `can_read`; `fs/changed` notifications; cleaned up on disconnect) |
| `process.spawn` / `process.write` / `process.kill` / `process.resize` | `{processHandle, command, cwd?, env?, tty?, size?}` / `{processHandle, dataBase64?, closeStdin?}` / `{processHandle}` / `{processHandle, size}` | policy-constrained sandboxed child processes / PTYs (`process/outputDelta` and `process/exited` notifications; killed on disconnect) |
| `agent.spawn` | `{prompt, name?, label?, runId?, seq?, task?, model?, effort?, system?, persona?, cwd?, tools?, messages?, config?, params?}` | spawn an isolated child agent in the host's `AgentRegistry`; returns `AgentInfo` (`{id, numericId, name?, label?, runId?, seq?, childSessionId?, parentSession?, parentGeneration?, status, startedAtMs}`) |
| `agent.list` | `{}` | `{agents: AgentInfo[]}` |
| `agent.get` | `{id}` | `AgentInfo` (by `id`, numeric id, `name`, or `childSessionId`) |
| `agent.wait` | `{id, timeoutMs?}` | `{id, status, timedOut, text?, messages?, usage?, error?}` (cancellable via `$/cancelRequest` without cancelling the child) |
| `agent.steer` | `{id, text}` | `{delivered: boolean}` |
| `agent.cancel` | `{id}` | `{cancelled: boolean}` |
| `jobs.list` | `{owner?}` | `{jobs: [...]}` (sanitized job snapshots without host handle) |
| `jobs.read` | `{id, maxBytes?}` | `{text, dropped?, done?}` |
| `jobs.background` | `{id}` | `{ok: true}` |
| `jobs.kill` | `{id, reason?, silent?}` | `{killed: boolean}` |
| `shutdown` | `{}` | clean exit |

Remote event modes: `agent/queue` and `status/changed` use `emit`; `request/prepare` uses `serial`; `request/build`, `tool/result`, and `tool/rewrite` use `waterfall`. Decision points such as `request/ready`, `tool/before`, `tool/approval`, and `net/approval` use `policy`. `emit` uses the one-way `hook.notify`; `serial`, `waterfall`, and `policy` use `hook.call`. On the cordis tree, `priority` does not order listeners; use `prepend`.

Host → mare notifications (no `id`, no response; also accepted from an allowed peer socket for its own in-flight `tool.call`):

| notification | params | notes |
|---|---|---|
| `tool.update` | `{callId, partial}` | incremental progress for an active `tool.call`, matching `tctx.update(partial)` / `agent/tool-update` (`partial` is an object, e.g. `{output?: string, …}`). Unknown `callId`, invalid payloads, updates after `tool.call` completion or cancellation, or updates from another/disconnected connection are ignored |

## mare → host

- `event` notification `{type, data, sessionId?, turnId?, seq}`: `turnId` matches the `prompt`
  result of the run the event belongs to; `seq` strictly increases per connection. By default only the public events of `mare --json`
  (`mare_protocol::headless::PUBLIC_EVENTS`: turn start/end, text deltas, reasoning summaries, tool
  start/update/end, jobs, usage, errors), plus names listed in the `public_events` option (plugins
  and init.lua extend the public stream the same way for `--json` and RPC);
  `events.subscribe { include = [...] }` can also opt into additional JSON kernel events by name or `prefix*`;
  process-local and provider-private event names are never available to frontend taps.
- `hook.notify` notification `{event, mode, args, hook}`: one-way delivery for an `emit` hook.
- `ui.notify` notification `{text, …}`.
- `$/cancelRequest` notification `{id}`: the corresponding mare-to-host callback is no longer
  active. Dismiss its UI and ignore any later answer; mare ignores a late response to that ID.
- `status/changed` notification: the unified agent state (SPEC §5.10) `{state: "idle"|"working"|"blocked",
  message, session: {id, path, resume}, cwd, model, pid, seq}`; sent to every connection regardless of
  `events.subscribe`. `seq` is strictly increasing — ignore updates older than the last one seen.
- `realtime.audio_delta` notification `{sessionId, audio: {data, sampleRate, numChannels, format?, samplesPerChannel?, itemId?}}`
  (and public `event` types `realtime/started`, `realtime/audio-delta`, `realtime/transcript-delta`,
  `realtime/error`, `realtime/closed`): emitted only when a realtime audio backend is active.
- `fs/changed` notification: `{watchId, changedPaths, truncated?}` for active `fs.watch` subscriptions (entries including `.git` are filtered against `can_read`; `truncated: true` when the snapshot exceeds 8192 readable entries).
- `process/outputDelta` notification: `{processHandle, stream: "stdout"|"stderr"|"pty", dataBase64}` and `process/exited` `{processHandle, exitCode?, outputDrainTimedOut?}` (`outputDrainTimedOut: true` when a non-PTY process exits while stdout/stderr pipes remain open past the post-exit drain timeout, e.g. held by a surviving descendant).
- Requests (callbacks), answered by the host:

| callback | params | result |
|---|---|---|
| `tool.call` | `{name, callId, arguments, idempotencyKey?, cwd?}` | `{content, isError?, terminate?}`; required `content` is a string (including empty text) or a list of `{type:"text", text}` / `{type:"image", data, mime}` blocks; missing/null/invalid content or an invalid/unparseable result becomes a tool error, never an empty success; when every result of a tool batch sets `terminate: true`, the run stops instead of asking the model again (`agent/turn-stopping` still decides). While in-flight, the host may stream progress via `tool.update` notifications carrying `callId` |
| `approval.request` | `{kind: "tool"\|"network", callId?, tool?, arguments, command?, diff?, host?, cwd, reason?, sideEffect?, unconfined, proposedAmendment?}` | `{decision: "allow"\|"allow_session"\|"allow_amend"\|"deny"\|"abort", amendment?, reason?}` — sent when the host declared `capabilities.approvals` (primary connection only) |
| `mcp.elicitation` | `{server, requestId?, mode?, message, requestedSchema?, url?, elicitationId?, _meta?}` | `{action: "accept"\|"decline"\|"cancel", content?}` — sent when the host declared `capabilities.elicitation` (primary connection only) |
| `hook.call` | `{event, mode, args, hook?, nextId?}` | Waterfall: `{"next":true}` continues and `{"value":...}` short-circuits; `{}` is `invalid_result`. For `tool/rewrite`, `value` is the call object containing `arguments`. An asynchronous step can call `hooks.next {nextId}` once and return its value; `tool/rewrite` does not support `hooks.next`. Policy: `{value: {decision, reason?, grant?, abort?, amendment?, sandbox?}}`; an invalid answer, timeout or disconnect denies. |
| `ui.select` | `{title, body?: [string], items: [{label, detail?}], selected?}` | `{index}` (null = cancelled) |
| `ui.input` | `{title, placeholder?, secret?}` | `{text}` (null = cancelled) |
| `ui.confirm` | `{prompt, default?}` | `{confirmed}` |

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
time out after `callbackTimeoutMs` (default 30 s); human `approval.request` waits indefinitely
unless `approvalTimeoutMs` is explicitly set. Turn cancellation, shutdown, or connection loss ends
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

### Recoverable output

`output.backends {}` lists registered output backends as `{name, selected}`.
`output.spill {content, backend?}` returns `{handle,size}` for private UTF-8 recovery text owned by the active session. `output.read {handle,offset?,limit?,cursor?}` returns `{content,more,nextByte}` with at most 2000 lines / 50 KiB. `offset` is one-based; `cursor` is a byte position returned as `nextByte`, allowing exact recovery of a very long UTF-8 line. `output.release {handle}` invalidates the saved result. Resume and disconnect retain output until release; there is no automatic expiry.

Handles from another session, released handles and arbitrary paths are refused. These methods honor the current session's explicit denied reads and read restrictions; save fails when its recovery directory cannot be read. The server supplies the owner, and RPC never accepts or returns a host filesystem path. These methods are not part of the default peer method set. The local Lua equivalents are `mare.spill.save/read/remove` and `ctx.output:save/read/remove`; Lua's save result also includes a path for local filesystem interoperability.

`output.spillBytes {data, backend?}` stores raw output using strict padded standard base64, at most
8 MiB decoded (11,184,812 encoded characters); malformed/noncanonical base64 is refused.
It returns the same `{handle,size}` as text storage, with the same active-session ownership,
private files, deny-read enforcement and explicit `output.release` lifecycle.
`output.readBytes {handle,cursor?,limit?}` returns `{data,more,nextByte,size}`; data is base64,
`cursor` is a zero-based byte position, and `limit` defaults to 1 MiB (maximum 8 MiB).
At EOF data is empty and more is false; beyond EOF is an error. These methods never expose
host paths, do not infer MIME/image validity, and are absent from the default peer allowlist.
The Lua equivalents `mare.spill.save_bytes/read_bytes` and `ctx.output:save_bytes/read_bytes` use binary Lua strings directly.
Text APIs remain compatible: byte reads accept text handles; UTF-8 text reads reject invalid
binary text. Disconnect/resume retain output; a fork's different owner cannot read it.


### Service contracts and domain methods

Domain methods come from service contracts (SPEC 5.8.1), not from per-domain RPC code. A
contract method declares doc, params and result JSON Schemas, the positional Lua order (a
trailing "..." collects the remaining parameters into the final opts table), expose
(lua by default, spi, both, remote), access (primary by default, or peer) and scope (host,
workspace or session). The kernel derives the JSON adapter from the contract; providers write
no per-method handlers. Every both/remote method is an RPC method named service.method
(theme.select, llm.set_model, usage.get) and is listed in mare rpc schema and
initialize.capabilities.methods. Session-scoped methods take a required session_id naming an
open session; there is no implicit current session on the wire. initialize returns the session
the process opened at start as session_id. The call is bound to that session instance and holds it: a switch attempted while it runs is
refused (retry), a reverse service.call for a session-scoped method carries session_id, and a
call that finds its session changed anyway returns error.data.code stale_session.

Results follow the contract: lists are {data, next_cursor?}, a mutation returns the resource
or {}, and a Lua `nil, message` is an error. A registering method (theme.register,
theme.override) returns a disposer in Lua and {registration_id} to JSON callers;
registrations.release {registration_id} releases it and answers {removed} once it is withdrawn
(false for an unknown or already released id), and closing the connection releases all of them. Values that cannot be encoded fail the call.

Lua callers go through the same contract: the ctx:inject proxy (and ctx:service for a plugin
that does not provide the service) checks typed methods against their schemas, resolves the
check with the provider it calls, refuses remote-only methods, and raises errors as values
{code, message, data?} that print as "code: message" (a Lua call of the method and calls
inside mare.exec.run raise the same value). spi methods are provider plumbing, not shipped with the
public types. Service errors carry error.data.code from the one vocabulary in `errors` below
(invalid_arguments, invalid_result, method_not_found, unavailable, cancelled, timed_out,
disconnected, denied, internal, unknown_session, stale_session, ...) or a code the service
declares, and its data in error.data.data.

services.list returns each visible service's remote methods with their contract entries.
services.call {service, method, arguments} reaches the same method through the same access,
addressing and validation. Lua provides a service as a `mare.Service` class (`ctx:plugin(Class)`;
the contract comes from the plugin's `contracts` or the constructor's options) and calls its
methods on the service itself (`ctx.<name>:method(...)`).

A host declares capabilities.services=true, then services.register {name, methods, replace?}.
Service names are lowercase letters, digits, `_` and `-`, and never a protocol root (services,
service, registrations, initialize, shutdown, events, event, callback, peer). For a service that
already has a contract (built in, declared by a plugin, or registered earlier) the remote
implements that contract, and only when every method can cross the wire (no spi methods, no
registering methods, every method typed; so theme and llm cannot be provided remotely yet): omit parameters, result, param_order, expose, access and scope (or repeat them exactly):
they come from the contract. For a new service each method declares parameters,
result, param_order?, optional?, doc? and the contract model's expose? (both, the default for a
registration; remote; lua), access? (primary, the default: never grantable to a peer, even by a
broad `peer.allow` pattern; or peer) and scope? (host, the default; workspace; session: callers
pass session_id and the callback carries the session it is bound to); param_order names declared properties in positional
Lua order and properties it leaves out travel in a trailing opts table (never overriding a
positional one). A remote backend is unconfined: that is a property of the provider, not of the
contract. Replacement is explicit. Registration returns {id,name}; services.unregister {id}
returns {removed} for that connection only. Reverse service.call carries registration_id,
service, method, arguments and optional server-derived caller_id. This ID is correlation, never
a permission grant. Reply with the declared JSON result or a JSON-RPC error. A reply requires
exactly one result/error; explicit result:null differs from a missing member.

Peers: an access = primary method is never callable by a peer, whatever peer.allow says. An
access = peer method is callable when peer.allow grants its name (theme.select, theme.*); the
protocol's default peer methods never grant a service method. Everything a peer's request
reaches (nested service calls, plumbing, event listeners, and every task it starts: spawns,
timers, select branches) runs for that peer under default deny: a contract method runs only if it
is a remote method the peer was granted, performs a public operation the peer was granted
(`authorizes`: session restoration and its default fallbacks need llm.set_model and
llm.set_effort, checked before the session is published), or is an internal read marked
`access = "peer"`. options.set model/effort need llm.set_model/llm.set_effort; any other option is writable by a
peer only when its definition declares `peer = true` (today: reduce_motion). command.run is
never granted to a peer: a slash command can do anything the user can. prompt, steer, follow_up,
abort and compact hand work to the agent: their grant is the authorization, and the turn runs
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

### Fenced-code presentations

RPC exposes `ui.markdown.present {id,source,replay?,viewport?}`. Documents belong to the
connection context, and equal ids on different connections are independent. `viewport` accepts
width/height (1..10000), `supportsImages`, and `supportsArtifactImages`; this describes this
consumer and never alters native terminal capabilities. The same registered language presenters
serve TUI live/replayed Markdown, Lua, child/headless callers and remote documents; RPC cannot
register executable callbacks.

The result and `ui.markdown.changed` notifications contain `{id,source,revision,generation,
sessionId,sessionGeneration,pending,enhanced,supportsArtifactImages,diagnostic?,node,expandedNode}`.
`node` is the existing component description: image `bytes` become canonical padded base64 `data`
(or scoped `resource` when `supportsArtifactImages` is true), local image paths are omitted, and
no closures, tokens or process handles cross the wire. Each image is bounded to 8 MiB and total
raw component content to 32 MiB/50000 entries/64 levels. Decode with `mare.ui.node_from_wire` in
a Lua frontend. Source remains complete and available immediately while asynchronous artifacts are
prepared.

`ui.markdown.snapshot {id}` returns the current description (or null), `ui.markdown.cancel {id}`
rejects outstanding results and restores source, and `ui.markdown.release {id}` removes it.
`ui.markdown.presenters {}` lists active language descriptors. Unload/disconnect cancels owned
work; session replacement invalidates the old generation. Cancelled documents do not restart
on a resize/theme event until explicitly presented again. None of these methods bypasses tool
approval, sandbox policy or durable execution admission. They are not in the default peer set.

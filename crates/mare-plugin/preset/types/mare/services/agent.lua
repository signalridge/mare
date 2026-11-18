---@meta _
-- LuaLS definitions: the tools, agent, permissions and jobs services (ctx.tools / ctx.agent / ctx.permissions / ctx.jobs) (split out of the former types/mare/services.lua; entry: types/mare.lua)

---@class mare.ToolResult
---@field content string|table[]
---@field is_error? boolean
---@field details? table
---@field display? mare.Node
---@field max_line_chars? integer
---@field no_truncate? boolean
---@field output_notice? string Recovery notice reserved intact within the final output budget (text results).
---@field error_code? "tool_timeout"|string set by the tools service (e.g. the call hit its timeout)
---@field cancelled? boolean the call was cancelled (Esc, or its plugin was reloaded)
---@field refused? boolean
---@field terminate? boolean when every result of a tool batch sets it, the run stops instead of asking the model again (`agent/turn-stopping` still decides)

---@class mare.ToolsService
---@field output_channel? fun(self: mare.ToolsService): any, string?
---@field send_output? fun(self: mare.ToolsService, channel: any, blocks: table[], opts?: {cancel?: mare.Token}): {status: string, error?: string}
local ToolsService = {}
---@param name string
---@param def mare.ToolDef
---@return fun(), fun(): boolean
function ToolsService:register(name, def) end
--- Re-register a copy returned by get; it is revoked with its exact parent version.
---@param name string
---@param def table
---@return fun(), fun(): boolean
function ToolsService:shadow(name, def) end
---@param def mare.CommandTool
function ToolsService:command(def) end
---@param name string
---@return mare.ToolDef|nil
function ToolsService:get(name) end
---@return mare.ToolDef[]
function ToolsService:list() end
--- Prompt snippets for tools enabled for the given model, in registration order.
---@param model? mare.Model
---@return {name: string, snippet: string, guidelines?: string[]}[]
function ToolsService:snippets(model) end
---@param model? mare.Model
---@param names? string[]
---@return table[]
function ToolsService:definitions(model, names) end
--- Bind the declarations returned for this request. The tokens are opaque.
---@param declarations table[]
---@return table, table[]
function ToolsService:bind_declarations(declarations) end
---@async
---@param call {id: string, name: string, arguments: table}
--- The one guarded entry for running a tool (SPEC §3.6 part one): `tool/rewrite` → schema
--- check → frozen snapshot + hash → `tool/before` vote → approval bound to the snapshot →
--- re-check (hash, cwd, policy generation, tool definition; any change restarts from the
--- rewrite, at most 3 times) → `on_state("started")` → controlled execution. Any caller —
--- including a replacement agent loop using this service — goes through it. `on_state` is required
--- for persistent sessions; `--no-session` and child mode may omit it. The caller must persist the
--- result and completed marker; replacing this Lua service or bypassing it does not enforce this
--- pipeline. `opts.sandbox` can only narrow the voted policy. Returns the result and frozen call.
--- Registered sensitive values are projected before voting. References require approval on every
--- call (no remembered grants); the snapshot binds mare.projection.revision(). The frozen call
--- carries protected_arguments and projection_version, and its parameters stay projected. Only
--- the execute callback gets restored arguments, revalidated inside the approved sandbox after
--- started persistence and cancellation checks. Partial output is withheld while projection is
--- active; returned results/errors are projected. Plugins must not log/emit raw execution args.
---@param opts? {cancel?: mare.Token, on_update?: fun(partial: table), sandbox?: any, on_state?: (fun(call: table, state: "prepared"|"started", info: table): boolean?, string?), approve?: fun(call: table, info: table, verdict: table): table}
---@return mare.ToolResult result
---@return table frozen
function ToolsService:execute(call, opts) end
---@param model? mare.Model
---@return "apply_patch"|"replace"
function ToolsService:edit_mode(model) end
--- Read-before-edit records (SPEC §5.4): record that the agent has seen `path` now (`data` =
--- its content when already read; a missing file is recorded as absent). Emits `fs/observed`.
---@param path string
---@param data? string
function ToolsService:observe(path, data) end
---@param path string
---@return {kind: "present"|"absent", size?: integer, mtime?: number, hash?: string}|nil
function ToolsService:observation(path) end
--- The guard edit tools run before writing: verb "edit" (must exist and have been read,
--- unchanged since) or "write" (create; overwriting needs a read). Also dispatches the policy
--- events `fs/edit-intent` / `fs/write-intent` {path, tool, exists, observation}.
---@param path string
---@param verb "edit"|"write"
---@param tool string
---@return {version: table|nil, data: string|nil}|nil cur, string|nil err
function ToolsService:fs_guard(path, verb, tool) end
--- Atomic, version-checked write after fs_guard (re-compares right before writing; creates new
--- files without clobbering; records the new version).
---@param path string
---@param content string
---@param cur table|nil result of fs_guard
---@param tool string
---@param opts? table
---@return boolean|nil ok, string|nil err
function ToolsService:fs_commit(path, content, cur, tool, opts) end
--- Run `fn` with the in-process mutation lock of every file in `paths` (pi file-mutation-queue:
--- keyed by realpath, taken in sorted order). Edit tools wrap guard + commit in it.
---@generic T
---@param paths string[]
---@param fn fun(): T
---@return T
function ToolsService:with_file_lock(paths, fn) end
---@param name string
---@return boolean
function ToolsService:readonly(name) end
---@param name string
---@return "read"|"write"|"external" side_effect, boolean idempotent, boolean unconfined
function ToolsService:side_effect(name) end
---@param name string
function ToolsService:disable(name) end
---@param name string
function ToolsService:enable(name) end
---@param cmd string
---@return string shell, string[] args, string? input stdin for shells that read the script there
function ToolsService:shell_command(cmd) end
--- The shell model commands default to (Windows: Git Bash; PowerShell, with `msys_blocked = true`,
--- inside the default-tier sandbox where Git Bash cannot start — SPEC §2.2).
---@return mare.ShellConfig|nil, string? err
function ToolsService:shell() end
---@return table<string, string> MARE_* environment for child processes
function ToolsService:process_env() end
---@return {env_include: string[], env_exclude: string[]} environment filter for mare.proc.run / start / pty
function ToolsService:env_policy() end
---@param id string
---@param definition {api_version: integer, exposures: string[], run: fun(spec: table, caller?: mare.Ctx): table}
---@return fun() remove
function ToolsService:register_executor(id, definition) end
--- Prepare a search source before tool_search reads the deferred tool catalog; owned by the caller.
---@param definition {prepare: async fun()}
---@return fun() remove
function ToolsService:register_search_source(definition) end
---@param exposure string
---@return table|nil
function ToolsService:executor(exposure) end
--- Bump the tool registry generation (e.g. after deferred tool loading changes).
function ToolsService:touch() end

---@class mare.QueuedInput
---@field id string Stable inbox identity, retained by persistence and abort.
---@field text string
---@field images? table[] Ordered attachment blocks, preserved without rewriting their data.
---@field image_markers? {text:string,offset:integer}[] Exact editor marker identities and UTF-8 byte offsets.

---@alias mare.AgentTerminationReason "completed"|"usage_limit"|"interrupted"|"turn_limit"|"error"

---@class mare.AgentService
local AgentService = {}
---@async
---@param text string
---@param opts? {images?: table[], videos?: table[], attachments?: mare.Attachment[], content?: mare.ContentPart[], system?: string, tools?: string[], messages?: mare.Message[], history_model?: string, source?: string, output_schema?: table, wait?: boolean, expected_session?: {session_id: string, generation: string}}
---@return {text?: string, structured?: any, messages?: mare.Message[], usage?: table, error?: string, error_kind?: string, termination_reason?: mare.AgentTerminationReason, not_sent?: boolean, queued?: boolean, started?: boolean, rejected?: boolean, turn_id?: string}
function AgentService:prompt(text, opts) end
--- Atomically reserve a distinct whole run only for this exact session incarnation.
--- Synchronous admission; never queues or injects text when busy/stale/rejected.
--- started owns a fresh turn_id; agent/start and agent/end carry that ID.
--- Use session:info() for identity. Ephemeral sessions are supported; read-only,
--- unstable, switching, poisoned or persistence-faulted sessions reject admission.
--- Automatic admission is rejected while a cancelled run is settling; a later explicit resume may try again.
---@param text string
---@param expected {session_id: string, generation: string}
---@param opts? {images?: table[], content?: table[], system?: string, tools?: string[], source?: string}
---@return {status: "started"|"busy"|"stale"|"rejected", turn_id?: string, error?: string}
function AgentService:try_prompt(text, expected, opts) end
---@param text string
---@param opts? {images?: table[], videos?: table[], attachments?: mare.Attachment[], content?: mare.ContentPart[], image_markers?: {text:string,offset:integer}[]}
function AgentService:steer(text, opts) end
---@param text string
---@param opts? {images?: table[], videos?: table[], attachments?: mare.Attachment[], content?: mare.ContentPart[], image_markers?: {text:string,offset:integer}[], expected_session?: {session_id: string, generation: string}}
function AgentService:follow_up(text, opts) end
--- Cancel the active run and durably remove queued input. Connected editors receive the full
--- drafts above any newer draft; callers receive the original entries, including attachments.
---@return mare.QueuedInput[]
---@param opts? {keep_inbox?: boolean} cancel work while retaining the durable inbox for send-now
function AgentService:abort(opts) end
--- Cancel the active turn only when it is `turn_id` (Codex `turn/interrupt { turnId }`): a caller
--- holding an older turn's id (a goal round, a scheduled task) never cancels a newer one. Queued
--- input stays; the turn ends interrupted. `false` with the reason when no turn is active or the
--- active one is another.
---@param req {turn_id: string}
---@return boolean cancelled
---@return string? reason
function AgentService:abort_turn(req) end
--- A detached deep snapshot; mutations use edit_queued or move_queued.
---@return {steer: mare.QueuedInput[], follow: mare.QueuedInput[]}
function AgentService:queued() end
---@param id string
---@param text? string nil removes the identified pending item
---@param images? table[]
---@param image_markers? {text:string,offset:integer}[]
---@return boolean changed
function AgentService:edit_queued(id, text, images, image_markers) end
---@param target "steer"|"follow"
function AgentService:move_queued(target) end
--- Prepare one atomic session-owned inbox/message publication; external readers use queued().
---@param inbox table
---@param messages table[]
---@return function publish, function valid, table[] messages
---@param turn_id? string
function AgentService:prepare_commit(inbox, messages, turn_id) end
--- End the running run before its next request with `reason` as its error (not an interrupt);
--- e.g. the compact plugin's thrash guard. Idle: no effect.
---@param reason string
function AgentService:halt(reason) end
---@return boolean
function AgentService:busy() end
---@return mare.Message[]
function AgentService:messages() end
---@param msgs mare.Message[]
---@param opts? {notify?:boolean} notify=false is synchronous and event-free for guarded publication
function AgentService:set_messages(msgs, opts) end
--- Return an opaque provider-owned token for the current session state, synchronously and without mutation.
--- The token must detect provider replacement and mutations of exposed nested state.
---@return any
function AgentService:session_revision() end
--- Return false for a stale or foreign token, synchronously and without mutation or events.
---@param revision any
---@return boolean
function AgentService:check_session_revision(revision) end
--- Atomically install the prepared session state. Must not yield or emit events; validate all
--- inputs and the revision token before mutating state; reject stale or foreign tokens and never
--- leave partial changes if reporting an error.
---@param snapshot {id: string, messages: mare.Message[], tool_states: table, queue?: table, revision: any}
function AgentService:adopt_session(snapshot) end
--- Restore recorded tool call states on resume: `{ [call_id] = {state, side_effect, idempotent} }`.
---@param states table
function AgentService:set_tool_states(states) end
--- Bind the active session id for durable queue persistence.
---@param id string|nil
function AgentService:set_session_id(id) end
--- Restore queued inputs on session resume so they run as follow-ups.
---@param q {steer?: mare.QueuedInput[], follow?: mare.QueuedInput[]}
function AgentService:set_queued(q) end
--- True when the context ends mid-turn and the loop can resume via continue().
---@return boolean
function AgentService:interrupted() end
--- Resume found a request marker without a reply (SPEC §3.6 part four): records `aborted`, counts
--- the attempt (persisted first) and retries with the same request id — TUI automatically after a
--- backoff, other frontends on `continue`; past `request_retries` it stays interrupted.
--- `opts.clean`: the session was closed cleanly after the marker (no crash) — the attempt isn't counted.
---@param rec {request_id: string, attempt: integer}
---@param opts? {clean?: boolean}
function AgentService:set_pending_request(rec, opts) end
--- The interrupted request a resume will retry, if any.
---@return {id: string, attempt: integer}|nil
function AgentService:pending_request() end
---@param msg mare.Message
---@return boolean ok, string? err
function AgentService:append(msg) end
---@param msg table
---@param mode? "next_turn"|"pending"
function AgentService:queue_custom(msg, mode) end
---@async
---@param opts? table
---@return {messages: mare.Message[], error?: string}
function AgentService:continue(opts) end
---@return table
function AgentService:state() end
--- The persistence fault (SPEC §3.6 part four): the failed session write's error, nil once
--- the missing records were written again.
---@return string|nil
function AgentService:persist_error() end

--- notify(text, {wake}): a notification for the model (e.g. a finished background job). While
--- busy it joins the next step; when idle and wake = true it starts a new turn.
---@param text string
---@param opts? {wake?: boolean}
function AgentService:notify(text, opts) end

--- Synchronously capture detached state without yielding, queueing or persisting partials.
--- request retains the most recent prepared system/model/params/tools until history is replaced.
--- source_message_count locates subsequent committed messages beyond its projected prefix.
--- Structured messages keep tool arguments/results and visible reasoning. Streaming includes
--- only visible text/thinking and partial tool arguments. No hidden reasoning or signatures.
--- running_tools output_tail is capped at 200 lines / 16 KiB. extra contains plugin-owned
--- registered snapshots; callbacks are synchronous JSON-only, detached, and may return nil.
---@return mare.AgentActivity
function AgentService:activity() end
--- Register a namespaced model-step participant. Before each model request, `prepare` stages
--- JSON data only; one cancel-aware journal record commits all participants of the step. With
--- `output = "transaction"`, `prepare` returns `{state, disclosures}`: 1..16 `{source, text}` or
--- `{source, content}` (text blocks) items committed with the state as model-visible notification
--- messages carrying `context_disclosure = {namespace, source, metadata?, state, step_id}`.
--- `failure_policy` "required" (default) fails the step on an error; "defer" logs and continues.
--- Removed with the returned function or when the caller is disposed.
---@param name string
---@param prepare fun(previous: any, step: {id: string, turn_id: string, step: integer, cancel: mare.Token, messages: mare.Message[]}): any
---@param opts? {failure_policy?: "required"|"defer", output?: "state"|"transaction"}
---@return fun() remove
function AgentService:step_participant(name, prepare, opts) end
--- A detached JSON snapshot of the last committed participant state, restored per session.
---@param name string
---@return any
function AgentService:step_state(name) end
--- The frozen candidate of the active step (`step_id` from agent/turn-start), or the committed
--- state when `step_id` is absent; an unknown or inactive step_id returns nil, error.
---@param name string
---@param step_id? string
---@return any, string? error
function AgentService:step_preview(name, step_id) end
--- Register a namespaced synchronous JSON snapshot provider, owned by the caller ctx.
--- Duplicate names fail. Returning nil omits that provider. Unload automatically unregisters.
--- Providers must not yield; failures (including cycles/non-JSON data) go to extra_errors.
---@param namespace string nonempty identifier, at most 128 bytes
---@param snapshot_fn fun(): any
---@return fun() unregister
function AgentService:register_activity(namespace, snapshot_fn) end

mare.activity = {}
--- Synchronously invoke a provider and return its isolated JSON value; raises on yield,
--- cycles, non-JSON values or resource limits. Used by activity registries, public to any plugin.
---@param provider fun(): any
---@return any
function mare.activity.capture(provider) end

---@class mare.AgentActivity
---@field version integer currently 1
---@field busy boolean
---@field session_id? string
---@field turn_id? string
---@field messages mare.Message[]
---@field request? {system: string, source_message_count: integer, messages: mare.Message[], tools: table[], model?: string, params: table}
---@field streaming {type: "text"|"thinking"|"tool_call", text?: string, id?: string, name?: string, raw_arguments?: string}[]
---@field running_tools {call: table, output_tail: string}[]
---@field extra table<string, any>
---@field extra_errors table<string, string>

---@class mare.JobInfo
---@field id string "<kind>-<16 hex>"
---@field kind string
---@field description string|nil
---@field label string short display label (label > description > kind)
---@field owner string
---@field status "running"|"completed"|"failed"|"killed"|"interrupted"
---@field code integer|nil
---@field background boolean
---@field started integer epoch ms
---@field ended integer|nil
---@field handle mare.Job|table

--- The built-in permissions plugin (SPEC §5.9). Presets read-only / auto / full-access; "custom"
--- when the session's sandbox matches no preset. Emits `permission/changed {preset, label, partial?}` (`partial = true`, label "PARTIAL": the sandbox restricts the network but the backend can not and that was accepted — Windows default tier without `mare sandbox setup`).
---@class mare.PermissionProfile
---@field read? string[] exact readable paths
---@field write? string[] existing physical writable directories; never implicitly widened to parents
---@field network? boolean|string[]

---@class mare.PermissionsService
local PermissionsService = {}
--- Request structured permissions through the ordinary tool policy/approval/execution chain.
---@param profile mare.PermissionProfile
---@param opts {justification: string, scope?: "turn"|"session", id?: string, cancel?: mare.Token, approve?: function, on_state?: function}
---@return table result, table? frozen_call
function PermissionsService:request(profile, opts) end
--- Detached snapshot of this turn's and session's grants.
---@return mare.PermissionProfile
function PermissionsService:grants() end
--- Describe the frozen call's structured permission request without granting it.
---@param call table
---@param expected? string immutable approval binding
---@return mare.PermissionProfile|nil, "turn"|"session"|nil
function PermissionsService:describe_request(call, expected) end
--- Intersect approval constraints with the frozen request and current policy.
--- A changed binding raises an error. Returns nil without a pending request.
--- The resulting receipt records policy revision/generation for commit_request to recheck.
---@param call table
---@param constraints? mare.PermissionProfile[]
---@param scope? "turn"|"session"
---@param expected? string immutable approval binding
---@return mare.PermissionProfile|nil, table|nil sandbox, "turn"|"session"|nil
function PermissionsService:resolve_request(call, constraints, scope, expected) end
--- Recheck and commit the previously resolved request immediately before execution.
---@param call table
---@return boolean|nil current false when stale; nil when no structured grant is pending
function PermissionsService:commit_request(call) end

---@return "off"|"read-only"|"auto"|"full-access"|"custom" sandbox preset ("off" when the host policy is unavailable)
function PermissionsService:preset() end
--- Switch preset (`confirm` asks before the first switch to full access).
---@param name "read-only"|"auto"|"full-access"|"yolo"
---@param opts? {confirm?: boolean}
---@return string|nil preset, string? err
function PermissionsService:set(name, opts) end
---@return string[]
function PermissionsService:presets() end
--- Effective rules: init.lua `rules`, persisted ("always allow") and session rules.
---@return table[]
function PermissionsService:rules() end
--- The vote this plugin casts for a call (for UIs and tests).
---@param call table
---@param info? {side_effect?: string, unconfined?: boolean}
---@return {decision: "allow"|"ask"|"deny", reason?: string, sandbox?: any, amendment?: table}
function PermissionsService:check(call, info) end
--- What the configured and remembered rules alone decide about a call (this agent's
--- session-only rules aside): the host escalates a sub-agent sharing this configuration by it.
---@param call table
---@param info? {side_effect?: string, unconfined?: boolean}
---@return {decision: "allow", sandbox: any}|{decision: "deny", reason?: string}|nil
function PermissionsService:rule_verdict(call, info) end
--- A preset's description (built-in or added through the `presets` option).
---@param name string
---@return {label: string, desc: string, like: "read-only"|"auto"|"full-access", level: string}|nil
function PermissionsService:describe(name) end
--- Add a rule source owned by the calling plugin (removed when it is disposed).
---@param rules table[] rules in the permissions.json format
function PermissionsService:add_rules(rules) end
---@return integer
function PermissionsService:policy_revision() end
---@return boolean
function PermissionsService:is_partial() end

---@class mare.JobsService
local JobsService = {}
---@param spec {kind?: string, description?: string, cmd: string, args?: string[], cwd?: string, env?: table, spill?: string, sandbox?: table, owner?: string, background?: boolean}
---@return mare.JobInfo|nil, string? err
function JobsService:start(spec) end
--- Track anything with the mare.Job interface (sub-agents, terminals) as a job.
---@param spec {kind: string, description?: string, handle: table, owner?: string, background?: boolean}
---@return mare.JobInfo
function JobsService:track(spec) end
---@param id string
---@param owner? string
---@return mare.JobInfo|nil
function JobsService:get(id, owner) end
---@param owner? string
---@return mare.JobInfo[]
function JobsService:list(owner) end
---@param id string
function JobsService:background(id) end
---@param id string
---@param reason? string
---@param opts? {silent?: boolean}
---@return boolean
function JobsService:kill(id, reason, opts) end
--- New output with a trailing "[status: ...]" line (consumes it).
---@param id string
---@return string|nil
function JobsService:read(id) end

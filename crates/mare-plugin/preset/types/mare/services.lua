---@meta _
-- LuaLS definitions: the built-in services (ctx.<name>), ctx itself and the plugin definition (entry: types/mare.lua)

-- ---------------------------------------------------------------------------
-- built-in services (ctx.<name>). Through ctx the caller ctx is bound automatically:
-- call as ctx.tools:register(...). Implementations receive (impl, caller, ...).
-- ---------------------------------------------------------------------------

---@class mare.Model
---@field id string
---@field ref string "provider/id"
---@field provider string
---@field name? string
---@field context_window? integer measured input limit
---@field max_output? integer
---@field reasoning? boolean
---@field efforts? string[]
---@field cost? {input?: number, output?: number, cache_read?: number, cache_write?: number} USD per million tokens
---@field edit_tool? "apply_patch"|"replace"
---@field reasoning_summary? boolean accepts `reasoning.summary` (OpenAI Responses)
---@field verbosity? "low"|"medium"|"high" default `text.verbosity`; omitted when nil
---@field truncation? {mode: "tokens"|"bytes", limit: integer} tool-output budget (Codex truncation_policy)
---@field images? boolean false: the model takes no images — they become "Attachment: <path>" text (SPEC §5.3.1)
--- a provider with several routes: the catalogue's route for this model (llm/routes layer 3)
---@field route? "responses"|"anthropic"|"chat"|"google"|string
--- models.dev's wire protocol for a listed model (llm/routes layer 4, when the provider uses it)
---@field protocol? "responses"|"messages"|"chat-completions"|"generate-content"
--- Anthropic route: replay thinking without a signature within the current tool loop (overrides
--- the route's setting)
---@field replay_unsigned_thinking? boolean

---@class mare.Message
---@field role "user"|"assistant"|"tool_result"
---@field content table[]
---@field usage? {input?: integer, output?: integer, cache_read?: integer, cache_write?: integer}
--- `paused`: Anthropic pause_turn (the turn is sent back as it is, no user message); `filtered`:
--- refusal / content filter (never retried); `other`: a stop reason mare doesn't know (`raw_stop_reason`)
---@field stop_reason? "stop"|"tool_use"|"length"|"error"|"aborted"|"paused"|"filtered"|"other"
--- set with stop_reason "error": aborted|context_overflow|quota|usage_limit|invalid|auth|refusal|
--- malformed_response|payload_too_large|retry_delay_too_long|crash_limit|rate_limit|overloaded|server|
--- transport|stream_closed (SPEC §8.1 part one)
---@field error_kind? string
---@field tool_call_id? string
---@field tool_name? string
---@field is_error? boolean
--- assistant messages of a provider with several routes: the route it came over (thinking from
--- another route is not replayed)
---@field route? string

---@class mare.Provider
---@field name string
---@field models? mare.Model[]
---@field default_model? string
---@field stream fun(req: table, sink: fun(ev: table)): mare.Message
---@field login? async fun()
---@field login_label? string
---@field is_configured? fun(): boolean
--- Called in request/prepare for the selected model before a prompt's first request (e.g. refresh
--- a token about to expire; SPEC §3.6 part six). Raising refuses the prompt ("not sent: model
--- <ref>: <message>"; kind "auth" adds how to log in again); an error with `retryable = true`
--- (a temporary failure: network, 429, 5xx; optional `retry_after_ms`) is tried again up to 2
--- times within a few seconds (Esc cancels the wait), then the prompt goes on.
---@field prepare? async fun(model: mare.Model, opts: {cancel?: any})
--- tool call id rules of this API: ids are sanitized to [A-Za-z0-9_-] and cut to `max` (made
--- unique) before every request (SPEC §5.3.1, Kimi tool-call-id.ts)
---@field tool_id_policy? {max?: integer}
--- Errors: error({message=, kind=, status=, code=, retry_after_ms=, should_retry=}) — `kind` from
--- the shared vocabulary (see mare.Message.error_kind); `llm:http_error` builds it from a response.
--- The end signal is the provider's job: a stream that ends without it raises kind "stream_closed".
--- Provider-side compaction (SPEC §5.5.1, e.g. OpenAI /responses/compact): returns the replacement
--- history as provider-native items, replayed by the provider's own message conversion.
---@field compact? fun(req: {model: mare.Model, system: string, tools: table[], messages: mare.Message[], session_id?: string, cancel?: any}): ({items: table[], model: string}|nil), string|nil
--- the wire route its requests take (model parameters map to fields per route); with `routes`,
--- the default route
---@field route? "responses"|"anthropic"|"chat"|"google"|string
--- per-model routes (llm/routes, SPEC §5.1): the configured route names; a model's route comes
--- from mare.model{route=}, `model_routes`, the catalogue, models.dev (`models_dev_routes`), `route`
---@field routes? table<string, boolean>
---@field model_routes? table<string, string> glob over model ids (or provider/id) → route; longest wins
---@field models_dev_routes? boolean take a listed model's route from its models.dev protocol
--- why this model can't be sent now (e.g. its route's wire plugin is disabled), or nil; the
--- readiness contract refuses the prompt with it
---@field unavailable_for? fun(model: mare.Model): string|nil

---@class mare.LlmService
---@field EFFORTS string[]
local LlmService = {}
---@param p mare.Provider
function LlmService:register_provider(p) end
---@return mare.Provider[]
function LlmService:providers() end
---@param name string
---@return mare.Provider|nil
function LlmService:provider(name) end
---@return mare.Model[]
function LlmService:models() end
---@param ref string
---@return mare.Model|nil
function LlmService:resolve(ref) end
---@return mare.Model|nil
function LlmService:current() end
---@param ref string
---@return mare.Model
function LlmService:set_model(ref) end
---@return string|nil effort clamped to the current model
function LlmService:effort() end
---@return string
function LlmService:raw_effort() end
---@param effort string
function LlmService:set_effort(effort) end
---@param model mare.Model
---@param effort? string
---@return string|nil
function LlmService:clamp_effort(model, effort) end
--- Every effort value defined for the model (built-in levels plus options rules add).
---@param model? mare.Model
---@return string[]|nil
function LlmService:effort_options(model) end

--- Model parameters (SPEC §3.3.2 模型参数; engine in plugins/lua/llm/params.lua).
--- A plugin's parameters and wire mappings (provider layer, or "user" for its own config);
--- dropped when the plugin is disposed.
---@param rule mare.ParamRule|{when?: fun(model: mare.Model): boolean, where?: string}
---@param layer? "provider"|"user"
function LlmService:define_params(rule, layer) end
--- The model's parameter definitions in order ({id, name, type, list = offered values, options,
--- default, cycleable, statusline, visible, tooltip}).
---@param model? mare.Model
---@return table[]
function LlmService:param_list(model) end
--- Every parameter's value by layer and the unsupported-option policy.
---@param model? mare.Model
---@param opts? {request?: table<string, any>, only?: table<string, boolean>}
---@return {params: table<string, any>, sources: table<string, {layer: string, where?: string}>, wanted: table<string, any>, notes: table[], error?: string, route?: string}
function LlmService:resolve_params(model, opts) end
--- Writes the request's parameters into wire.body / wire.headers (providers, while building a request).
---@param req table {model, effort?, params?}
---@param wire {body: table, headers?: table}
---@param route string
---@param opts? {only?: table<string, boolean>, ctx?: table}
function LlmService:apply_params(req, wire, route, opts) end
--- Sets a parameter of the current model for this session (remembered in state.json
--- `model_params` unless opts.save == false); an option it doesn't offer becomes the nearest.
---@param name string
---@param value any
---@param opts? {save?: boolean}
---@return any|nil used, string|nil err
function LlmService:set_param(name, value, opts) end
--- The next offered option of a `cycleable` parameter (dir +1 / -1, wrapping).
---@return any|nil value, string|nil err
function LlmService:cycle_param(name, dir) end
--- The effective parameters of a model: value, source layer, the exact wire fields, options.
---@param ref? string|mare.Model
function LlmService:explain_params(ref) end
---@param ref? string|mare.Model
---@return string[]
function LlmService:explain_lines(ref) end
--- The route a model's requests take and the layer that chose it ("mare.model",
--- `model_routes "<glob>"`, "built-in catalogue", "models.dev (<protocol>)", "provider default",
--- or "provider" for a provider with one route).
---@param model? mare.Model
---@return string|nil route, string|nil source
function LlmService:route_of(model) end
--- Registers a wire format another provider can route models over ("openai-responses",
--- "anthropic-messages"); dropped when the plugin is disposed. `stream(endpoint, req, sink)`:
--- endpoint = {provider, label, url, headers, key?, auth? = "x-api-key"|"bearer",
--- session_header?, drop_fields?, custom_tools?, transport?, replay_unsigned_thinking?}.
--- `describe` tells others how to use it without knowing its plugin: `route` makes that params
--- route known (init.lua `mare.params` rules may map it), `path` is appended to a gateway
--- route's address, `auth` lists the key styles it sends (the default first). Declare the name
--- in the plugin's definition too (`wires = { name }`).
---@param name string
---@param stream fun(endpoint: table, req: table, sink: fun(ev: table)): mare.Message
---@param describe? mare.WireDescribe
function LlmService:register_wire(name, stream, describe) end
--- The registered wire `name` and the plugin that registered it, or nil.
---@param name string
---@return (fun(endpoint: table, req: table, sink: fun(ev: table)): mare.Message)|nil, string|nil
function LlmService:wire(name) end
--- The registered wire's `describe` (a copy), or nil when no plugin registers it now.
---@param name string
---@return mare.WireDescribe|nil
function LlmService:describe_wire(name) end
--- The plugin of wire `name`: the one that registered it, else the first whose definition
--- declares it (`wires = { name }`, also while that plugin is off or failed), or nil.
---@param name string
---@return string|nil
function LlmService:wire_owner(name) end
--- Remembers a parameter value for a model (state.json `model_params`; effort also in the
--- older `model_efforts`). Never from a child process.
function LlmService:remember_param(ref, name, value) end
--- Records an adjustment (shown in /profile, event `llm/params-adjusted`).
---@param model mare.Model
---@param note {param: string, from: any, to: any, kind: string}
function LlmService:note_param(model, note) end
--- Recent adjustments (clamped / passed as is / on a model switch), oldest first.
---@return {at_ms: number, model: string, param: string, from: any, to: any, kind: string}[]
function LlmService:params_log() end
--- What a sub-agent on `model_ref` starts with in its agent layer (mare-host asks at
--- `mare.agent.spawn`; the spawn's `effort` and `params` go on top): this session's resolved
--- values when it is the current model, nil for another model (that one uses its remembered
--- values or defaults).
---@param model_ref? string
---@return table<string, any>|nil
function LlmService:spawn_params(model_ref) end
---@async
--- Retries per SPEC §8.1 (shared classifier; Retry-After over `retry_after_max_ms` fails at once;
--- overloaded at most `overloaded_retries`; ±10% jitter; transport retries on a fresh connection);
--- every provider gets an idle watchdog (`stream_idle_timeout_ms` × effort: high ×2, xhigh ×3, max ×4)
--- and the same budget for response headers; SSE lines / events over `sse_max_line_bytes` /
--- `sse_max_event_bytes` (16 MiB each) are a malformed_response. The provider sees a converted copy of the history
--- (SPEC §5.3.1); a request that crashed mare `crash_limit` times is refused (error_kind crash_limit).
--- `no_fallback`: never answer with `fallback_models` (the agent sets it during a persistence
--- fault, SPEC §3.6 part four); `purpose`: reported with `llm/usage` ("agent" for the
--- conversation's own requests, "compact", "title", …; default "other").
---@param req {model?: mare.Model, system?: string, messages: mare.Message[], tools?: table[], effort?: string, cancel?: mare.Token, cache?: boolean, session_id?: string, no_fallback?: boolean, purpose?: string}
---@param sink? fun(ev: table)
---@return mare.Message
function LlmService:stream(req, sink) end
--- The shared error classifier (SPEC §8.1, after pi utils/retry.ts): user cancel → non-retryable
--- limits → retryable → context overflow.
---@param err any provider error table or message
---@param cancelled? boolean
---@return string kind, boolean retryable
function LlmService:classify(err, cancelled) end
--- An error table for a non-2xx provider response: message/code/type, Retry-After (seconds, HTTP
--- date, retry-after-ms), x-should-retry, context overflow, 413 body too large, 401/403 auth.
---@param label string e.g. "Anthropic"
---@param resp mare.Response
---@param opts? {overflow?: fun(msg: string, code?: string): boolean, image_limit?: fun(msg: string, code?: string): boolean, map?: fun(err: table, api_err: table, body: any)}
---@return table
function LlmService:http_error(label, resp, opts) end
--- Close a provider response now (its connection is released at once, not at GC); a response
--- without `close` (a transport plugin's) is left alone.
---@param resp any
function LlmService:close_response(resp) end
--- Run `fn(resp)` and close the response on every exit (end, error, cancel); errors re-raised.
---@generic T
---@param resp any
---@param fn fun(resp: any): T
---@return T
function LlmService:with_response(resp, fn) end
--- A provider's mid-stream error event as an error table classified like an HTTP error: `code`,
--- `type`, `status` go through the same mapping (overflow, quota, rate limit, overloaded, auth).
---@param label string
---@param e {message?: string, code?: any, type?: string, status?: any}
---@param opts? {overflow?: fun(msg: string, code?: string): boolean, map?: fun(err: table, api_err: table)}
---@return table
function LlmService:stream_error(label, e, opts) end
--- The history as the target model will see it (never written back): other models' thinking → text
--- (no signatures), tool ids normalized, calls to tools no longer offered → text, images → paths
--- when the model takes none.
---@param messages mare.Message[]
---@param model mare.Model
---@param tools? table[]
---@param policy? {max?: integer}
---@return mare.Message[]
function LlmService:transform_messages(messages, model, tools, policy) end
--- The crash-guard key of a request (session, model, tail of the history).
---@param req table
---@return string
function LlmService:fingerprint(req) end
--- Drop the cached key of a key helper (`api_key = {cmd=...}`): the next call runs it again.
---@param provider string
function LlmService:invalidate_api_key(provider) end
---@async
---@return mare.Message
function LlmService:complete(req) end
--- Whether compact_remote can work for `model` (default: the current model): its provider has a
--- compaction endpoint and the model doesn't set `remote_compact = false`.
---@param model? mare.Model
---@return boolean
function LlmService:supports_remote_compact(model) end
--- Provider-side compaction; nil, err, kind when it failed: kind "unsupported" / "server" /
--- "transport" / "invalid" allow a local fallback, "cancelled" / "policy" stop the compaction.
---@async
---@param req {model?: mare.Model, system: string, tools: table[], messages: mare.Message[], session_id?: string, cancel?: any}
---@return {items: table[], model: string, provider: string}|nil, string|nil err, string|nil kind
function LlmService:compact_remote(req) end
---@param msg mare.Message
---@return string
function LlmService:text_of(msg) end
---@param key string
---@return any
function LlmService:auth_get(key) end
---@param key string
---@param value any
function LlmService:auth_set(key, value) end
--- Run a provider's login (`io`: say/ask/choose/key/method; defaults to the TUI), then refresh
--- its model list. SPEC §3.3.2.
---@async
---@param provider string
---@param io? {say?: fun(text: string), ask?: fun(title: string, opts?: table): string|nil, choose?: fun(title: string, items: table[]): integer|nil, key?: string, method?: "chatgpt"|"device"|"api_key"|"auto"}
function LlmService:login(provider, io) end
--- Remove every stored credential of a provider (its `auth_keys`), revoking tokens first.
---@async
---@param provider string
---@return {removed: string[], warnings: string[], kept: string[]}
function LlmService:logout(provider) end
--- Providers with something stored in auth.json.
---@return string[]
function LlmService:logged_in() end
--- Every credential present for a provider, the one in use first (never the secret).
---@return {source: string, kind: "oauth"|"api_key"|"command", account?: string, expires?: number, active: boolean}[]
function LlmService:credential_sources(provider) end
--- One line per provider (method, masked account, OAuth expiry) plus warnings for overridden sources.
---@return {text: string, provider: string, logged_in?: boolean, warning?: boolean}[]
function LlmService:status_lines() end
--- Some provider has a usable credential (or the current model needs none).
---@return boolean
function LlmService:has_credentials() end
--- What an alias (`mare.model{ alias = ... }`, built-in `sonnet` / `opus` / `haiku`) points at.
---@return string|nil
function LlmService:alias_target(name) end
--- Refresh model lists (merged with models.dev metadata).
---@async
---@param opts? {name?: string, force?: boolean, configured?: boolean, min_age_ms?: number, on_open?: boolean}
---@return table<string, integer|string>
function LlmService:refresh_catalog(opts) end
---@async
---@param provider string
---@param env_names? string[]
---@return string|nil
function LlmService:api_key(provider, env_names) end
---@return boolean
function LlmService:has_api_key(provider, env_names) end
---@param provider string
---@param default? string
---@return string|nil
function LlmService:base_url(provider, default) end

---@class mare.ToolResult
---@field content string|table[]
---@field is_error? boolean
---@field details? table
---@field display? mare.Node
---@field max_line_chars? integer
---@field no_truncate? boolean
---@field error_code? "tool_timeout"|string set by the tools service (e.g. the call hit its timeout)
---@field cancelled? boolean the call was cancelled (Esc, or its plugin was reloaded)

---@class mare.ToolsService
local ToolsService = {}
---@param name string
---@param def mare.ToolDef
function ToolsService:register(name, def) end
---@param def mare.CommandTool
function ToolsService:command(def) end
---@param name string
---@return mare.ToolDef|nil
function ToolsService:get(name) end
---@return mare.ToolDef[]
function ToolsService:list() end
---@param model? mare.Model
---@param names? string[]
---@return table[]
function ToolsService:definitions(model, names) end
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
---@param opts? {cancel?: mare.Token, on_update?: fun(partial: table), sandbox?: any, on_state?: fun(call: table, state: "prepared"|"started", info: table): boolean?, string?, approve?: fun(call: table, info: table, verdict: table): table}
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
---@param cur table result of fs_guard
---@param tool string
---@return boolean|nil ok, string|nil err
function ToolsService:fs_commit(path, content, cur, tool) end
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

---@class mare.AgentService
local AgentService = {}
---@async
---@param text string
---@param opts? {images?: table[], system?: string, tools?: string[], messages?: mare.Message[]}
---@return {text: string, messages: mare.Message[], usage: table, error?: string}
function AgentService:prompt(text, opts) end
---@param text string
---@param opts? {images?: table[]}
function AgentService:steer(text, opts) end
---@param text string
function AgentService:follow_up(text) end
function AgentService:abort() end
---@return boolean
function AgentService:busy() end
---@return mare.Message[]
function AgentService:messages() end
---@param msgs mare.Message[]
function AgentService:set_messages(msgs) end
--- Restore recorded tool call states on resume: `{ [call_id] = {state, side_effect, idempotent} }`.
---@param states table
function AgentService:set_tool_states(states) end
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
function AgentService:append(msg) end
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
---@class mare.PermissionsService
local PermissionsService = {}
---@return "read-only"|"auto"|"full-access"|"custom"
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

---@class mare.SessionService
local SessionService = {}
--- A plugin's own record ({type="custom", kind, data}); outside the message tree.
---@param kind string
---@param data table
---@return boolean|nil, string? err
function SessionService:record(kind, data) end
---@param kind string
---@return table[]
function SessionService:records(kind) end
--- Switch this session's sandbox policy: logged in the session, effective from the next call,
--- restored on resume (emits `sandbox/changed {policy}`).
---@param spec mare.SandboxSpec|nil
---@return mare.SandboxPolicy|nil
function SessionService:set_sandbox_mode(spec) end
--- `ephemeral`: `--no-session` — nothing is persisted, no resume, no crash recovery (SPEC §5.1)
--- `readonly`: a read-only view; `unstable`: its end still moved on the re-read (SPEC §3.6)
--- `planned`: where the file is or will be (fixed per session, before the first message);
--- `resume_error`: why -c / --resume found nothing at startup (headless exits 1 on it)
--- `crashed`: the run that last wrote this resumed session never closed it cleanly (no
--- `{type="state", state="closed"}` after its last "running" marker, SPEC §3.6 part four)
---@return {id: string, path?: string, planned?: string, name?: string, leaf?: string, count: integer, ephemeral?: boolean, readonly?: boolean, unstable?: boolean, resume_error?: string, crashed?: boolean}
function SessionService:info() end
--- Whether the session store can be used now (the commands' "session" availability): false
--- under `--no-session`, in a child agent and during a persistence fault, with the reason
--- ("without a saved session (--no-session)", "in a child agent", ...).
---@return boolean available
---@return string|nil why
function SessionService:available() end
--- A sub-session (e.g. a sub-agent conversation): `<session dir>/agents/<run_id>/<seq>-<label>.jsonl`
--- in the normal session format, locked for writing like any session. The header records
--- `parent_session`, `run_id`, `label`, `meta`; then `{type="state", state="running"}`, and
--- "closed" when the handle closes (the agents list reads running / done / crashed from them).
--- Closed when the caller is disposed. `meta` the agents list reads: `phase`, `task`, `type`.
---@param spec {run_id: string, seq?: integer, label?: string, meta?: table}
---@return {path: string, id: string, append: fun(entry: table, opts?: {sync?: boolean}), close: fun()}
function SessionService:child(spec) end
--- Sub-session files, newest run first.
---@param run_id? string
---@return {path: string, run_id: string, name: string}[]
function SessionService:children(run_id) end
--- The shortest prefix (8+ characters) of a session id no other session in the index shares,
--- like git's short hashes: what `-r <id>` and `/resume <id>` resolve back.
---@param id string
---@return string
function SessionService:short_id(id) end
--- Open any session file — including one still being written — in the transcript view;
--- refreshed live while open.
---@param path string
---@param title? string
---@param opts? {keys?: {action: string|string[], label: string}[]} the header's own keys (`ui.transcript`)
function SessionService:open_transcript(path, title, opts) end
---@return table[]
function SessionService:entries() end
---@param leaf? string
---@return table[]
function SessionService:path_to(leaf) end
--- The id of the entry the session continues from (nil before the first message).
---@return string|nil
function SessionService:leaf() end
---@async
---@param path string
function SessionService:load(path) end
function SessionService:new() end
--- Move the leaf to an entry of this session (nil: before the first message). Moves only once
--- the move is written; an unknown id is an error.
---@param id string|nil
---@return table[]|nil context, string? err
function SessionService:set_leaf(id) end
--- Written before it takes effect (kept for the first write when there's no file yet).
---@param name string
---@return boolean|nil ok, string? err
function SessionService:set_name(name) end
--- New session with the path before `before_id` (or the whole current path with `keep_all`),
--- with the copied entries' labels, prunes, model record and the sandbox mode. `opts.id` /
--- `opts.name`: the new session's id and name (--fork-session --session-id / --name).
---@param before_id? string
---@param keep_all? boolean
---@param opts? {id?: string, name?: string}
function SessionService:fork(before_id, keep_all, opts) end
--- Move back to `before` (an entry id; false/nil = the start), put `text` in the input unless a
--- draft is there, and with `summarize` carry a summary of what was left onto the new position
--- (/rewind "files and conversation" / "summarize from here"). Refused while a turn runs.
---@param before string|false|nil
---@param opts? {text?: string, summarize?: boolean}
---@return boolean|nil ok, string? err
function SessionService:rewind_conversation(before, opts) end
---@param all? boolean
---@return table[]
function SessionService:list(all) end

--- `status` service (built-in `status` plugin, SPEC §5.10): the unified agent state. Replaceable
--- as a whole; a replacement provides the same method.
---@class mare.StatusService
local StatusService = {}
--- The current state.
---@return mare.Status
function StatusService:get() end

---@class mare.ContextService
local ContextService = {}
---@param def mare.PromptSection
function ContextService:section(def) end
--- Hide a section by name in every scope (global and agent-specific) until the caller is
--- disposed; sections registered under that name later stay hidden too.
---@param name string
function ContextService:remove(name) end
--- A `{{name}}` for interpolated sections (name: ^[a-z][a-z0-9_]*$), withdrawn when the caller is
--- disposed; registered twice is an error. Built in: model, provider, cwd, os, shell.
---@param name string
---@param fn fun(info: {agent?: string, model?: table, scope: string}): any
function ContextService:variable(name, fn) end
--- The assembled prompt (cached per model and agent); raises when it can't be built.
--- `agent` defaults to this VM's own (a sub-agent's label, nil in the main session).
---@param model? mare.Model
---@param agent? string
---@return string
function ContextService:system_prompt(model, agent) end
--- "system prompt replaced by <source> — …" while SYSTEM.md or the `system` option replaces the
--- whole default prompt (no sandbox or untrusted-content section is sent), else nil.
---@return string?
function ContextService:replaced() end
---@return {path: string, content: string}[]
function ContextService:files() end
---@return {name: string, description: string, path: string}[]
function ContextService:skills() end
--- Prompt templates (`<config dir>/prompts/*.md`, plus `.mare/prompts/*.md` in a trusted
--- project; option `prompt_dirs`), each registered as `/name` unless a command with that name
--- exists (pi prompt-templates.md).
---@return {name: string, path: string}[]
function ContextService:templates() end
--- Fill a template: `$1`…, `$@` / `$ARGUMENTS`, `${1:-default}`, `${@:-default}`, `${@:N}`,
--- `${@:N:L}`; `args` is split shell-style.
---@param body string
---@param args? string
---@return string
function ContextService:expand_template(body, args) end
function ContextService:invalidate() end

---@alias mare.CommandAvailability "always"|"idle"|"session"|"main"

---@class mare.CommandsService
local CommandsService = {}
---@param name string
---@param def {description?: string, run: fun(args: string), complete?: fun(prefix: string): table[], local_only?: boolean, availability?: mare.CommandAvailability|mare.CommandAvailability[], args?: string, auto_execute?: boolean}
---`availability` (Codex `available_during_task`, Kimi idle-only): one condition or a list, all of which must hold (default "always"):
---"idle" refuses the command while a turn runs; "session" needs the session store (refused under `--no-session`, in a child agent
---and while session writes are failing — the built-in /resume /retry /undo /fork /clone /label /continue /tree); "main" refuses it
---in a child agent. A refused command shows a notice ("/resume isn't available without a saved session (--no-session)") and is
---dimmed in completion. Arguments arrive trimmed
---`local_only`: only from the terminal UI's own input (e.g. /lua); RPC `command.run` and peer connections refuse it
function CommandsService:register(name, def) end
---@param line string
---@return boolean local_only
function CommandsService:local_only(line) end
--- Register an alias: `/name` runs `/target`; aliases are hidden from /help listings and completion.
---@param name string
---@param target string
function CommandsService:alias(name, target) end
---@param line string "/name args"
---@return boolean handled
function CommandsService:run(line) end
---@return table[]
function CommandsService:list() end

--- Staged compaction (SPEC §5.5.1): stages from `stages` (default prune, offload, remote, local),
--- re-measured after each; auto runs stop once below the threshold, manual / overflow runs stop
--- after the first summary stage that succeeds; a cancel, policy refusal or persistence failure
--- stops at once. The local summary is incremental (previous summary + newer messages); a request
--- that is still too long drops the oldest tool call/result units (recorded, never the previous
--- summary). Threshold: min(0.8 × window, window − output reserve − headroom_tokens); a model whose
--- budget is ≤ 0 is a configuration error (run returns it).
---@class mare.CompactService
local CompactService = {}
---@async
---@param instructions? string extra focus for the summary
--- With `summarize_only`, summarize the given messages without changing the live context; the
--- result includes the number of oldest protocol units dropped to fit the summary budget.
---@param opts? {cancel?: any, reason?: "auto"|"overflow"|"manual", summarize_only?: boolean, messages?: table[]}
---@return boolean|string|nil result, string|{dropped: integer}|nil details, string|nil kind
function CompactService:run(instructions, opts) end
--- Add a stage or replace a built-in one (removed when the calling plugin is disposed). The order
--- comes from the `stages` option. `fn(state) -> changed, reason`; `opts.summary`: counts as a
--- summary stage (manual / overflow runs stop after it); set `state.stop = reason` to end the run.
---@param name string
---@param fn async fun(state: table): boolean, string|nil
---@param opts? {summary?: boolean}
function CompactService:register_stage(name, fn, opts) end
--- Current usage: the larger of the local estimate and the provider-reported usage while that still
--- belongs to the current context version.
---@return integer
function CompactService:measure() end
--- Tokens at which auto compaction triggers for `model` (default: the current model); nil when
--- `auto` is off or the model's budgets are invalid.
---@param model? mare.Model
---@return integer|nil
function CompactService:threshold(model) end
function CompactService:abort() end
--- The offload stage on its own, for a provider's `image_limit` error (SPEC §5.5.1): images older
--- than the most recent `opts.keep` (default `offload_keep_images`; 0 = every image) become
--- attachment files, persisted like the stage. Returns how many were offloaded (0 = none left).
---@param opts? {keep?: integer}
---@return integer|nil count, string|nil err
function CompactService:offload_images(opts) end

---@class mare.UsageService
local UsageService = {}
--- The session's totals: reset by a new session, recounted from the session file on resume.
---@return {input: integer, output: integer, cache_read: integer, cache_write: integer, cost: number, requests: integer, subscription_requests: integer, side_requests: integer}
function UsageService:totals() end
---@return integer
function UsageService:context_tokens() end
--- "$0.1234", "subscription, not billed", or both when the session mixes them.
---@return string
function UsageService:cost_text() end
--- Latest subscription quota per provider (the `llm/rate-limits` event).
---@return table<string, {primary?: {used_percent: number, window_minutes?: number, reset_at?: number}, secondary?: table, credits?: string, reached?: string, at: number}>
function UsageService:rate_limits() end

---@class mare.UiService
local UiService = {}
---@param id string
--- `render(width, max_height)`: max_height = rows the widget area may currently use.
---@param def {slot?: "above-editor"|"below-editor", order?: integer, render: fun(width: integer, max_height: integer): mare.Node}
function UiService:widget(id, def) end
---@param id string
---@param def {align?: "left"|"right", order?: integer, render: fun(width: integer): mare.Node}
function UiService:status(id, def) end
---@param id string
function UiService:invalidate(id) end
---@param key string
---@param fn fun()
---@param desc? string
function UiService:key(key, fn, desc) end
--- A named key action (`mare.keymap.action`), removed when the plugin is disposed.
---@param name string
---@param fn fun(ev: {key?: string, mode?: mare.KeyMode}): boolean?
---@param opts? {desc?: string}
function UiService:action(name, fn, opts) end

---@class mare.Ctx
---@field name string
---@field id integer
---@field config table
---@field llm mare.LlmService
---@field tools mare.ToolsService
---@field agent mare.AgentService
---@field session mare.SessionService
---@field jobs mare.JobsService
---@field context mare.ContextService
---@field commands mare.CommandsService
---@field compact mare.CompactService
---@field usage mare.UsageService
---@field ui mare.UiService
---@field status mare.StatusService
---@field [string] any other injected services
---@class mare.PolicyVote
---@field decision "allow"|"deny"|"ask"
---@field reason? string
---@field grant? "allow"|"allow_session"|"allow_amend" with allow: the approval decision (SPEC §3.6)
---@field abort? boolean with deny: also end the turn
---@field unavailable? boolean with deny: nobody could answer (recorded as `unavailable`)
---@field amendment? table a rule the permissions plugin may persist (opaque to the core)
---@field sandbox? table|string a per-call sandbox
local Ctx = {}
---@param event string
---@param fn fun(...): any
---@param opts? {priority?: integer, timeout_ms?: integer|false, slot?: string, once?: boolean} timeout_ms: for policy / rewrite events, a listener that hasn't answered by then votes deny (default `policy_timeout_ms`, 30 s; `0` or `false`: no limit, for a listener that waits for a person); slot: a stateful policy check's decision slot — only the first registered listener of a slot decides; once: removed before its first call
---@return fun() unsubscribe
function Ctx:on(event, fn, opts) end
--- `ctx:on` with `once = true` (Cordis `once`).
---@param event string
---@param fn fun(...): any
---@param opts? {priority?: integer, timeout_ms?: integer|false, slot?: string}
---@return fun() unsubscribe
function Ctx:once(event, fn, opts) end
--- Run `fn` once after `ms`; cancelled when the plugin is disposed (Cordis `timer`). Errors are
--- shown in the UI.
---@param ms number
---@param fn async fun()
---@return mare.Task
function Ctx:after(ms, fn) end
--- Run `fn` every `ms` until it returns false or the plugin is disposed. Errors are shown in the
--- UI (the timer keeps going).
---@param ms number
---@param fn async fun(): boolean?
---@return mare.Task
function Ctx:every(ms, fn) end
---@async
---@param event string
function Ctx:emit(event, ...) end
--- Emit in listener order and raise when a listener fails or times out. Uses the policy listener
--- timeout (`timeout_ms = false` allows an interactive wait); `emit` remains best-effort.
---@async
---@param event string
---@param ... any
function Ctx:emit_checked(event, ...) end
---@async
---@param event string
---@return any first non-nil listener result
function Ctx:bail(event, ...) end
--- Security dispatch (SPEC §3.2 `policy`): listeners run in order (priority, then registration)
--- and the **first deny stops it** (final); otherwise ask > allow. Errors, timeouts,
--- cancellation and invalid votes count as deny. Used for `tool/before`, `tool/approval`,
--- `net/approval`. A vote is nil (no objection), "allow" | "deny" | "ask", or a mare.PolicyVote
--- table with only known fields (unknown decisions or fields = invalid = deny). Votes never
--- rewrite: `arguments` in a vote is invalid (deny) — rewriting happens before, in `tool/rewrite`.
---@async
---@param event string
---@return {decision: "allow"|"ask"|"deny", reason?: string, reasons: {plugin: string, decision: string, reason?: string}[], grant?: "allow"|"allow_session"|"allow_amend", abort?: true, unavailable?: true, amendment?: table, sandbox?: any, block?: string}
function Ctx:policy(event, ...) end
--- Strict rewrite chain (`tool/rewrite`): each listener gets a copy of the call with the
--- arguments so far and returns nil (keep) or new arguments. An error, timeout or non-table
--- result fails the rewrite (the call is refused).
---@async
---@param event string
---@param call {id?: string, name: string, arguments: table}
---@return table? arguments
---@return string? error
function Ctx:rewrite(event, call) end
---@param event string
---@return boolean
function Ctx:has_listeners(event) end
--- Wait until no plugin reload is in progress.
---@async
function Ctx:reload_barrier() end
--- Add a point to the /profile timeline.
---@param label string
function Ctx:profile_mark(label) end
---@async
---@param event string
---@param value any
---@return any
function Ctx:waterfall(event, value, ...) end
--- Provide a service. Methods are called as impl.method(impl, caller_ctx, ...).
---@param name string
---@param impl table
function Ctx:provide(name, impl) end
---@param name string
---@return table|nil proxy
function Ctx:inject(name) end
---@param name string
---@return table|nil raw implementation
function Ctx:service(name) end
--- Follow a service without depending on it (Cordis `ctx.inject`): `fn(svc, scope)` runs now if
--- the service is available, and again whenever a new provider of it starts (a reload, a
--- shadowing override, a fallback). `svc` is the service bound to `scope`, a child ctx of this
--- one: whatever `fn` registers through `svc` or `scope` is withdrawn when that provider goes
--- away, before the next run, and when this ctx is disposed. This plugin is not reloaded with
--- the provider. `fn` runs synchronously (no yielding; use `scope:spawn` for async work); an
--- error of the first run is raised here, later ones are reported as the plugin's problem.
---@param name string
---@param fn fun(svc: table, scope: mare.Ctx)
---@return fun() stop stop following and withdraw the current run's registrations
function Ctx:with_service(name, fn) end
---@param fn fun()
function Ctx:on_dispose(fn) end
---@param fn async fun(...)
---@return mare.Task
function Ctx:spawn(fn, ...) end
---@param level "debug"|"info"|"warn"|"error"
---@param msg string
function Ctx:log(level, msg) end
---@async
---@param name? string
---@return string[]
function Ctx:reload(name) end
---@return {name: string, origin: string, active: boolean}[]
function Ctx:plugins() end
---@return string[]
function Ctx:problems() end

---@class mare.ToolDef
---@field description string|fun(model: table, mode: string): string
---@field parameters table|fun(model: table, mode: string): table JSON schema
---@field execute async fun(args: table, tctx: {cancel: mare.Token, update?: fun(partial: table), cwd: string, call_id: string, idempotency_key: string}): table|string
---@field readonly? boolean no side effects: consecutive read-only calls run in parallel
---@field side_effect? "read"|"write"|"external" SPEC §3.6 (default: "read" when readonly, else "external"); write = local files only, external = anything beyond them (shell, network, git push)
---@field idempotent? boolean safe to run twice (default: true only for read); a side-effecting non-idempotent call that crashed mid-way resumes as outcome_unknown, never replayed
---@field unconfined? boolean runs outside this process (MCP, RPC host): the local sandbox can't confine it; the permissions layer requires approval under safe/auto
---@field snippet? string one line for the system prompt's tool list
---@field guidelines? string[] rules added to the system prompt
---@field summary? fun(args: table): string e.g. "Read(src/main.rs)"
---@field render? fun(args: table, result: table, expanded: boolean): mare.Node
---@field enabled? fun(model: table, edit_mode: string): boolean
---@field timeout_ms? number
---@field freeform? {description?: string, syntax?: "lark"|"regex", definition: string} grammar form; providers that support custom tools (OpenAI Responses) declare it instead of `parameters`, the raw input arrives as `args.input`

---@class mare.RateLimitWindow
---@field used_percent number
---@field window_minutes? number
---@field reset_at? number unix seconds

---@class mare.RateLimits event `llm/rate-limits`: {provider: string, limits: mare.RateLimits}
---@field primary? mare.RateLimitWindow
---@field secondary? mare.RateLimitWindow
---@field credits? string
---@field reached? string

--- What a wire tells other plugins about itself (`llm:register_wire`).
---@class mare.WireDescribe
---@field route? string the params route its requests use (`llm:apply_params(…, route)`)
---@field path? string appended to a gateway route's address ("/responses", "/v1/messages")
---@field auth? string[] the key styles it sends, the default first ("bearer", "x-api-key")

---@class mare.PluginDef
---@field name string
---@field inject? string[] required services
---@field optional? string[] optional services (applied after their providers)
---@field provide? string[]
--- What kind of plugin it is, read without running it. `"provider"`: a model provider —
--- `mare.builtins.profile = "minimal"` keeps every built-in tagged so. `mare.plugins.declaring
--- ("tags", tag)` lists the plugins with a tag.
---@field tags? string[]
--- The llm wire formats it registers (`llm:register_wire`), read without running it: a route over
--- a wire that isn't registered blames this plugin (`llm:wire_owner`), also while it is off.
---@field wires? string[]
--- true: if this plugin fails to start, every request is refused (with the reason) until a full
--- `/reload` succeeds — as for any plugin responsible for an essential service (agent, llm,
--- tools, permissions, session: declared in `provide`, provided at runtime, or inherited from the
--- definition it overrides) and plugins from packages. Otherwise a failure only warns and
--- requests continue without it.
---@field required? boolean
--- true: this definition may replace a same-name built-in (or other lower-precedence) plugin.
--- Without it the definition is not loaded and the earlier one stays; the error names the two
--- fixes (`override = true`, or `mare.builtins.disable { name }`). `/plugins` and `mare doctor`
--- show "overrides built-in <name>".
---@field override? boolean
---@field config? table defaults; overridden by [plugins.<name>] in config.toml
---@field apply? async fun(ctx: mare.Ctx, cfg: table)

---@class CopyService
--- The built-in `copy` plugin's service (SPEC §6.5.2), replaceable as a whole.
local CopyService = {}
--- Copy the Nth-last response (default 1): a code-block picker when it has code blocks.
---@async
---@param n? integer
function CopyService:last(n) end
--- Copy text, reporting the clipboard path used; emits `copy/done`.
---@async
---@param text string
---@param target? string what was copied, for the notice
---@return {ok: boolean, method?: string, verified?: boolean, bytes: integer, error?: string}
function CopyService:text(text, target) end
--- Write text to mare-copy-<time>.<ext> in the working directory; returns the path.
---@param text string
---@param lang? string
---@return string|nil
function CopyService:write(text, lang) end
--- Markdown source of the Nth-last response (1 = last), or nil.
---@param n? integer
---@return string|nil
function CopyService:response(n) end
--- Fenced code blocks of a Markdown text, in order.
---@param md string
---@return {lang: string, code: string, first: string}[]
function CopyService:blocks(md) end
--- Re-pad every GFM table so its columns line up (keeps alignment markers).
---@param md string
---@return string
function CopyService:align_tables(md) end
-- events: copy/request {text, kind?, from?} (asks the copy plugin to copy text: Ctrl+T `y`, /tree
-- `y`), copy/done {method = "native"|"tmux"|"osc52"|"wsl"|"file", bytes, target, ok, verified}

--- `update-check` service (builtin plugin): one request to GitHub releases, none when disabled.
---@class UpdateCheckService
local UpdateCheckService = {}
---@return {latest: string, current: string, newer: boolean}|nil, string|nil reason
function UpdateCheckService.check() end

---@class ChangesService
local ChangesService = {}
---@return {turn: string, label: string, shell: boolean, files: table[]}[]
function ChangesService:turns() end
---@param turn string
---@param opts? {force?: boolean}
function ChangesService:rewind(turn, opts) end

---@class PkgService
local PkgService = {}
--- Show NEWS.md sections for mare / enabled extras whose version changed since last seen.
---@return string[] titles shown
function PkgService:news() end

-- context service: the system-prompt section registry (dsh-style, SPEC §5.5). Each plugin
-- registers its own sections; they are withdrawn when it is disposed. Layers, farthest first:
-- global (plugins), user (`scope = "user"`: mare.prompt.section), agent (a sub-agent's own,
-- `scope = "agent"`; `agent = "<name>"` for one named agent). A name registered twice in one
-- layer is an error; a nearer layer shadows a farther one. Sections are sorted by (order, tag).
-- Legacy names: "preamble" is "persona", "addendum" is "persona_suffix" (same tags).
---@class mare.PromptSection
---@field name string unique per layer
---@field order? number lower first (default 500); 0–999 stable general sections, 1000–9999 plugin sections, >= 10000 runtime facts
---@field text string|fun(model: table, info: {agent?: string, model?: table, scope: string}): string|nil nil or "" skips the section
---@field tag? string the XML tag the model sees (default: name)
---@field when? fun(model: table): boolean
---@field scope? "global"|"user"|"agent" the layer (default global)
---@field agent? string only for the agent of this name (agent layer)
---@field complete? boolean this section is the whole prompt; two active complete sections fail the assembly
---@field raw? boolean don't wrap in <tag> tags
---@field interpolate? boolean default true: `{{var}}` replaced strictly (an unknown or malformed variable, or one without a value, fails the assembly: the request is "not sent"); file, user and third-party text uses false

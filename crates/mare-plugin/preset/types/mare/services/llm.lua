---@meta _
-- LuaLS definitions: the llm service (ctx.llm), models, messages and providers (split out of the former types/mare/services.lua; entry: types/mare.lua)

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
---@field defer_loading? boolean
--- models.dev's wire protocol for a listed model (llm/routes layer 4, when the provider uses it)
---@field protocol? "responses"|"messages"|"chat-completions"|"generate-content"
--- Anthropic route: replay thinking without a signature within the current tool loop (overrides
--- the route's setting)
---@field replay_unsigned_thinking? boolean
---@field adaptive? boolean
---@field thinking_level? boolean

---@class mare.Message
---@field role "user"|"assistant"|"tool_result"
---@field content table[]
---@field usage? {input?: integer, output?: integer, cache_read?: integer, cache_write?: integer, cache_write_1h?: integer, reasoning?: integer, cost?: number, cost_unknown?: boolean} `cost_unknown`: the provider's counts cannot be split between prices (e.g. a cache-write total that disagrees with its 5m/1h breakdown); the request is priced as unknown
--- `paused`: Anthropic pause_turn (the turn is sent back as it is, no user message); `filtered`:
--- refusal / content filter (never retried); `other`: a stop reason mare doesn't know (`raw_stop_reason`)
---@field stop_reason? "stop"|"tool_use"|"length"|"error"|"aborted"|"paused"|"filtered"|"other"
--- set with stop_reason "error": aborted|context_overflow|quota|usage_limit|invalid|auth|refusal|
--- malformed_response|payload_too_large|retry_delay_too_long|crash_limit|rate_limit|overloaded|server|
--- transport|stream_closed (SPEC §8.1 part one)
---@field error_kind? string
---@field error? string
---@field tool_call_id? string
---@field tool_name? string
---@field is_error? boolean
--- assistant messages of a provider with several routes: the route it came over (thinking from
--- another route is not replayed)
---@field route? string

--- Input to llm:stream. The selected model and resolved effort are filled in before the
--- request reaches a provider. Providers return the final message; the sink receives deltas.
--- Built-in provider parser state is opaque implementation detail, not a public Lua table API.
---@class mare.LlmRequest
---@field model? mare.Model
---@field system? string
---@field messages mare.Message[]
---@field tools? table[]
---@field tool_choice? any
---@field max_tokens? integer
---@field effort? string
---@field output_schema? table
---@field params? table<string, any>
---@field cancel? mare.Token
---@field cache? boolean|"read"
---@field cache_retention? "none"|"short"|"long" prompt cache retention tier (default "short")
---@field session_id? string
---@field request_id? string
---@field no_fallback? boolean
---@field purpose? string
---@field subagent? string
---@field attempt? integer
---@field on_attempt? fun(attempt: integer): boolean|nil
---@field header_timeout_ms? integer
---@field idle_timeout_ms? integer
---@field sse_max_event_bytes? integer
---@field sse_max_line_bytes? integer
---@field fresh_connection? boolean
---@field web_search? "disabled"|"cached"|"indexed"|"live"
---@field web_search_config? table

--- Incremental provider output. A tool_call_start carries tool_call_id and name; a tool_call_delta
--- carries tool_call_id and delta; text_delta and thinking_delta carry delta.
---@class mare.StreamEvent
---@field type "text_delta"|"thinking_delta"|"tool_call_start"|"tool_call_delta"|"web_search_start"|"web_search_update"|"web_search_done"|"annotation"|string
---@field delta? string
---@field tool_call_id? string
---@field name? string

---@class mare.Provider
---@field provider string
---@field models? mare.Model[]
---@field default_model? string
---@field stream fun(req: mare.LlmRequest, sink: fun(ev: mare.StreamEvent)): mare.Message
---@field wire? string wire name (reserved for S6/S11 validation)
---@field endpoint? fun(req: mare.LlmRequest): table (reserved for S6/S11)
---@field aliases? table<string, string|{family: string}>
---@field model_defaults? table<string, table<string, any>>
---@field hosted_tools? {web_search?: boolean|string|{supported?: boolean, mode?: "disabled"|"cached"|"indexed"|"live", config?: table}}
---@field errors? {codes?: table<string, string|{kind?: string, retryable?: boolean, hint?: string}>, map?: (fun(raw: table): table|nil), overflow?: (fun(msg: string, code?: any): boolean), image_limit?: (fun(msg: string, code?: any): boolean)}
---@field login? async fun(lio?: table)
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
---@field defer_loading? boolean
--- per-model routes (llm/routes, SPEC §5.1): the configured route names; a model's route comes
--- from mare.model{route=}, `model_routes`, the catalogue, models.dev (`models_dev_routes`), `route`
---@field routes? table<string, boolean>
---@field model_routes? table<string, string> glob over model ids (or provider/id) → route; longest wins
---@field models_dev_routes? boolean take a listed model's route from its models.dev protocol
--- why this model can't be sent now (e.g. its route's wire plugin is disabled), or nil; the
--- readiness contract refuses the prompt with it
---@field unavailable_for? fun(model: mare.Model): string|nil
---@field catalog? fun(for_fetch?: boolean): table|nil
---@field on_unauthorized? fun(err: table, info?: table): boolean|nil
---@field replace? boolean allow replacing an existing provider of the same name

---@class mare.LlmService
local LlmService = {}
--- Required lifecycle fallback for a session model that cannot be restored.
---@return mare.Model|nil
function LlmService:reset_session_model() end
--- Required lifecycle fallback for a session effort that cannot be restored.
function LlmService:reset_session_effort() end
--- Optional lifecycle extension: cancel auxiliary requests belonging to a session.
---@param session_id string
function LlmService:cancel_side_requests(session_id) end
--- Optional lifecycle extension: whether auxiliary requests still belong to a session.
---@param session_id string
---@return boolean
function LlmService:side_requests_pending(session_id) end
---@param p mare.Provider
function LlmService:register_provider(p) end
--- Convert a user `providers.<id>` config table into a validated `mare.Provider` declaration.
---@param id string
---@param cfg table
---@param opts? table
---@return mare.Provider|nil, string|nil
function LlmService:provider_from_config(id, cfg, opts) end
--- What each registered provider is, as data (never its functions).
---@return {name: string, label?: string, login: boolean, login_label?: string, default_model?: string, no_key: boolean, configured: boolean}[]
function LlmService:providers() end
--- A provider's merged config (`mare.config.providers[name]`); may carry secrets.
---@param name string
---@return table|nil
function LlmService:provider_config(name) end
--- The login io for an interactive login: `lio` completed with the connected UI's say/ask/choose.
---@param lio? table
---@return table
function LlmService:login_io(lio) end
--- Whether this frontend cannot open a browser (headless, SSH): logins pick a device flow.
---@return boolean
function LlmService:no_browser() end
--- The built-in effort levels, lowest first ("off" … "max").
---@return string[]
function LlmService:efforts() end
--- Where a provider's API key would come from ("init.lua command", "env NAME", "auth.json", …),
--- or nil; never the secret, never runs a command.
---@param name string
---@param envs? string[] the provider's default variable names
---@return string|nil
function LlmService:api_key_source(name, envs) end
--- Fetch a provider's model catalogue now (also done in the background when it is stale).
---@param name string
---@param opts? {force?: boolean, configured?: boolean}
---@return integer|table
function LlmService:refresh_models(name, opts) end
---@param name string
---@return mare.Provider|nil
function LlmService:provider(name) end
---@return mare.Model[]
function LlmService:models() end
--- Recently chosen model refs, most recent first.
---@return string[]
function LlmService:recent() end
---@param ref string
---@return mare.Model|nil
function LlmService:resolve(ref) end
---@return mare.Model|nil
function LlmService:current() end
--- Detached JSON-safe capability descriptor for `ref` (default: current model).
---@param ref? string|mare.Model
---@return table|nil, string|nil
function LlmService:capabilities(ref) end
--- Synchronous readiness of this model (default current): provider availability, route and
--- credentials, and any refusal from request/prepare. Does not send a request or refresh auth.
---@param model? mare.Model
---@return boolean ready
---@return string? reason
function LlmService:ready(model) end
--- Prepare this exact model/provider through the same credential refresh and retry owner used
--- by request/prepare, then check readiness. Never switches the selected model or uses fallback.
--- Retryable refresh failures retain the existing bounded-backoff/cached-token behavior.
--- Cancellation/deadline closes the provider callback scope, including an uncooperative callback.
--- RPC prompt admission uses this same service contract; no transport-specific auth path exists.
---@async
---@param model? mare.Model nil selects the current model
---@param opts? {cancel?: mare.Token, timeout_ms?: integer} default 60000ms; positive, at most one hour; an enclosing admission deadline may be shorter
---@return boolean ready
---@return string? reason
function LlmService:prepare(model, opts) end

---@return string|nil effort clamped to the current model (including active_scope override if set)
function LlmService:effort() end
---@param model? mare.Model|string
---@return string|nil global unscoped effort clamped to the model, ignoring active_scope
function LlmService:global_effort(model) end
---@return string|nil
function LlmService:raw_effort() end
---@param scope string
---@param model? mare.Model|string
---@return string|nil effort clamped to the model for this scope
function LlmService:scoped_effort(scope, model) end
--- Clears a scoped effort (`save ~= false` removes persisted state.json entry too; `save = false` hides it for this session only).
---@param scope string
---@param model? mare.Model|string
---@param opts? {save?: boolean, checked?: boolean}
function LlmService:clear_scope(scope, model, opts) end
---@param scope string|nil
---@param opts? {checked?: boolean}
function LlmService:set_active_scope(scope, opts) end
---@return string|nil
function LlmService:active_scope() end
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
---@param rule mare.ParamRule|{when?: (fun(model: mare.Model): boolean), where?: string}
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
---@param opts? {only?: table<string, boolean>, ctx?: table, prepare?: boolean}
function LlmService:apply_params(req, wire, opts) end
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
---@return string|nil route, string|nil source, string|nil wire_route, string|nil error, string|nil auth
function LlmService:route_of(model) end
---@param name string
---@param title? string
---@param lio? table
function LlmService:login_api_key(name, title, lio) end

---@class mare.WireDecoder
---@field event fun(ev: table): boolean|nil
---@field body? fun(text: string, headers: table)
---@field finish fun(): mare.Message

---@class mare.WireSpec
---@field name? string required for register_wire(spec)
---@field route? string
---@field path? string
---@field auth? string[]
---@field config? table
---@field encode fun(req: mare.LlmRequest, endpoint: table): table, any?
---@field finalize? fun(req: mare.LlmRequest, endpoint: table, wire: table, state?: any)
---@field decoder fun(sink: fun(ev: mare.StreamEvent), context?: {endpoint: table, request: table, response?: table, state?: any}): mare.WireDecoder
---@field error? fun(payload: any): {api_code?: any, api_type?: string, message?: string, status?: integer, request_id?: string, trace_id?: string}|nil
---@field errors? {codes?: table<string, string|{kind?: string, retryable?: boolean, hint?: string}>, overflow?: (fun(msg: string, code?: any): boolean), image_limit?: (fun(msg: string, code?: any): boolean)}
---@field retry? fun(wire: table, err: table): boolean

---@alias mare.WireEndpoint table|(fun(req: mare.LlmRequest): table)

--- Registers a spec-based wire (`register_wire(spec)` or `register_wire(name, spec)`) another
--- provider can route models over; dropped when the plugin is disposed. `spec` provides
--- `{name?, route?, path?, auth?, config?, encode, finalize?, decoder, error?, retry?}`
--- (`encode` and `decoder` required). `route` makes that params route known (init.lua `mare.params` rules may map it), `path`
--- is appended to a gateway route's address, `auth` lists the key styles it sends (the default
--- first). Declare the name in the plugin's definition too (`wires = { name }`).
---@overload fun(self: mare.LlmService, name: string, spec: mare.WireSpec)
---@param spec mare.WireSpec
function LlmService:register_wire(spec) end
--- The registered wire `name` and the plugin that registered it, or nil.
---@param name string
---@return (fun(endpoint: mare.WireEndpoint, req: mare.LlmRequest, sink: fun(ev: mare.StreamEvent)): mare.Message)|nil, string|nil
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
--- Remembers a parameter value for a model in state.json `model_params`. Never from a child process.
function LlmService:remember_param(ref, name, value) end
--- Records an adjustment (shown in /profile, event `llm/params-adjusted`).
---@param model mare.Model
---@param note {param: string, from: any, to: any, kind: string}
function LlmService:note_param(model, note) end
--- Recent adjustments (clamped / passed as is / on a model switch), oldest first.
---@return {at_ms: number, model: string, param: string, from: any, to: any, kind: string}[]
function LlmService:params_log() end
--- What a sub-agent on `model_ref` starts with in its agent layer (mare-host asks at
--- `mare.subagent.spawn`; the spawn's `effort` and `params` go on top): this session's resolved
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
--- fault, SPEC §3.6 part four); an error `fallback_models` would have answered then carries
--- `fallback_worthy = true`, so a caller running its own fallback order can follow it; `purpose`: reported with `llm/usage` ("agent" for the
--- conversation's own requests, "compact", "title", …; default "other").
---@param req mare.LlmRequest
---@param sink? fun(ev: mare.StreamEvent)
---@return mare.Message
function LlmService:stream(req, sink) end
--- Register a final, monotone tool declaration constraint. It is applied once per model request,
--- after `request/build` and before executable binding: the agent's request and each fallback
--- (a new request, rebuilt and constrained again). The retries of one request send that one
--- snapshot, so what the model is told it may call and what its calls may execute never differ;
--- a constraint changed meanwhile applies from the next request. Requests nothing bound (side
--- requests) are constrained on each attempt. The callback receives request metadata and returns
--- nil (no narrowing) or a dense list of allowed tool names; constraints intersect. Returns
--- `remove`; the constraint also ends with the registering plugin.
---@param fn fun(info: {purpose?: string, session_id?: string, model_ref?: string}): string[]|nil
---@return fun() remove
function LlmService:constrain_tools(fn) end
--- Apply the registered tool declaration constraints to a request table, returning a constrained copy.
---@param req mare.LlmRequest
---@return mare.LlmRequest
function LlmService:constrain_request(req) end
--- Register a request-readiness step (SPEC §3.6 part six): `order` ascending (llm 10, mcp 20,
--- context 30: mare_lib.READY_ORDER), equal orders in registration order. `prepare(args)` runs
--- before a prompt's first request (awaited, under `timeout_ms` when it is positive; an error stops
--- the request); `ready(args)` votes like a policy voter (the first non-allow decision refuses).
--- The step ends with the registering plugin, or with the returned dispose.
---@param name string
---@param def mare.ReadinessStep
---@return fun() dispose
function LlmService:readiness(name, def) end
--- Run every readiness step's `prepare` in order (agent's preflight); the first error is raised.
---@param args mare.ReadinessArgs
function LlmService:prepare_request(args) end
--- Run every readiness step's `ready` in order; the first non-allow vote, or nil.
---@param args mare.ReadinessArgs
---@return table|nil
function LlmService:request_ready(args) end

--- What a readiness step receives: the model the request will use and, for `prepare`, the run's
--- cancellation.
---@class mare.ReadinessArgs
---@field model? mare.Model
---@field cancel? mare.Token

--- One request-readiness step (`llm:readiness`).
---@class mare.ReadinessStep
---@field order number ascending; llm 10, mcp 20, context 30 (mare_lib.READY_ORDER)
---@field prepare? fun(args: mare.ReadinessArgs)
---@field ready? fun(args: mare.ReadinessArgs): table|nil
---@field timeout_ms? integer a positive cap on `prepare`; absent or 0: none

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
---@param opts? {overflow?: (fun(msg: string, code?: string): boolean), image_limit?: (fun(msg: string, code?: string): boolean), map?: fun(err: table, api_err: table, body: any)}
---@return table
function LlmService:http_error(label, resp, opts) end
--- Close a provider response now (its connection is released at once, not at GC); a response
--- without `close` (a transport plugin's) is left alone.
---@param resp any
function LlmService:close_response(resp) end
--- A provider's mid-stream error event as an error table classified like an HTTP error: `code`,
--- `type`, `status` go through the same mapping (overflow, quota, rate limit, overloaded, auth).
---@param label string
---@param e {message?: string, code?: any, type?: string, status?: any}
---@param opts? {overflow?: (fun(msg: string, code?: string): boolean), map?: fun(err: table, api_err: table)}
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
--- Non-streaming convenience: returns the assistant message.
---@async
---@param req mare.LlmRequest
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
--- `version` is reserved for the auth file format and cannot be used as a credential key.
---@param key string
---@return any
function LlmService:auth_get(key) end
---@param key string
---@param value any
---@param opts? {locked?: boolean, expected?: table} expected compares the current persisted record under the same lock; mismatch writes nothing
---@return boolean committed
function LlmService:auth_set(key, value, opts) end
--- Refresh a stored credential under the auth lock, sharing one owner per key.
---@async
---@param provider string
---@param key string
---@param refresh_fn fun(credential: table): table
---@param opts {cancel?: mare.Token, force?: boolean, valid: (fun(credential: table): boolean), same_account?: (fun(previous: table, current: table): boolean), refreshed?: (fun(previous: table, current: table): boolean)}
---@return table|nil, any|nil
function LlmService:refresh_credential(provider, key, refresh_fn, opts) end
--- Providers with something stored in auth.json.
---@return string[]
function LlmService:logged_in() end
--- Every credential present for a provider, the one in use first (never the secret).
---@return {source: string, kind: "oauth"|"api_key"|"command", account?: string, expires?: number, active: boolean}[]
function LlmService:credential_sources(provider) end
--- The winning credential descriptor in unified priority (`init.lua` > `auth.json` > env), or nil.
---@param provider string
---@param env_names? string[]
---@return {source: string, kind: "oauth"|"api_key"|"command", tier: "config"|"auth"|"env", key?: string}|nil
function LlmService:active_credential(provider, env_names) end
--- One line per provider (method, masked account, OAuth expiry) plus warnings for overridden sources.
---@return {text: string, provider: string, logged_in?: boolean, warning?: boolean}[]
function LlmService:status_lines() end
--- JSON-safe masked credential status for all providers (or one provider).
---@param provider? string
---@return {providers: table[], has_credentials: boolean}
function LlmService:auth_status(provider) end
--- Whether auth.json holds a credential under `key`. Never returns the value, so status and
--- readiness checks need no access to secrets.
---@param key string
---@return boolean
function LlmService:has_auth(key) end
--- Some provider has a usable credential (or the current model needs none).
---@return boolean
function LlmService:has_credentials() end
--- What an alias (`mare.model{ alias = ... }`, or declared by a provider via `aliases`) points at.
---@return string|nil
function LlmService:alias_target(name) end
--- Default field declared for `model` via its provider's `model_defaults` globs (longest pattern wins).
---@param model mare.Model|table
---@param field string
---@return any
function LlmService:model_default(model, field) end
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
--- Per-field provenance (`"user"` | `"measured"` | `"server"` | `"static"` | `"models_dev"` | `"default"`) for debugging and `/doctor`.
---@param ref? string
---@return table<string, string>|nil
function LlmService:model_sources(ref) end
--- Invalidate in-memory catalog models for `name` (or all providers when omitted).
---@param name? string
function LlmService:invalidate_catalog(name) end

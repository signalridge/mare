---@meta _
-- LuaLS definitions: ctx itself, tool definitions, rate limits and the plugin definition (split out of the former types/mare/services.lua; entry: types/mare.lua)

--- The transition layer's ctx (CK-2..CK-3): the old methods, and the cordis context's own
--- (`effect`, `get`, `inject({...}, fn)`, ...) forwarded.
---@class mare.Ctx : cordis.Context
---@field bus mare.BusService mare events from a plugin (`inject = { "bus" }`, §14.12 ①)
---@field name string
---@field id integer
---@field config table
---@field llm mare.LlmService
---@field tools mare.ToolsService
---@field agent mare.AgentService
---@field message mare.MessageService
---@field session mare.SessionService
---@field jobs mare.JobsService
---@field context mare.ContextService
---@field approvals mare.ApprovalsService
---@field permissions mare.PermissionsService
---@field images ImagesService
---@field review ReviewService
---@field changes ChangesService
---@field copy CopyService
---@field pkg PkgService
---@field commands mare.CommandsService
---@field compact mare.CompactService
---@field usage mare.UsageService
---@field theme mare.ThemeService
---@field query mare.QueryService
---@field ui mare.UiService
---@field status mare.StatusService
---@field mcp mare.McpService
---@field web mare.WebService
---@field terminal mare.TerminalService
---@field bus mare.BusService mare events through the one Rust entry (§14.12; inject "bus")
--- Closed marker type for unresolved service names returned by `ctx:inject(name)`.
---@class mare.InjectedService
--- Custom injected services declare a caller-visible class extension and a service contract;
--- unresolved service fields must not silently become an untyped API.
---@class mare.PolicyVote
---@field decision "allow"|"deny"|"ask"
---@field categories? string[] with ask: additional required approval categories
---@field category? string with ask: independent approval policy category (default tool)
---@field reason? string
---@field grant? "allow"|"allow_session"|"allow_amend" with allow: the approval decision (SPEC §3.6)
---@field permissions? mare.PermissionProfile with allow in tool/approval: constrain the frozen request; empty object grants nothing
---@field permission_constraints? mare.PermissionProfile[] additional intersected grant constraints (tool/approval only)
---@field scope? "turn"|"session" with allow in tool/approval: maximum grant lifetime
---@field abort? boolean with deny: also end the turn
---@field unavailable? boolean with deny: nobody could answer (recorded as `unavailable`)
---@field amendment? table a rule the permissions plugin may persist (opaque to the core)
---@field sandbox? table|string a per-call restriction, intersected with all other restrictions
---@field sandbox_constraints? (table|string)[] additional per-call restrictions
---@field sandbox_grant? table|string explicit escalation candidate (tool/before only; one per dispatch)
local Ctx = {}
---@param event string
---@param fn fun(...): any
---@param opts? {priority?: integer, timeout_ms?: integer|false, slot?: string, once?: boolean} timeout_ms: for policy / rewrite events, a listener that hasn't answered by then votes deny (default `policy_timeout_ms`, 30 s; `0` or `false`: no limit, for a listener that waits for a person); slot: a stateful policy check's decision slot — only the first registered listener of a slot decides; once: removed before its first call
---@return fun() unsubscribe
function Ctx:on(event, fn, opts) end

--- Same as `on` (legacy name: the process-local channel is gone, ck2-interface §14.12 ②; an event
--- stays in the process by not being on the public event list).
---@param event string
---@param fn function
---@param opts? table
---@return function unsubscribe
function Ctx:on_local(event, fn, opts) end

--- No-op (legacy name; see `on_local`).
---@param event string
function Ctx:declare_local(event) end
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

--- The `*_local` names are the same dispatch as `emit` & co. (legacy; see `on_local`).
---@param event string
function Ctx:emit_local(event, ...) end
---@param event string
function Ctx:emit_checked_local(event, ...) end
---@param event string
---@return any
function Ctx:bail_local(event, ...) end
---@param event string
---@param value any
---@return any
function Ctx:waterfall_local(event, value, ...) end
---@async
---@param event string
---@param value any
---@return any
function Ctx:waterfall_checked_local(event, value, ...) end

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
---@return {decision: "allow"|"ask"|"deny", reason?: string, reasons: {plugin: string, decision: string, reason?: string}[], grant?: "allow"|"allow_session"|"allow_amend", abort?: true, unavailable?: true, amendment?: table, sandboxes?: (table|string)[], sandbox_grant?: table|string, sandbox?: any, block?: string}
function Ctx:policy(event, ...) end
--- Like `Ctx:policy`, with producer-declared options (`require_explicit_approval`: empty
--- dispatches and abstaining `nil` votes produce an `unavailable` `"deny"`).
---@async
---@param event string
---@param opts? {require_explicit_approval?: boolean}
---@return {decision: "allow"|"ask"|"deny", reason?: string, reasons: {plugin: string, decision: string, reason?: string}[], grant?: "allow"|"allow_session"|"allow_amend", abort?: true, unavailable?: true, amendment?: table, sandboxes?: (table|string)[], sandbox_grant?: table|string, sandbox?: any, block?: string}
function Ctx:policy_with(event, opts, ...) end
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
--- Monotonic counter bumped whenever any listener is added, removed, or disposed.
---@return integer
function Ctx:policy_epoch() end
---@param event string
---@return boolean
function Ctx:has_local_listeners(event) end
--- Wait until no plugin reload is in progress.
---@async
function Ctx:reload_barrier() end
--- Add a point to the /profile timeline.
---@param label string
function Ctx:profile_mark(label) end
--- Slow Lua callbacks (> slow_callback_record_ms, default 1000ms), newest last (128 kept).
---@return {at_ms: integer, ms: number, plugin: string, event: string}[]
function Ctx:slow_callbacks() end
--- Aggregated Lua callback timings exceeding slow_callback_ms (default 2ms), by (plugin, event), sorted by total_ms descending.
---@param limit? integer maximum rows to return (default slow_callback_table_rows, 100)
---@return {plugin: string, event: string, count: integer, total_ms: number, max_ms: number}[]
function Ctx:callback_timings(limit) end
--- Startup timeline and plugin load times.
---@return {at: number, took: number, label: string}[]
function Ctx:profile() end
---@async
---@param event string
---@param value any
---@return any
function Ctx:waterfall(event, value, ...) end
--- Like `waterfall`, but stops and raises when any listener fails instead of keeping the
--- pre-hook value.
---@async
---@param event string
---@param value any
---@return any
function Ctx:waterfall_checked(event, value, ...) end
--- Provide a service. Methods are called as impl.method(impl, caller_ctx, ...).
--- The service contract (built in, declared by the plugin, or `opts.contract` for a new runtime
--- service) is the interface: JSON callers reach its `both`/`remote` methods through adapters the
--- kernel derives from it. A runtime contract must match an already declared one.
---@param name string
---@param impl table
---@param opts? mare.ServiceProvideOptions
---@return async fun():boolean remove idempotent, owned exact-registration withdrawal
function Ctx:provide(name, impl, opts) end

---@class mare.ServiceMethodSpec
---@field doc? string required for remote methods
---@field params? table JSON Schema with object root (default: no parameters)
---@field order? string[] positional Lua arguments; a trailing "..." collects the rest into opts
---@field result? table JSON Schema of the result (remote methods)
---@field expose? "lua"|"spi"|"both"|"remote" default "lua"
---@field access? "primary"|"peer" default "primary"; peer methods can be granted by peer.allow
---@field scope? "host"|"workspace"|"session" default "host"; RPC session methods take session_id
---@field registration? boolean Lua returns a disposer; JSON callers get {registration_id}
---@field optional? boolean
---@field unconfined? boolean backend executes outside local confinement; active sandboxes refuse it
---@field errors? string[] names of the service errors (the contract's `errors`) this method raises; default: any of them
---@class mare.ServiceContract
---@field doc? string
---@field methods table<string,mare.ServiceMethodSpec>
---@field errors? table<string,{doc: string, data?: table}> the service's own errors, name -> meaning and the JSON Schema of their data; raised as `<service>.<name>`
---@class mare.ServiceProvideOptions
---@field contract? mare.ServiceContract|{required:string[],optional?:string[]} explicit contract for a new runtime service

--- Invoke a remote (`both`/`remote`) contract method of the selected provider with JSON
--- arguments. Same schema, caller ownership and cancellation as RPC services.call. The inherited execution context is preserved; no grant
--- is created. Provider/caller disposal cancels the call and closes its Lua coroutine.
---@async
---@param service string
---@param method string
---@param arguments? table JSON object, empty when absent
---@param opts? {cancel?:mare.Token}
---@return any result JSON data; invalid arguments/results and handler failures raise
function Ctx:call_service(service, method, arguments, opts) end
---@overload fun(self: mare.Ctx, name: "theme"): mare.ThemeService|nil
---@overload fun(self: mare.Ctx, name: "agent"): mare.AgentService|nil
---@overload fun(self: mare.Ctx, name: "approvals"): mare.ApprovalsService|nil
---@overload fun(self: mare.Ctx, name: "changes"): ChangesService|nil
---@overload fun(self: mare.Ctx, name: "commands"): mare.CommandsService|nil
---@overload fun(self: mare.Ctx, name: "compact"): mare.CompactService|nil
---@overload fun(self: mare.Ctx, name: "context"): mare.ContextService|nil
---@overload fun(self: mare.Ctx, name: "copy"): CopyService|nil
---@overload fun(self: mare.Ctx, name: "images"): ImagesService|nil
---@overload fun(self: mare.Ctx, name: "jobs"): mare.JobsService|nil
---@overload fun(self: mare.Ctx, name: "llm"): mare.LlmService|nil
---@overload fun(self: mare.Ctx, name: "mcp"): mare.McpService|nil
---@overload fun(self: mare.Ctx, name: "output"): mare.OutputService|nil
---@overload fun(self: mare.Ctx, name: "permissions"): mare.PermissionsService|nil
---@overload fun(self: mare.Ctx, name: "pkg"): PkgService|nil
---@overload fun(self: mare.Ctx, name: "review"): ReviewService|nil
---@overload fun(self: mare.Ctx, name: "sandbox"): mare.SandboxService|nil
---@overload fun(self: mare.Ctx, name: "session"): mare.SessionService|nil
---@overload fun(self: mare.Ctx, name: "status"): mare.StatusService|nil
---@overload fun(self: mare.Ctx, name: "tools"): mare.ToolsService|nil
---@overload fun(self: mare.Ctx, name: "ui"): mare.UiService|nil
---@overload fun(self: mare.Ctx, name: "update-check"): UpdateCheckService|nil
---@overload fun(self: mare.Ctx, name: "usage"): mare.UsageService|nil
---@overload fun(self: mare.Ctx, names: string[], fn: fun(ctx: mare.Ctx)): fun() stop
--- `inject({ names }, fn)` (Cordis): run `fn(ctx)` while the named optional services are up — a
--- child fiber on the cordis tree, undone when one goes away or is replaced; the plugin itself does
--- not restart. Use it for registrations into an optional service made at apply time.
---@param name string
---@return mare.InjectedService|nil proxy
function Ctx:inject(name) end
---@param name string
--- Return the current provider without binding a caller (methods take the caller first:
--- `view:method(caller, ...)`). For `agent`, this is a provider-specific host view: its identity
--- is stable for that provider, its methods enforce the transaction barrier even when cached,
--- and it is not the raw provider table. For a service with a full contract, only the
--- provider's own code (outside work done for a peer) gets its implementation; anyone else gets
--- a view pinned to that provider whose methods run under the contract guard, refused once the
--- provider is withdrawn.
---@return table|nil
function Ctx:service(name) end
--- Whether the work running now (its caller: the host, or a peer connection's request) may
--- call `service.method` under the service contract. Lets code check before it changes state.
---@param service string
---@param method string
---@return boolean
function Ctx:permitted(service, method) end
--- Check `value` against the result contract of `service.method` without calling it, so a
--- provider can validate its result before committing a change. Raises `invalid_result: ...`.
---@param service string
---@param method string
---@param value any
---@return true
function Ctx:validate(service, method, value) end
--- Whether the selected provider of `name` is the one this ctx registered.
---@param name string
---@return boolean
function Ctx:provides(name) end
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
--- The Cordis form of a cleanup (ck2-interface §14.5): run `execute` now; the function it returns
--- is called when this plugin unloads (cleanups run in reverse registration order), or earlier
--- through the returned dispose, once.
---@param execute fun(): fun()|nil
---@param label? string names it in diagnostics
---@return fun() dispose
function Ctx:effect(execute, label) end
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
---@return boolean
function Ctx:is_builtin() end

---@alias mare.ToolContext {cancel: mare.Token, update?: fun(partial: table), cwd: string, call_id: string, idempotency_key: string, permissions?: mare.PermissionProfile, permission_scope?: "turn"|"session"}

---@class mare.ToolDef
---@field description string|fun(model: table, mode: string): string
---@field parameters table|fun(model: table, mode: string): table JSON schema
---@field execute async fun(args: table, tctx: mare.ToolContext): table|string
---@field readonly? boolean no side effects: consecutive read-only calls run in parallel
---@field side_effect? "read"|"write"|"external" SPEC §3.6 (default: "read" when readonly, else "external"); write = local files only, external = anything beyond them (shell, network, git push)
---@field permission_request? boolean generic structured permission-request tool; arguments.additional_permissions + justification + scope use the ordinary policy pipeline
---@field idempotent? boolean safe to run twice (default: true only for read); a side-effecting non-idempotent call that crashed mid-way resumes as outcome_unknown, never replayed
--- Hidden-value restoration is opt-in. These top-level fields (including nested values) must
--- be consumed strictly as data, never shell/program text or unprotected model context. Unknown
--- fields fail closed. Each call still requires approval; changes invalidate the snapshot.
---@field sensitive_inputs? string[]
---@field unconfined? boolean runs outside this process (MCP, RPC host): the local sandbox can't confine it; the permissions layer requires approval under safe/auto
---@field snippet? string one line for the system prompt's tool list
---@field guidelines? string[] rules added to the system prompt
---@field summary? fun(args: table): string e.g. "Read(src/main.rs)"
---@field render? fun(args: table, result: table, expanded: boolean): mare.Node
---@field enabled? fun(model: table, edit_mode: string): boolean
---@field allow_nested? boolean
---@field timeout_ms? number|false
---@field timeout_policy? "managed" execution owns its finite timeout; the pipeline still enforces cancellation and cancel_grace_ms
---@field is_current? fun(): boolean returns false once this dynamic tool version has been superseded
---@field exposure? "nested" hidden from default declarations (`tools:definitions(model)`); included only when explicitly named
---@field allow_nested? boolean false forbids calling this tool from nested/codemode scripts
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
---@field route? string the params route its requests use (resolved by `llm:apply_params`)
---@field path? string appended to a gateway route's address ("/responses", "/v1/messages")
---@field auth? string[] the key styles it sends, the default first ("bearer", "x-api-key")

---@alias mare.ConfigApiEntry (fun(config: table, ...: any): any)|table<string, mare.ConfigApiEntry>

---@class mare.PluginDef
---@field name string
---@field inject? string[] required services
---@field optional? string[] optional services (applied after their providers)
---@field provide? string[]
--- Independent contracts for newly defined services; built-in contracts cannot be redeclared.
---@field contracts? table<string, {required?: string[], optional?: string[]}>
--- What kind of plugin it is, read without running it. `"provider"`: a model provider;
--- `"minimal"`: in the minimal plugin set — `plugins.preset = "minimal"` keeps the built-ins
--- tagged either way and turns the rest off. `mare.plugins.declaring
--- ("tags", tag)` lists the plugins with a tag.
---@field tags? string[]
--- The llm wire formats it registers (`llm:register_wire`), read without running it: a route over
--- a wire that isn't registered blames this plugin (`llm:wire_owner`), also while it is off.
---@field wires? string[]
--- Declarative CLI flags registered before startup (`mare.flags.get(name)`).
---@field flags? table<string, mare.FlagOpts>
--- true: if this plugin fails to start, every request is refused (with the reason) until a full
--- `/reload` succeeds — as for any plugin responsible for an essential service (agent, llm,
--- tools, permissions, session: declared in `provide`, provided at runtime, or inherited from the
--- definition it overrides) and plugins from packages. Otherwise a failure only warns and
--- requests continue without it.
---@field required? boolean
--- true: this definition may replace a same-name built-in (or other lower-precedence) plugin.
--- Without it the definition is not loaded and the earlier one stays; the error names the two
--- fixes (`override = true`, or rename the plugin). `/plugins` and `mare doctor`
--- show "overrides built-in <name>".
---@field override? boolean
--- `"deferred"`: start after the first frame (TUI) / beside the first request (`-p`), not before it
--- (SPEC 3.2.1); RPC starts it at once. Default `"eager"`. Overridden per plugin by
--- `plugins.<name>.startup`; required / essential plugins, and a deferred plugin whose service an
--- eager plugin injects, start eagerly.
---@field startup? "eager"|"deferred"
--- Config callbacks are discovered before evaluating init.lua for the installed definition set.
---@field config_api? table<string, mare.ConfigApiEntry>
--- The plugin's options, one declaration each (SPEC 5.8.2): `{ type, default, desc, choices?, min?, max?,
--- unit?, fields?, items?, values?, on_invalid?, apply?, scope? }`. Gives the defaults `apply` receives as `cfg`
--- and the checks every entry point runs (init.lua, --set, MARE_*, runtime writes).
---@field config_schema? table<string, mare.ConfigEntry>
---@field apply? async fun(ctx: mare.Ctx, cfg: table)

--- One option of a `config_schema`.
---@class mare.ConfigEntry
---@field type "boolean"|"number"|"integer"|"string"|"enum"|"list"|"object"|"map"|"union"|"function"|string[]
---@field default? any
---@field desc string
---@field choices? string[] the values of an `enum` (or a closed `string`)
---@field min? number
---@field max? number
---@field unit? string `ms`, `bytes`, ...
---@field fields? table<string, mare.ConfigEntry> an `object`'s keys (every one a user may set)
---@field items? mare.ConfigEntry a `list`'s elements
---@field values? mare.ConfigEntry a `map`'s values (its keys are open)
---@field variants? mare.ConfigEntry[] a `union`'s forms: the value matches one of them exactly
---@field sensitive? boolean never shown or announced in clear (`/config`, `options.get`, `config.describe`, `option/changed`); applies to everything under it
---@field on_invalid? "warn_default"|"error"|"fail" what an invalid value does (default: warn, keep the default; "fail": the plugin does not start)
---@field apply? "live"|"next_op"|"reload"|"restart" when a runtime write takes effect (default: reload)
---@field scope? "lua" a value that cannot leave Lua (a function)

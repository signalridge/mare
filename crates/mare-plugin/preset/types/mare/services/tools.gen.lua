---@meta _
-- GENERATED from types/mare/services/contracts/tools.lua (service `tools`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.ToolsService
local M = {}

--- Bind the tool declarations returned for a model request; returns opaque tokens and bound declarations.
---@param declarations table<string, any>[]
---@return table
---@return table[]
function M:bind_declarations(declarations) end

--- Declare feature capabilities implemented by the active tools service.
---@return {result_pipeline: integer, [string]: any}
function M:capabilities() end

--- Register a declarative command tool (`mare.CommandTool`).
---@param def mare.CommandTool
---@return table
function M:command(def) end

--- Whether tool call `call` is safe to run concurrently with adjacent calls.
---@param call table<string, any>
---@return boolean
function M:concurrency_safe(call) end

--- Current working directory used by tool execution.
---@return string
function M:cwd() end

--- Build wire-ready tool declaration tables for `model` (optionally filtered to `names`). Pass `{ include_deferred_candidates = true }` in `opts` only from request-build pipelines that run hooks/constraints and immediately finalize via `bind_declarations`. Pass `explicit_declarations` when filtering against a synthesized child tool ceiling.
---@param model? mare.Model
---@param names? string[]
---@param opts? {explicit_declarations?: string[], include_deferred_candidates?: boolean, step_id?: string}
---@return table<string, any>[]
function M:definitions(model, names, opts) end

--- Disable tool `name` for this session.
---@param name string
---@return table
function M:disable(name) end

--- Discovery source identities advertised by registered lazy search sources.
---@return string[]
function M:discovery_sources() end

--- Maximum file size accepted by edit and apply_patch.
---@return integer
function M:edit_max_bytes() end

--- Active edit tool strategy for `model` (`apply_patch` or `replace`).
---@param model? mare.Model
---@return "apply_patch"|"replace"
function M:edit_mode(model) end

--- Re-enable a previously disabled tool `name`.
---@param name string
---@return table
function M:enable(name) end

--- Return the `{env_include, env_exclude}` filter for child processes.
---@return {env_exclude: string[], env_include: string[], [string]: any}
function M:env_policy() end

--- Run a tool call through the guarded rewrite, validation, policy vote, approval, and sandbox execution pipeline.
---@param call {id: string, name: string, arguments: table}
---@param opts? {approve?: (fun(call: table, info: table, verdict: table): table?), cancel?: mare.Token?, on_output?: (fun(blocks: table[], opts?: table): {status: string, error?: string}?), on_state?: ((fun(call: table, state: "prepared"|"started", info: table): boolean?, string?)?), on_update?: fun(partial: table)?, sandbox?: any?, [string]: any}
---@return mare.ToolResult
---@return table
function M:execute(call, opts) end

--- Look up the registered executor backend for an exposure kind, or nil.
---@param exposure string
---@return table<string, any>|nil
function M:executor(exposure) end

--- Atomic, version-checked file write following `fs_guard`.
---@param path string
---@param content string
---@param cur? table<string, any>|nil
---@param tool string
---@param opts? table
---@return boolean|nil
---@return string|nil
---@return string|nil
function M:fs_commit(path, content, cur, tool, opts) end

--- Pre-write guard for edit/write tools: checks read-before-edit.
---@param path string
---@param verb "edit"|"write"
---@param tool string
---@param opts? table
---@return {version: table|nil, data: string|nil}|nil
---@return string|nil
---@return string|nil
function M:fs_guard(path, verb, tool, opts) end

--- Return the registered tool definition for `name`, or nil.
---@param name string
---@return mare.ToolDef|nil
function M:get(name) end

--- Whether any registered tool carries dynamic admission hooks.
---@return boolean
function M:has_dynamic_admission() end

--- Invalidate cached tool declaration snapshots.
---@return table
function M:invalidate() end

--- Whether tool `name` is currently disabled.
---@param name string
---@return boolean
function M:is_disabled(name) end

--- Return all registered tool definitions.
---@return mare.ToolDef[]
function M:list() end

--- Return the latest read-before-edit observation record for `path`, or nil.
---@param path string
---@param opts? table
---@return ({hash?: string, kind: "present"|"absent", mtime?: number, size?: integer, [string]: any})|nil
function M:observation(path, opts) end

--- Record that the agent has observed `path` (with optional read `data`).
---@param path string
---@param data? string
---@param opts? table
---@return table
function M:observe(path, data, opts) end

--- Open an optional streaming output channel owned by the tools service, or `nil, err`.
---@return {close: fun()}|nil
---@return string?
function M:output_channel() end

--- Return `MARE_*` environment variables passed to child tool processes.
---@return table<string, string>
function M:process_env() end

--- Whether the named tool is declared read-only.
---@param name string
---@return boolean
function M:readonly(name) end

--- Register a tool owned by the caller; released on disposer/release or disconnect. Tool names must match `^[A-Za-z0-9_-]+$` (1-64 chars). Remote callers must pass `replace = true` to shadow the current definition on the tool's registration stack; releasing a registration exposes the most recent shadowed definition that is still registered, if any. Remote registrations force `unconfined = true` and dispatch `execute(args, ctx)` via `callback.call`.
---@param name string
---@param opts {access?: (fun(args: table, ctx?: table): table[]), concurrency_safe?: (boolean|fun(args: table): boolean), description: (string|fun(): string), exposure?: "direct"|"deferred"|"nested", guidelines?: (string[]|fun(): string[]), idempotent?: boolean, parameters: (table|fun(model?: mare.Model): table), replace?: boolean, side_effect?: "read"|"write"|"external", snippet?: string, target?: ("local"|("fs"|"proc"|"pty")[]), timeout_ms?: (number|boolean), admit?: (fun(): boolean|string|nil), allow_nested?: boolean, command?: (table|fun(args: table, ctx: {cwd: string}): table|nil), command_tool?: boolean, display?: table, enabled?: (boolean|fun(model?: mare.Model, edit_mode?: string): boolean), examples?: table[], execute?: (fun(args: table, ctx?: mare.ToolContext): mare.ToolResult|string), external_schema?: boolean, freeform?: table, is_current?: (fun(): boolean), output_schema?: table, param_order?: string[], permission_request?: boolean, preview?: (fun(args: table, cwd?: string, target?: mare.Target, preview_pins?: table<string, string|false>): mare.Node|nil), render?: (fun(...): any), resolve_cwd?: (fun(args: table, base_cwd?: string): string), search?: table, sensitive_inputs?: string[], sort_key?: string, source?: string, summary?: (string|fun(args: table): string), terminate?: boolean, timeout_policy?: "managed", transcript?: table, unconfined?: boolean}
---@return fun()
---@return fun(): boolean
function M:register(name, opts) end

--- Register a named tool executor backend owned by the calling ctx.
---@param executor_id string
---@param definition {api_version: integer, exposures: string[], run: fun(spec: table, caller?: mare.Ctx): table}
---@return fun() dispose releases this registration
function M:register_executor(executor_id, definition) end

--- Register a search source prepared before `tool_search` reads the deferred catalog.
---@param definition {prepare: async fun(), sources?: string[]|fun(): string[]}
---@return fun() dispose releases this registration
function M:register_search_source(definition) end

--- Return the tool-result error code constants owned by the `tools` service.
---@return table<string, string>
function M:result_codes() end

--- Monotonic tool registry revision counter.
---@return integer
function M:revision() end

--- Send structured output blocks over a channel returned by `output_channel`.
---@param channel {close: fun()}
---@param blocks table<string, any>[]
---@param opts? {cancel?: mare.Token?, [string]: any}
---@return {error?: string, status: "accepted"|"rejected", [string]: any}
function M:send_output(channel, blocks, opts) end

--- Re-register a copy of a tool returned by `get`; revoked with its exact parent version.
---@param name string
---@param def table
---@return fun()
---@return fun(): boolean
function M:shadow(name, def) end

--- Return the default shell configuration (`mare.ShellConfig|nil, err?`) for model commands.
---@return mare.ShellConfig|nil
---@return string?
function M:shell() end

--- Build `(shell, args, input?, env?)` for executing a shell command string; merge `env` (a script too long for the Windows command line) into the spawn environment.
---@param cmd string
---@return string
---@return string[]
---@return string?
---@return table<string,string>?
function M:shell_command(cmd) end

--- Return `(side_effect, idempotent, unconfined)` classification for tool `name`.
---@param name string
---@return "read"|"write"|"external"
---@return boolean
---@return boolean
function M:side_effect(name) end

--- Prompt snippets for tools enabled for the given model, in registration order.
---@param model? mare.Model
---@return {guidelines?: string[], name: string, snippet: string, [string]: any}[]
function M:snippets(model) end

--- Bump the tool registry generation (for example after deferred tool loading changes).
---@return table
function M:touch() end

--- Run `fn` while holding the in-process file mutation locks for `paths` in sorted realpath order.
---@param paths string[]
---@param fn fun(): any
---@param opts? table
---@return any
function M:with_file_lock(paths, fn, opts) end

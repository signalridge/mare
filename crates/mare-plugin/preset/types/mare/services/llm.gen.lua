---@meta _
-- GENERATED from types/mare/services/contracts/llm.lua (service `llm`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.LlmService
local M = {}

--- The session's current model, or with ref any model the providers resolve (hidden ones and ids a provider serves without listing them included); never changes the selection.
---@param ref? string
---@return {available: boolean, context_window?: integer, cost?: {cache_read?: number, cache_write?: number, input?: number, output?: number}, default_effort?: string, defer_loading: boolean, edit_tool?: "apply_patch"|"replace", efforts: string[], images: boolean, max_output?: integer, model_id: string, name?: string, parameters: ({cycleable?: boolean, default?: any, name?: string, options: ({cost?: number|table, name?: string, tooltip?: string, value: any})[], parameter_id: string, statusline?: any, tooltip?: string, type?: string, values: any[], visible?: any})[], provider: string, ready: boolean, ready_reason?: string, reasoning: boolean, ref: string, route?: string, route_error?: string, unavailable_reason?: string, wire_route?: string}
function M:get_model(ref) end

--- Every visible model with its abilities, sorted by ref.
---@return {data: ({available: boolean, context_window?: integer, cost?: {cache_read?: number, cache_write?: number, input?: number, output?: number}, default_effort?: string, defer_loading: boolean, edit_tool?: "apply_patch"|"replace", efforts: string[], images: boolean, max_output?: integer, model_id: string, name?: string, parameters: ({cycleable?: boolean, default?: any, name?: string, options: ({cost?: number|table, name?: string, tooltip?: string, value: any})[], parameter_id: string, statusline?: any, tooltip?: string, type?: string, values: any[], visible?: any})[], provider: string, ready: boolean, ready_reason?: string, reasoning: boolean, ref: string, route?: string, route_error?: string, unavailable_reason?: string, wire_route?: string})[]}
function M:list_models() end

--- Providers and their masked login state; never a secret value.
---@return {data: {account?: string, expires?: number, hint?: string, label?: string, logged_in: boolean, method?: string, no_key?: boolean, overridden: string[], provider: string, source?: string}[]}
function M:list_providers() end

--- Run a provider's login. Without key the flow is interactive and needs a connected UI; Lua callers may pass their own say/ask/choose functions.
---@param provider string
---@param opts? {key?: string, method?: "chatgpt"|"device"|"api_key"|"auto", ask?: (fun(title: string, opts?: table): string|nil), choose?: (fun(title: string, items: table[]): integer|nil), say?: fun(text: string)}
---@return table
function M:login(provider, opts) end

--- Remove every stored credential of a provider (revoked first where possible); kept lists the environment and config sources that cannot be removed here.
---@param provider string
---@return {kept: string[], removed: string[], warnings: string[]}
function M:logout(provider) end

--- Register an LLM provider (`provider`, `default_model?`, `models?`, `replace?`) and optional remote `stream` callback; released on disposer/release or disconnect.
---@param opts {default_model?: string, models?: ({adaptive?: boolean, context_window?: number, context_window_measured?: boolean, cost?: {cache_read?: number, cache_write?: number, input?: number, output?: number}, defer_loading?: boolean, edit_tool?: string, effort_map?: table<string, any>, efforts?: string[], hidden?: boolean, images?: boolean, input?: string[], max_output?: number, max_output_default?: boolean, model_id: string, name?: string, params?: table<string, any>, protocol?: string, reasoning?: boolean, reasoning_default?: boolean, reasoning_summary?: boolean, replay_unsigned_thinking?: boolean, route?: string, thinking_level?: boolean, truncation?: table<string, any>, unavailable?: string|boolean, verbosity?: string})[], provider: string, replace?: boolean, aliases?: table, auth_keys?: string[], auth_mode?: (fun(): (string|nil)|string), catalog?: (fun(for_fetch?: boolean): table), catalog_scope?: (fun(): string), catalog_target?: (fun(): table), compact?: (fun(req: table): table|nil, string|nil), default_context?: integer, default_max_output?: integer, default_reasoning?: boolean, defer_loading?: boolean, endpoint?: (fun(req: mare.LlmRequest): table), errors?: table, hosted_tools?: table, is_configured?: (fun(): boolean), label?: string, list_models?: (fun(): table[]), login?: (fun(lio?: table)|table), login_io_fn?: (fun(lio?: table)), login_label?: string, model_defaults?: table, model_routes?: table<string, string>, models_dev?: (string|boolean), models_dev_routes?: boolean, no_key?: boolean, oauth_key?: string, oauth_label?: string, on_unauthorized?: (fun(err: table, info?: table): boolean|nil), prepare?: fun(model: mare.Model, opts: table), revoke?: fun(), route?: string, routes?: table<string, boolean>, stream?: (fun(req: mare.LlmRequest, sink: fun(ev: mare.StreamEvent)): mare.Message), tool_id_policy?: table, unavailable_for?: (fun(model: mare.Model): string|nil), warm_url?: (fun(): string), wire?: string}
---@return fun() dispose releases this registration
function M:register_provider(opts) end

--- Set the reasoning effort of the current model. target session|global (default global) decides whether it is remembered; scope_name names an override scope; also_global updates the unscoped value as well.
---@param effort string
---@param opts? {also_global?: boolean, save?: boolean, scope_name?: string, target?: "session"|"global"}
---@return table
function M:set_effort(effort, opts) end

--- Select a model after admitting its context budget; target session keeps the default, global (the default) also saves it. A compaction error keeps the old selection.
---@param ref string
---@param opts? {save?: boolean, target?: "session"|"global"}
---@return {available: boolean, context_window?: integer, cost?: {cache_read?: number, cache_write?: number, input?: number, output?: number}, default_effort?: string, defer_loading: boolean, edit_tool?: "apply_patch"|"replace", efforts: string[], images: boolean, max_output?: integer, model_id: string, name?: string, parameters: ({cycleable?: boolean, default?: any, name?: string, options: ({cost?: number|table, name?: string, tooltip?: string, value: any})[], parameter_id: string, statusline?: any, tooltip?: string, type?: string, values: any[], visible?: any})[], provider: string, ready: boolean, ready_reason?: string, reasoning: boolean, ref: string, route?: string, route_error?: string, unavailable_reason?: string, wire_route?: string}
function M:set_model(ref, opts) end

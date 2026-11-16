---@meta _
-- GENERATED from types/mare/services/contracts/llm.lua (service `llm`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.LlmService
local M = {}

--- The session's current model, or with ref any model the providers resolve (hidden ones and ids a provider serves without listing them included); never changes the selection.
---@param ref? string
---@return {available: boolean, context_window?: integer, cost?: {cache_read?: number, cache_write?: number, input?: number, output?: number}, default_effort?: string, defer_loading: boolean, edit_tool?: "apply_patch"|"replace", efforts: string[], id: string, images: boolean, max_output?: integer, name?: string, parameters: ({cycleable?: boolean, default?: any, id: string, name?: string, options: ({cost?: number|table, name?: string, tooltip?: string, value: any})[], statusline?: any, tooltip?: string, type?: string, values: any[], visible?: any})[], provider: string, ready: boolean, ready_reason?: string, realtime: boolean, reasoning: boolean, ref: string, route?: string, route_error?: string, unavailable_reason?: string, video: boolean, wire_route?: string}
function M:get_model(ref) end

--- Every visible model with its abilities, sorted by ref.
---@return {data: ({available: boolean, context_window?: integer, cost?: {cache_read?: number, cache_write?: number, input?: number, output?: number}, default_effort?: string, defer_loading: boolean, edit_tool?: "apply_patch"|"replace", efforts: string[], id: string, images: boolean, max_output?: integer, name?: string, parameters: ({cycleable?: boolean, default?: any, id: string, name?: string, options: ({cost?: number|table, name?: string, tooltip?: string, value: any})[], statusline?: any, tooltip?: string, type?: string, values: any[], visible?: any})[], provider: string, ready: boolean, ready_reason?: string, realtime: boolean, reasoning: boolean, ref: string, route?: string, route_error?: string, unavailable_reason?: string, video: boolean, wire_route?: string})[], next_cursor?: string}
function M:list_models() end

--- Providers and their masked login state; never a secret value.
---@return {data: {account?: string, expires?: number, hint?: string, label?: string, logged_in: boolean, method?: string, no_key?: boolean, overridden: string[], provider: string, source?: string}[], next_cursor?: string}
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

--- Set the reasoning effort of the current model. persistence session|global (default global) decides whether it is remembered; scope names an override scope; also_global updates the unscoped value as well.
---@param effort string
---@param opts? {also_global?: boolean, persistence?: "session"|"global", save?: boolean, scope?: string}
---@return table
function M:set_effort(effort, opts) end

--- Select a model after admitting its context budget; scope session keeps the default, global (the default) also saves it. A compaction error keeps the old selection.
---@param ref string
---@param opts? {save?: boolean, scope?: "session"|"global"}
---@return {available: boolean, context_window?: integer, cost?: {cache_read?: number, cache_write?: number, input?: number, output?: number}, default_effort?: string, defer_loading: boolean, edit_tool?: "apply_patch"|"replace", efforts: string[], id: string, images: boolean, max_output?: integer, name?: string, parameters: ({cycleable?: boolean, default?: any, id: string, name?: string, options: ({cost?: number|table, name?: string, tooltip?: string, value: any})[], statusline?: any, tooltip?: string, type?: string, values: any[], visible?: any})[], provider: string, ready: boolean, ready_reason?: string, realtime: boolean, reasoning: boolean, ref: string, route?: string, route_error?: string, unavailable_reason?: string, video: boolean, wire_route?: string}
function M:set_model(ref, opts) end

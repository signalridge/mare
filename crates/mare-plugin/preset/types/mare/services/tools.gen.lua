---@meta _
-- GENERATED from types/mare/services/contracts/tools.lua (service `tools`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.ToolsService
local M = {}

--- Register a tool owned by the caller; released on disposer/release or disconnect. Remote registrations force `unconfined = true` and dispatch `execute(args, ctx)` via `callback.call`.
---@param name string
---@param opts {access?: (fun(args: table, ctx?: table): table[]), concurrency_safe?: (boolean|fun(args: table): boolean), description: (string|fun(): string), exposure?: "direct"|"deferred"|"nested", guidelines?: (string[]|fun(): string[]), idempotent?: boolean, parameters: (table|fun(model?: mare.Model): table), side_effect?: "read"|"write"|"external", snippet?: string, timeout_ms?: (number|boolean), admit?: (fun(): boolean|string|nil), allow_nested?: boolean, command?: table, command_tool?: boolean, defer?: boolean, defer_loading?: boolean, display?: table, enabled?: (boolean|fun(model?: mare.Model): boolean), examples?: table[], execute?: (fun(args: table, ctx?: mare.ToolContext): mare.ToolResult|string), freeform?: table, is_current?: (fun(): boolean), output_schema?: table, param_order?: string[], permission_request?: boolean, render?: (fun(...): any), search?: table, sensitive_inputs?: string[], summary?: (string|fun(args: table): string), terminate?: boolean, timeout_policy?: "managed", unconfined?: boolean}
---@return fun() dispose releases this registration
function M:register(name, opts) end

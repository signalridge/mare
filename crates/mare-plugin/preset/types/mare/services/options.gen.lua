---@meta _
-- GENERATED from types/mare/services/contracts/options.lua (service `options`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class (exact) mare.OptionsService
local M = {}

--- Read effective options (or descriptors when opts.describe is true) with live service overrides and shared sensitive-path redaction.
---@param keys? string[]
---@param opts? {describe?: boolean}
---@return table<string, any>
---@async
function M:get(keys, opts) end

--- Validate and transactionally commit a batch of option updates (core options, llm model/effort, and plugins.<plugin>.<option>); pre-commit validation or owner refusal attempts full rollback and raises invalid_arguments (reporting any unconfirmed compensation keys in the message), while post-commit plugin reload failure keeps committed plugin changes, compensates earlier non-plugin writes where possible, and raises options.reload_failed with data = { kind = 'reload_failed', committed = true | string[], plugins = string[], rolled_back? = string[], unconfirmed? = string[] } (committed is true for pure-plugin batches or the committed key list in mixed batches; optional rolled_back and unconfirmed are omitted when empty, with any rollback/compensation or owner settle failures recorded in unconfirmed; sensitive values are omitted).
---@param values table<string, any>
---@param opts? {validate_only?: boolean}
---@return table
---@async
function M:set(values, opts) end

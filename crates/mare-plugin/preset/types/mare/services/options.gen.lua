---@meta _
-- GENERATED from types/mare/services/contracts/options.lua (service `options`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.OptionsService
local M = {}

--- Read effective options (or descriptors when opts.describe is true) with live service overrides and shared sensitive-path redaction.
---@param keys? string[]
---@param opts? {describe?: boolean}
---@return table<string, any>
---@async
function M:get(keys, opts) end

--- Validate, apply, and publish a batch of option updates (core options, llm model/effort, and plugins.<plugin>.<option>); validation errors raise invalid_arguments without applying, apply failures report the error and unapplied keys without rolling back prior applied options, and post-commit plugin reload failure raises options.reload_failed with data = { kind = 'reload_failed', committed = true, plugins = string[] } (sensitive values are omitted).
---@param values table<string, any>
---@param opts? {validate_only?: boolean}
---@return table
---@async
function M:set(values, opts) end

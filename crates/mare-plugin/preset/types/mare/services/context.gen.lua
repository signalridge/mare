---@meta _
-- GENERATED from types/mare/services/contracts/context.lua (service `context`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.ContextService
local M = {}

--- Register a prompt section (`name`, `order`, `text`, `when`, `scope`, ...); released with the caller or returned disposer.
---@param def mare.PromptSection
---@return fun() dispose releases this registration
function M:section(def) end

--- Hide a section by name in every scope until released; sections registered under that name later stay hidden too.
---@param name string
---@return fun() dispose releases this registration
function M:suppress(name) end

--- Hide non-required runtime sections (`runtime = true`, not `required = true`) in the matching layer until released.
---@param opts? {agent?: string, scope?: "global"|"user"|"agent"}
---@return fun() dispose releases this registration
function M:suppress_runtime(opts) end

--- Register a `{{name}}` for interpolated sections (name: ^[a-z][a-z0-9_]*$) until released.
---@param name string
---@param fn fun(info: {agent?: string, model?: table, scope: string}): any
---@return fun() dispose releases this registration
function M:variable(name, fn) end

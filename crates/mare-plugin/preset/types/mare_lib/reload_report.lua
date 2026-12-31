---@meta mare_lib.reload_report
-- Shared formatting helpers for `ctx.kernel:reload_report` results and reload error messages.

---@class mare_lib.ReloadReport
---@field applied? string[]
---@field started? string[]
---@field failures? string[]
---@field failed_plugins? string[]
---@field restored? string[]
---@field kept? string[]
---@field pending? string[]

---@class mare_lib.reload_report
local M = {}

--- Strip traceback/runtime/kernel prefixes and sanitize a reload error value.
---@param err any
---@return string
function M.clean_error(err) end

--- Format one plugin's reload failure line with whether its previous version remains active.
--- Stays English unless `translate = true` (model-facing reports must remain English).
---@param name string
---@param active boolean
---@param detail string
---@param translate? boolean
---@return string
function M.format_plugin_failure(name, active, detail, translate) end

--- Collect formatted failure lines for a reload report (ordering `target` first when present),
--- returning `(lines, target_failed)`. Stays English unless `translate = true`.
---@param report? mare_lib.ReloadReport
---@param target? string
---@param translate? boolean
---@return string[] lines
---@return boolean target_failed
function M.collect_failure_lines(report, target, translate) end

return M

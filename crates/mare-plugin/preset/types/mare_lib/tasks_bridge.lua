---@meta mare_lib.tasks_bridge
-- Shared host bridge between task lifecycle tracking and companion built-in UI plugins.

---@class mare_lib.TasksBridge
---@field counts fun(): integer, integer, table|nil
---@field active_approval fun(): table|nil
---@field approval_queue fun(): table[]
---@field sync_approvals fun(asking?: table|nil, pending?: table[])
---@field by_subagent fun(subagent_id: string): table|nil
---@field has_workflow_parent fun(subagent_id: string): boolean
---@field all fun(): table[]
---@field on_redraw fun(cb: fun()): fun()
---@field current_view fun(): table|nil
---@field close_view fun(): boolean
---@field open_task fun(task_id: string, opts?: table): boolean
---@field open_subagent fun(subagent_id: string, opts?: table): boolean

---@class mare_lib.tasks_bridge
local M = {}

---@return mare_lib.TasksBridge|nil
function M.get() end

---@param bridge mare_lib.TasksBridge|nil
function M.set(bridge) end

---@param bridge mare_lib.TasksBridge
function M.clear_if(bridge) end

return M

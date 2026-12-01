---@meta mare_lib.transcript_projector
-- Shared message, tool-call, notification, and child-session projection helpers.

---@class mare_lib.transcript_projector
local M = {}

---@param message table
---@return string
function M.user_text(message) end

---@param message table
---@return string|nil
function M.notification_visible_text(message) end

---@param call table
---@return table, string|nil
function M.unwrap_call_tool(call) end

---@param tools_svc any
---@param call table
---@return table|nil
function M.tool_transcript_policy(tools_svc, call) end

---@param policy table|nil
---@param call table
---@param result any
---@param extra? table
---@return boolean
function M.should_suppress_result(policy, call, result, extra) end

---@param entries table[]
---@param opts? table
---@return mare.Node
function M.project_entries(entries, opts) end

---@param snap table
---@param opts? table
---@return mare.Node
function M.project_snapshot(snap, opts) end

return M

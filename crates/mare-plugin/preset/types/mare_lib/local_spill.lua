---@meta mare_lib.local_spill
-- Recognize direct non-symlinked entries inside the active session's local spill directory.

---@class mare_lib.local_spill
local M = {}

---@param session_id? string
---@return string|nil
function M.session_spill_dir(session_id) end

---@param raw_path any
---@param session_id? string
---@return boolean
function M.is_local_spill_path(raw_path, session_id) end

return M

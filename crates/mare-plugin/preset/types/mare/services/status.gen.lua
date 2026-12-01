---@meta _
-- GENERATED from types/mare/services/contracts/status.lua (service `status`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class (exact) mare.StatusService
local M = {}

--- The current unified agent status.
---@return mare.Status
function M:get() end

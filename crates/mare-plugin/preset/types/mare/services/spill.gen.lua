---@meta _
-- GENERATED from types/mare/services/contracts/spill.lua (service `spill`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.SpillService
local M = {}

--- Registered spill storage backends, with which one is currently selected.
---@return {data: {name: string, selected: boolean}[], next_cursor?: string}
function M:list_backends() end

--- Read a UTF-8 text page (default) or base64 byte page (`encoding = "base64"`) from a session-owned spill handle.
---@param handle string
---@param opts? {cursor?: integer, encoding?: "text"|"base64", limit?: integer, offset?: integer}
---@return {content?: string, data_base64?: string, more: boolean, next_byte: integer, size?: integer}
function M:read(handle, opts) end

--- Register a named spill backend; removed automatically on disposal.
---@param name string
---@param backend mare.LocalSpill
---@return fun() dispose releases this registration
function M:register(name, backend) end

--- Invalidate and remove a session-owned spill handle.
---@param handle string
---@return table
function M:remove(handle) end

--- Persist UTF-8 text (`content`) or strict padded base64 bytes (`data_base64`, max 8 MiB decoded) in the active session's spill storage.
---@param opts? {backend?: string, content?: string, data_base64?: string}
---@return {handle: string, size: integer}
function M:save(opts) end

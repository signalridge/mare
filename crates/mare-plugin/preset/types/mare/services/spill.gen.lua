---@meta _
-- GENERATED from types/mare/services/contracts/spill.lua (service `spill`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.SpillService
local M = {}

--- Invalidate and delete a session-owned spill object.
---@param spill_id string
---@return table
function M:delete(spill_id) end

--- Registered spill storage backends, with which one is currently selected.
---@return {data: {name: string, selected: boolean}[]}
function M:list_backends() end

--- Read a UTF-8 text page (default) or base64 byte page (`encoding = "base64"`) from a session-owned spill object.
---@param spill_id string
---@param opts? {encoding?: "text"|"base64", limit?: integer, offset?: integer}
---@return {content?: string, data_base64?: string, next_offset?: integer, size?: integer}
function M:read(spill_id, opts) end

--- Register a named spill backend; removed automatically on disposal.
---@param name string
---@param backend mare.LocalSpill
---@return fun() dispose releases this registration
function M:register(name, backend) end

--- Persist UTF-8 text (`content`) or strict padded base64 bytes (`data_base64`, max 8 MiB decoded) in the active session's spill storage.
---@param opts? {backend?: string, content?: string, data_base64?: string}
---@return {size: integer, spill_id: string}
function M:save(opts) end

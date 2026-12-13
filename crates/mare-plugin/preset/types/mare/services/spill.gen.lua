---@meta _
-- GENERATED from types/mare/services/contracts/spill.lua (service `spill`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.SpillService
local M = {}

--- Invalidate and delete a session-owned spill object.
---@param spill_id string
---@return table
function M:delete(spill_id) end

--- Delete a spill object owned by an explicit `session_id` (Lua-only).
---@param session_id string
---@param spill_id string
---@return boolean
function M:delete_owned(session_id, spill_id) end

--- Whether `child_session_id` equals or inherits from `ancestor_session_id` (Lua-only).
---@param child_session_id string
---@param ancestor_session_id string
---@return boolean
function M:inherits(child_session_id, ancestor_session_id) end

--- Read a UTF-8 text page (default) or base64 byte page (`encoding = "base64"`) from a session-owned spill object.
---@param spill_id string
---@param opts? {encoding?: "text"|"base64", limit?: integer, offset?: integer}
---@return {content?: string, data_base64?: string, next_offset?: integer, size?: integer}
function M:read(spill_id, opts) end

--- Read raw binary bytes owned by an explicit `session_id` (Lua-only; used by UI image materializers).
---@param session_id string
---@param spill_id string
---@param opts? {offset?: integer, limit?: integer}
---@return {bytes: string, next_offset?: integer, size: integer, [string]: any}
function M:read_bytes(session_id, spill_id, opts) end

--- Read UTF-8 text owned by an explicit `session_id` (Lua-only).
---@param session_id string
---@param spill_id string
---@param opts? {offset?: integer, limit?: integer}
---@return {content: string, next_offset?: integer, [string]: any}
function M:read_owned(session_id, spill_id, opts) end

--- Persist UTF-8 text (`content`) or strict padded base64 bytes (`data_base64`, max 8 MiB decoded) in the active session's spill storage.
---@param opts? {content?: string, data_base64?: string}
---@return {size: integer, spill_id: string}
function M:save(opts) end

--- Save raw binary bytes (max 8 MiB) owned by an explicit `session_id` (Lua-only; includes host `path`).
---@param session_id string
---@param bytes string
---@param opts? mare.SpillSaveOpts
---@return mare.SpillServiceRef
function M:save_bytes(session_id, bytes, opts) end

--- Adopt a UTF-8 file by streaming from disk under `session_id` without buffering in Lua (Lua-only).
---@param session_id string
---@param src_path string
---@param opts? mare.SpillSaveFileOpts
---@return mare.SpillServiceRef
function M:save_file(session_id, src_path, opts) end

--- Save UTF-8 text owned by an explicit `session_id` (Lua-only; includes host `path`).
---@param session_id string
---@param content string
---@param opts? mare.SpillSaveOpts
---@return mare.SpillServiceRef
function M:save_owned(session_id, content, opts) end

--- Share spill inheritance from `source_session_id` to forked `fork_session_id` (Lua-only).
---@param source_session_id string
---@param fork_session_id string
---@return nil
function M:share(source_session_id, fork_session_id) end

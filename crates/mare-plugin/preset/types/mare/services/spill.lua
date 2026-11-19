---@meta _
-- LuaLS definitions: Lua-only binary/explicit-owner methods on `ctx.spill` (entry: types/mare.lua).

---@class mare.SpillService
local SpillService = {}

--- Save UTF-8 recovery text under an explicit owning `session_id`.
---@param session_id string
---@param content string
---@param opts? mare.SpillSaveOpts|{backend?: string}
---@return mare.SpillRef & {backend: string}
function SpillService:save_owned(session_id, content, opts) end

--- Save raw binary bytes under an explicit owning `session_id`.
---@param session_id string
---@param bytes string
---@param opts? mare.SpillSaveOpts|{backend?: string}
---@return mare.SpillRef & {backend: string}
function SpillService:save_bytes(session_id, bytes, opts) end

--- Read a page of UTF-8 text from `handle` owned by `session_id`.
---@param session_id string
---@param handle string
---@param opts? {offset?: integer, limit?: integer, cursor?: integer}
---@return {content: string, more: boolean, next_byte: integer}
function SpillService:read_owned(session_id, handle, opts) end

--- Read raw bytes from `handle` owned by `session_id`.
---@param session_id string
---@param handle string
---@param opts? {cursor?: integer, limit?: integer}
---@return {bytes: string, more: boolean, next_byte: integer, size: integer}
function SpillService:read_bytes(session_id, handle, opts) end

--- Remove a stored spill handle owned by `session_id`.
---@param session_id string
---@param handle string
---@return boolean
function SpillService:remove_owned(session_id, handle) end

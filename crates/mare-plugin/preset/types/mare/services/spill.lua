---@meta _
-- LuaLS definitions: Lua-only binary/explicit-owner methods on `ctx.spill` (entry: types/mare.lua).

---@alias mare.SpillServiceRef {spill_id: string, size: integer, path: string, retrieval_hint: string, backend: string, source?: mare.SpillSource}

---@class mare.SpillService
local SpillService = {}

--- Save UTF-8 recovery text under an explicit owning `session_id`.
---@param session_id string
---@param content string
---@param opts? mare.SpillSaveOpts|{backend?: string}
---@return mare.SpillServiceRef
function SpillService:save_owned(session_id, content, opts) end

--- Save raw binary bytes under an explicit owning `session_id`.
---@param session_id string
---@param bytes string
---@param opts? mare.SpillSaveOpts|{backend?: string}
---@return mare.SpillServiceRef
function SpillService:save_bytes(session_id, bytes, opts) end

--- Read a page of UTF-8 text from `spill_id` owned by `session_id`.
---@param session_id string
---@param spill_id string
---@param opts? {offset?: integer, limit?: integer}
---@return {content: string, next_offset?: integer}
function SpillService:read_owned(session_id, spill_id, opts) end

--- Read raw bytes from `spill_id` owned by `session_id`.
---@param session_id string
---@param spill_id string
---@param opts? {offset?: integer, limit?: integer}
---@return {bytes: string, next_offset?: integer, size: integer}
function SpillService:read_bytes(session_id, spill_id, opts) end

--- Delete a stored spill object owned by `session_id`.
---@param session_id string
---@param spill_id string
---@return boolean
function SpillService:delete_owned(session_id, spill_id) end

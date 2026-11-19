---@meta _
-- GENERATED from types/mare/services/contracts/session.lua (service `session`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.SessionService
local M = {}

--- Archive a saved inactive session (and its child agent sessions) by id, unique prefix, or path.
---@param session_id string
---@return table
function M:archive(session_id) end

--- Permanently delete a saved inactive session (and its child agent sessions) by id, unique prefix, or path.
---@param session_id string
---@return table
function M:delete(session_id) end

--- Set or clear a label on a session entry (defaults to the current leaf).
---@param label string
---@param opts? {item_id?: string}
---@return {item_id: string, label?: string}
function M:label_item(label, opts) end

--- List saved sessions in the index, newest first.
---@param opts? {all?: boolean, archived?: boolean, cwd?: string, limit?: integer, loaded?: boolean, parent_session_id?: string}
---@return {data: mare.Session[], next_cursor?: string}
function M:list(opts) end

--- Restore an archived session (and its child agent sessions) by id, unique prefix, or path.
---@param session_id string
---@return table
function M:unarchive(session_id) end

--- Rename the open session (optionally guarded by expected_revision) and return its Session snapshot.
---@param name string
---@param opts? {expected_revision?: integer}
---@return mare.Session
function M:update(name, opts) end

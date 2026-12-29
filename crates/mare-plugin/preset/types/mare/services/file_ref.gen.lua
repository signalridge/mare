---@meta _
-- GENERATED from types/mare/services/contracts/file_ref.lua (service `file_ref`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.FileRefService
local M = {}

--- Fuzzy-search the session's workspace files and directories (gitignore-aware), best first. Paths are relative to the session cwd, absolute for other workspace directories, and use `/` as the separator on every platform; directories end in `/`. An empty query returns the first indexed paths.
---@param query string
---@param opts? {limit?: integer}
---@return {data: {is_directory: boolean, path: string}[], truncated?: boolean}
function M:search(query, opts) end

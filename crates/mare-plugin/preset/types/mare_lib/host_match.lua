---@meta mare_lib.host_match

---@class mare_lib.host_match
local M = {}

---@param url any
---@return string
function M.host_of(url) end

---@param host any
---@param domain string
---@return boolean
function M.host_matches(host, domain) end

return M

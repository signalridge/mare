---@meta mare_lib.dsml_strip

---@class mare_lib.dsml_strip
local M = {}

---@type table<string, string>
M.template_by_key = {}

---@type string[]
M.template_keys = {}

---@param text string
---@param pos integer
---@return table|nil
function M.match_ds_template_at(text, pos) end

---@param value any
---@return string|nil
function M.strip_dsml_arg_tail(value) end

---@param pattern string
---@param args any
---@return any
function M.clean_arguments(pattern, args) end

---@param pattern string
---@param text string
---@return string
function M.strip_leaked_text(pattern, text) end

---@param pattern string
---@param item any
---@return any
function M.clean_responses_item(pattern, item) end

return M

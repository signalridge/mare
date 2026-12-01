---@meta mare_lib.repair_tool_order
-- Keep tool results adjacent to their calls and optionally synthesize missing results.

---@generic T: table
---@param messages T[]
---@param missing_result? fun(call: table): T
---@return T[]
return function(messages, missing_result) end

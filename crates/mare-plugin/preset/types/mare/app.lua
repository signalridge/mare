---@meta _
-- LuaLS definitions: application lifecycle state (entry: types/mare.lua)

---@class mare.app
mare.app = {}

--- Whether startup `app/ready` has completed on this host.
---@return boolean
function mare.app.ready() end

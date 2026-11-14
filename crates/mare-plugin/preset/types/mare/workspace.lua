---@meta _
-- LuaLS definitions: workspace directories (entry: types/mare.lua)

---@class mare.workspace
mare.workspace = {}
--- Return the active workspace directories (primary root first).
---@return string[]
function mare.workspace.dirs() end
--- Add a workspace directory (resolved via `mare.fs.resolve`); returns true if newly added.
---@param dir string
---@return boolean
function mare.workspace.add(dir) end
--- Remove an added workspace directory (the primary root cannot be removed).
---@param dir string
---@return boolean
function mare.workspace.remove(dir) end
--- Whether path `p` lies inside any active workspace directory.
---@param p string
---@return boolean
function mare.workspace.contains(p) end

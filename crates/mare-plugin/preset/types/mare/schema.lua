---@meta _
--- Offline, bounded supported JSON Schema validation. Unsupported keywords fail at compile.
mare.schema = {}
---@class mare.ToolSchema
local Schema = {}
---@param value any strict lossless JSON value, no unsupported/cyclic Lua data
function Schema:validate(value) end
---@return table detached schema snapshot
function Schema:value() end
---@return string canonical schema JSON
function Schema:fingerprint() end
---@param schema table object-root argument schema
---@return mare.ToolSchema
function mare.schema.compile(schema) end
--- Canonical outputs may be any JSON type; does not relax argument-schema validation.
---@param schema table
---@return mare.ToolSchema
function mare.schema.compile_value(schema) end

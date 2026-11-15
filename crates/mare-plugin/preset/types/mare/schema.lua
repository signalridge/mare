---@meta _
--- Offline, bounded supported JSON Schema validation. Unsupported keywords fail at compile.
---@class mare.schema
mare.schema = {}
---@class mare.ToolSchema
local Schema = {}
---@param value any strict lossless JSON value, no unsupported/cyclic Lua data
function Schema:validate(value) end
---@return table detached schema snapshot
function Schema:value() end
---@return string canonical schema JSON
function Schema:fingerprint() end
---@class mare.OutputSchema
local OutputSchema = {}
---@return table
function OutputSchema:value() end
---@param value any
function OutputSchema:validate(value) end
---@param text string
---@return any
function OutputSchema:validate_text(text) end
--- Compile an object-root JSON Schema into a reusable tool argument validator.
---@param schema table object-root argument schema
---@return mare.ToolSchema
function mare.schema.compile(schema) end
--- Compile a tool output JSON Schema (or clone an existing `OutputSchema`).
---@param schema table|mare.OutputSchema
---@return mare.OutputSchema
function mare.schema.compile_output(schema) end
--- Canonical outputs may be any JSON type; does not relax argument-schema validation.
---@param schema table
---@return mare.ToolSchema
function mare.schema.compile_value(schema) end

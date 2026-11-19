---@meta _
--- Cells service shared types (`ctx.cells`: `mare.CellsService` in `cells.gen.lua`).

--- Configuration for mare.plugin("sandbox", options); raw VM limits are forwarded unchanged.
---@class mare.SandboxServiceConfig: mare.SandboxOptions
---@field max_message_bytes? integer 0 inherits max_bytes (default)
---@field max_output_bytes? integer 0 inherits max_bytes (default)
---@field execution_mode? "per-call"|"persistent-in-memory"|"vm-script"
---@field script_persistence? boolean
---@field max_sub_calls_per_minute? integer
---@field max_parallel_sub_calls? integer

---@class mare.CellResult
---@field cell_id string
---@field status "running"|"completed"|"failed"|"cancelled"
---@field content any[]
---@field result? any
---@field error? string
---@field stop_unconfirmed? boolean

---@meta _
-- LuaLS types for the `bus` host service (mare_kernel/plugins/bus.lua): a native
-- plugin's entry for mare events. Each call goes through the Rust entry (blocked turns, the event record,
-- the taps) and then the bus, legacy value-passing listeners included. Reached as `ctx.bus` (inject "bus").

---@class mare.BusService
local BusService = {}

--- Notify every listener in order; a failing one is reported and the rest still run. Each listener,
--- including any part that yields, finishes before the next one starts and before `emit` returns:
--- put long work in `ctx:spawn`.
---@param event string
---@param ... any the event's arguments
function BusService:emit(event, ...) end

--- Like `emit` (each listener awaited, yields included), but the first failing listener (or one past
--- its timeout_ms) raises.
---@param event string
---@param ... any
function BusService:emit_checked(event, ...) end

--- The first listener's non-nil answer (`false` included), or nil.
---@param event string
---@param ... any
---@return any
function BusService:bail(event, ...) end

--- `value` through the listeners in order (each may pass on a replacement); a failure keeps `value`.
---@generic T
---@param event string
---@param value T
---@param ... any extra arguments every listener gets
---@return T
function BusService:waterfall(event, value, ...) end

--- Like `waterfall`, but a failing listener raises instead of keeping `value`.
---@generic T
---@param event string
---@param value T
---@param ... any
---@return T
function BusService:waterfall_checked(event, value, ...) end

-- Host plugin `bus` (ck2-interface.md §14.12 ①): the one entry for a native plugin's mare events.
--
--   bus:emit(event, ...)                    every listener in order, a failure reported
--   bus:emit_checked(event, ...)            the first failure raises
--   bus:bail(event, ...) -> answer          the first non-nil answer
--   bus:waterfall(event, value, ...) -> value              (a failure keeps `value`)
--   bus:waterfall_checked(event, value, ...) -> value      (a failure raises)
--
-- Each goes through the Rust entry (prims.events.dispatch -> Kernel::emit* / bail* / waterfall*):
-- the blocked-turn check, the event record and the taps (the RPC / headless event streams, with
-- must_deliver backpressure, which a synchronous `internal/dispatch` hook could not wait for), then
-- the bus (mare_kernel/bus.lua) with mare's semantics — legacy value-passing waterfall listeners
-- included. Rule: a native plugin emits a mare event (on the public event list, or one that legacy /
-- Rust listeners still listen to) through `ctx.bus`; bare `ctx:emit` / `serial` / `waterfall` only
-- for its own in-process events with native listeners only.
--
-- A plain cordis service, not a mare.Service: its methods run in the caller's scope, so the emitter
-- is the calling plugin (prims.events.emitter), and the event's arguments pass through as they are
-- (a contract has no variadic parameters).
local cordis = require("cordis")

local BusService = cordis.class("BusService", cordis.Service)

function BusService:constructor(ctx, config)
	cordis.Service.constructor(self, ctx, "bus")
	self.dispatch = config.prims.events.dispatch
end

for _, mode in ipairs({ "emit", "emit_checked", "bail", "waterfall", "waterfall_checked" }) do
	BusService[mode] = function(self, event, ...)
		if type(event) ~= "string" then
			error(("bus:%s: the event name must be a string"):format(mode), 2)
		end
		return self.dispatch(mode, event, ...)
	end
end

return BusService

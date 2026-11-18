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

-- the bus's internals, under keys no plugin can name: the service's only readable members are
-- the five emit methods (no listener query, §14.12 ④)
local DISPATCH, QUIET = cordis.symbol("bus.dispatch"), cordis.symbol("bus.quiet")

function BusService:constructor(ctx, config)
	cordis.Service.constructor(self, ctx, "bus")
	self[DISPATCH] = config.prims.events.dispatch
	-- one closure: a method's `self` is the traced shadow, where every field read costs
	local quiet, emitter_live = config.bus.quiet, config.prims.events.emitter_live
	self[QUIET] = function(event)
		if quiet(event) then
			emitter_live()
			return true
		end
		return false
	end
end

-- The modes whose dispatch to nobody is a plain no-op: nothing listens on the tree and no tap
-- takes the event (bus.lua `bus.quiet`), so the call returns at once — an emit nothing, a
-- waterfall its value unchanged — without dispatching through Rust; only the Rust entry's emitter
-- check is kept (a closed owner cannot emit). A plugin emits unconditionally; the bus pays for it
-- only when someone is there (a stream chunk's provider/event costs nothing unobserved). `bail` and `emit_checked` always go through: the Rust entry answers a blocked turn
-- (frontend/*) or a persistent write's missing record owner with a result of its own.
local FAST = { emit = true, waterfall = true, waterfall_checked = true }

for _, mode in ipairs({ "emit", "emit_checked", "bail", "waterfall", "waterfall_checked" }) do
	BusService[mode] = function(self, event, ...)
		if type(event) ~= "string" then
			error(("bus:%s: the event name must be a string"):format(mode), 2)
		end
		if FAST[mode] and self[QUIET](event) then
			if mode == "emit" then
				return
			end
			return (...)
		end
		return self[DISPATCH](mode, event, ...)
	end
end

return BusService

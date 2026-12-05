-- The mare event bus on the cordis tree: the dispatch
-- semantics of mare's events over the root's one events service, the same bus native plugins
-- listen on. The Rust emitters (Kernel::emit*, bail*, waterfall*) check a blocked turn, record the event and feed the taps (headless/RPC event stream), then
-- dispatch here; nothing else dispatches mare events.
--
--   bus.emit(event,...) -> failures every listener in order, awaited; one failing
--                                                       does not stop the rest (returned, reported by Rust)
--   bus.emit_checked(event,...) -> nil | plugin, err the first failure stops the rest
--   bus.bail(event,...) -> value, failures the first non-nil result; a failing
--                                                       listener is reported and the next asked
--   bus.waterfall(event, value,...) -> value | nil, failures each listener is
--                                                       `function(value,..., next)` and passes on with
--                                                       `next(value,...)`; a failure keeps `value`
--   bus.waterfall_checked(event, value,...) -> value | nil, plugin, err
--
-- A listener's result is ignored by `emit` (a notification, never a bail). Policy points do not go
-- through the bus: they are the policy service's (mare_kernel/plugins/policy.lua).
local cordis = require("cordis")
local future = require("cordis.future")

-- the plugin a hook belongs to: its registrant's fiber
local function owner(hook)
	local ctx = hook and hook.ctx
	local fiber = ctx and ctx.fiber
	return fiber and fiber.name or "?"
end

local function message(err)
	return tostring(err)
end

-- one listener: it runs in the context it was registered in (a listener registered
-- under a restricted grant or a tool's sandbox stays restricted, whoever emits)
local function invoke_packed(host, hook, args, ev_copy)
	local all = table.pack(table.unpack(args, 1, args.n))
	all.n = all.n + 1
	all[all.n] = ev_copy
	return future.runSync(host, hook.scope, hook.callback, table.unpack(all, 1, all.n))
end

local function invoke_n(host, hook, ev_copy, n, a1, a2, a3, packed)
	if n <= 1 then
		return future.runSync(host, hook.scope, hook.callback, a1, ev_copy)
	elseif n == 2 then
		return future.runSync(host, hook.scope, hook.callback, a1, a2, ev_copy)
	elseif n == 3 then
		return future.runSync(host, hook.scope, hook.callback, a1, a2, a3, ev_copy)
	end
	return invoke_packed(host, hook, packed, ev_copy)
end

local EV_MT = { __metatable = "mare.EventEnvelope" }
local EV_CALL_MT = {
	__metatable = "mare.EventEnvelope",
	__call = function(self, ...)
		return self.next(...)
	end,
}

local function copy_ev(ev, event, nextFn)
	local out = {
		type = (ev and ev.type) or event,
		session_id = ev and ev.session_id or nil,
		session_epoch = ev and ev.session_epoch or nil,
		seq = ev and ev.seq or nil,
		turn_id = ev and ev.turn_id or nil,
	}
	if nextFn ~= nil then
		out.next = nextFn
		return setmetatable(out, EV_CALL_MT)
	end
	return setmetatable(out, EV_MT)
end

return function(root, prims)
	local bus = {}
	local events = root.events
	local host = root.host
	-- Cache traced method closures once: `events` is a traced service and lives for the tree's life.
	local resolve = events.resolve
	local listeners = events.listeners
	local listenerCount = events.listenerCount

	local timed = prims and prims.events and prims.events.timed
	local envelope_of = prims and prims.events and prims.events.envelope

	local function default_ev(event, arg)
		if envelope_of then
			return envelope_of(event, arg)
		end
		return { type = event }
	end

	local function resolve_fast(mode, event, ...)
		if
			type(event) == "string"
			and (event:sub(1, 9) == "internal/" or listenerCount(events, "internal/dispatch") == 0)
		then
			if listenerCount(events, event) == 0 then
				return nil, false
			end
			return listeners(events, event), false
		end
		local _, hooks, _, args = resolve(events, mode, event, ...)
		return hooks, true, args
	end

	-- one listener call on `event`, awaited and timed like the engine's
	-- (mare.profile callback timings under the event's own name)
	local function call_n(event, hook, ev_copy, n, a1, a2, a3, packed)
		if not timed then
			return cordis.await(invoke_n(host, hook, ev_copy, n, a1, a2, a3, packed))
		end
		return timed(event, owner(hook), function()
			return cordis.await(invoke_n(host, hook, ev_copy, n, a1, a2, a3, packed))
		end)
	end

	local function pack_if_needed(n, ...)
		if n >= 4 then
			return table.pack(...)
		end
		return nil
	end

	-- the plugins listening to `event`, in dispatch order (diagnostics, order tests)
	function bus.owners(event)
		local out = {}
		for _, hook in ipairs(listeners(events, event)) do
			if not hook.removed then
				out[#out + 1] = owner(hook)
			end
		end
		return out
	end

	-- Whether dispatching `event` would reach nobody: no live listener on the tree (of the event,
	-- or of every mare event through `internal/dispatch`) and no tap
	-- (RPC / headless event stream) taking it. Then a native `ctx.bus:emit` / `waterfall` is a no-op
	-- (plugins/bus.lua) and never enters Rust: not recorded, not tapped, as when a plugin skipped
	-- the dispatch for want of listeners. The taps' answer is cached per event name while every tap
	-- filter is fixed (Rust clears it when a tap is added); with a filter that reads live state (an
	-- RPC connection's subscription), it is asked each time.
	local tapped, dynamic = {}, prims.events.taps_dynamic and prims.events.taps_dynamic() or false
	function bus.taps_changed(is_dynamic)
		tapped, dynamic = {}, is_dynamic == true
	end
	function bus.quiet(event)
		-- cordis drops an event's key with its last listener (events.lua `unregister`); a mare
		-- event also reaches every `internal/dispatch` listener (events.lua `resolve`)
		if
			listenerCount(events, event) > 0
			or (event:sub(1, 9) ~= "internal/" and listenerCount(events, "internal/dispatch") > 0)
		then
			return false
		end
		if dynamic then
			return not prims.events.tapped(event)
		end
		local t = tapped[event]
		if t == nil then
			t = prims.events.tapped(event)
			tapped[event] = t
		end
		return not t
	end

	-- how many live listeners an event has on the tree (the one count the Rust `listener_count`
	-- reads)
	function bus.listener_count(event)
		return listenerCount(events, event)
	end

	local function sequence_dispatch(ev, checked, event, ...)
		local hooks, used_resolve, rargs = resolve_fast("serial", event, ...)
		if not hooks or #hooks == 0 then
			return nil
		end
		local n, a1, a2, a3, packed
		if used_resolve then
			n = rargs.n
			a1, a2, a3 = rargs[1], rargs[2], rargs[3]
			if n >= 4 then
				packed = rargs
			end
		else
			n = select("#", ...)
			a1, a2, a3 = ...
			packed = pack_if_needed(n, ...)
		end
		local ev_resolved = ev or default_ev(event, a1)
		local failures
		for i = 1, #hooks do
			local hook = hooks[i]
			if not hook.removed then
				local ok, err = pcall(call_n, event, hook, copy_ev(ev_resolved, event), n, a1, a2, a3, packed)
				if not ok then
					if checked then
						return owner(hook), message(err)
					end
					if not failures then
						failures = {}
					end
					failures[#failures + 1] = { owner(hook), message(err) }
				end
			end
		end
		return failures
	end

	function bus.emit_ev(ev, event, ...)
		return sequence_dispatch(ev, false, event, ...)
	end

	function bus.emit(event, ...)
		return sequence_dispatch(nil, false, event, ...)
	end

	function bus.emit_checked_ev(ev, event, ...)
		return sequence_dispatch(ev, true, event, ...)
	end

	function bus.emit_checked(event, ...)
		return sequence_dispatch(nil, true, event, ...)
	end

	-- the first answer that is not nil (or null) wins, `false` included (a refusal); a failing listener is reported (in the
	-- returned failures) and the next one asked, as on the old engine
	function bus.bail(event, ...)
		return bus.bail_each(nil, event, ...)
	end

	-- `before()` runs ahead of every listener (Rust: re-binding a persistence record to its
	-- session, so an earlier listener cannot strip it from a later one)
	function bus.bail_each_ev(ev, before, event, ...)
		local hooks, used_resolve, rargs = resolve_fast("bail", event, ...)
		if not hooks or #hooks == 0 then
			return nil
		end
		local n, a1, a2, a3, packed
		if used_resolve then
			n = rargs.n
			a1, a2, a3 = rargs[1], rargs[2], rargs[3]
			if n >= 4 then
				packed = rargs
			end
		else
			n = select("#", ...)
			a1, a2, a3 = ...
			packed = pack_if_needed(n, ...)
		end
		local ev_resolved = ev or default_ev(event, a1)
		local failures
		for i = 1, #hooks do
			local hook = hooks[i]
			if not hook.removed then
				if before then
					before()
				end
				local ok, result = pcall(call_n, event, hook, copy_ev(ev_resolved, event), n, a1, a2, a3, packed)
				if not ok then
					if not failures then
						failures = {}
					end
					failures[#failures + 1] = { owner(hook), message(result) }
				elseif result ~= nil and result ~= cordis.null then
					return result, failures
				end
			end
		end
		return nil, failures
	end

	function bus.bail_each(before, event, ...)
		return bus.bail_each_ev(nil, before, event, ...)
	end

	-- around form: `function(data, ev)`; `ev.next(data?)` (or calling `ev(data?)`) passes on to
	-- the rest of the chain; the first registered is outermost; past the last listener the value is
	-- the result.
	local function waterfall(ev, checked, event, ...)
		local hooks, used_resolve, rargs = resolve_fast("waterfall", event, ...)
		if not hooks or #hooks == 0 then
			if used_resolve then
				return rargs[1], nil
			end
			return (...), nil
		end
		local n, a1, a2, a3, packed
		if used_resolve then
			n = rargs.n
			a1, a2, a3 = rargs[1], rargs[2], rargs[3]
			if n >= 4 then
				packed = rargs
			end
		else
			n = select("#", ...)
			a1, a2, a3 = ...
			packed = pack_if_needed(n, ...)
		end
		local ev_resolved = ev or default_ev(event, a1)
		local scope = host.capture and host.capture() or nil
		local index = 0
		local failed
		local function dispatch(cn, ca1, ca2, ca3, cpacked)
			index = index + 1
			while hooks[index] and hooks[index].removed do
				index = index + 1
			end
			local hook = hooks[index]
			if not hook then
				return ca1
			end
			local called, rest = false, nil
			local function nextFn(...)
				if called then
					error("next() called multiple times", 2)
				end
				called = true
				local nn = select("#", ...)
				if nn > 0 then
					local na1, na2, na3 = ...
					local npacked = pack_if_needed(nn, ...)
					if scope then
						rest = scope.run(dispatch, nn, na1, na2, na3, npacked)
					else
						rest = dispatch(nn, na1, na2, na3, npacked)
					end
				elseif scope then
					rest = scope.run(dispatch, cn, ca1, ca2, ca3, cpacked)
				else
					rest = dispatch(cn, ca1, ca2, ca3, cpacked)
				end
				return rest
			end
			local ok, result =
				pcall(call_n, event, hook, copy_ev(ev_resolved, event, nextFn), cn, ca1, ca2, ca3, cpacked)
			if not ok then
				if checked then
					failed = failed or owner(hook)
					error(result, 0)
				end
				if not failed then
					failed = {}
				end
				failed[#failed + 1] = { owner(hook), message(result) }
				if called then
					return rest
				end
				return dispatch(cn, ca1, ca2, ca3, cpacked)
			end
			return result
		end
		if checked then
			local ok, result = pcall(dispatch, n, a1, a2, a3, packed)
			if ok then
				return result, nil
			end
			return nil, failed or "?", message(result)
		end
		local ok, result = pcall(dispatch, n, a1, a2, a3, packed)
		if not ok then
			if not failed then
				failed = {}
			end
			failed[#failed + 1] = { "?", message(result) }
			result = nil
		end
		return result, failed
	end

	function bus.waterfall_ev(ev, event, value, ...)
		return waterfall(ev, false, event, value, ...)
	end

	function bus.waterfall(event, value, ...)
		return waterfall(nil, false, event, value, ...)
	end

	function bus.waterfall_checked_ev(ev, event, value, ...)
		return waterfall(ev, true, event, value, ...)
	end

	function bus.waterfall_checked(event, value, ...)
		return waterfall(nil, true, event, value, ...)
	end

	return bus
end

-- The mare event bus on the cordis tree (cke-interface.md "One bus on the tree"): the dispatch
-- semantics of mare's events over the root's one events service, the same bus native plugins
-- listen on. The Rust emitters (Kernel::emit*, bail*, waterfall*, and legacy `c:emit` through
-- them) check a blocked turn, record the event and feed the taps (headless/RPC event stream), then
-- dispatch here; nothing else dispatches mare events.
--
--   bus.emit(event, ...)                 -> failures   every listener in order, awaited; one failing
--                                                       does not stop the rest (returned, reported by Rust)
--   bus.emit_checked(event, ...)         -> nil | plugin, err   the first failure stops the rest
--   bus.bail(event, ...)                 -> value, failures   the first non-nil result; a failing
--                                                       listener is reported and the next asked
--   bus.waterfall(event, value, ...)     -> value | nil, failures   each listener is
--                                                       `function(value, ..., next)` and passes on with
--                                                       `next(value, ...)`; a failure keeps `value`
--   bus.waterfall_checked(event, value, ...) -> value | nil, plugin, err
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

-- one listener: it runs in the context it was registered in (cordis-lua X1: a listener registered
-- under a restricted grant or a tool's sandbox stays restricted, whoever emits; fidelity B2-1)
local function invoke(host, hook, args, ...)
	local all = table.pack(table.unpack(args, 1, args.n))
	for i = 1, select("#", ...) do
		all.n = all.n + 1
		all[all.n] = (select(i, ...))
	end
	return future.runSync(host, hook.scope, hook.callback, table.unpack(all, 1, all.n))
end

return function(root, prims)
	local bus = {}
	local events = root.events
	local host = root.host

	-- the policy epoch (an approval's fingerprint): a listener coming or going on an event that takes
	-- part in a security decision voids approvals taken before (an ordinary one does not)
	local policy = prims and prims.events and prims.events.is_policy_event and prims.events
	local timed = prims and prims.events and prims.events.timed

	-- one listener call on `event`, awaited and timed like the engine's
	-- (mare.profile callback timings under the event's own name)
	local function call(event, hook, args, ...)
		local extra = table.pack(...)
		local function run()
			return cordis.await(invoke(host, hook, args, table.unpack(extra, 1, extra.n)))
		end
		if not timed then
			return run()
		end
		return timed(event, owner(hook), run)
	end
	if policy then
		events:on("internal/listener", function(ctx, name, listener, options)
			if type(name) ~= "string" or name:sub(1, 9) == "internal/" or not policy.is_policy_event(name) then
				return nil
			end
			local dispose = ctx.events:register(("ctx.on(%q)"):format(name), name, listener, options)
			policy.policy_changed(name)
			return setmetatable({}, {
				__call = function()
					local result = dispose()
					policy.policy_changed(name)
					return result
				end,
			})
		end)
	end

	-- every listener in order, each awaited, its result ignored (a notification, never a bail).
	-- A failure goes to `onError(err, hook)`: true goes on with the rest, false stops and raises.
	local function sequence(onError, event, ...)
		local _, hooks, _, args = events:_resolve("serial", event, ...)
		for _, hook in ipairs(hooks) do
			if not hook.removed then
				local ok, err = pcall(function()
					call(event, hook, args)
				end)
				if not ok and not onError(err, hook) then
					error(err, 0)
				end
			end
		end
	end

	-- the plugins listening to `event`, in dispatch order (diagnostics, order tests)
	function bus.owners(event)
		local out = {}
		for _, hook in ipairs(events._hooks[event] or {}) do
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
	-- the events service's listener table, read once: `events` is a traced service, where every read
	-- costs, and the table is the service's for its life (events.lua constructor)
	local hooks = events._hooks
	function bus.quiet(event)
		-- cordis drops an event's key with its last listener (events.lua `unregister`); a mare
		-- event also reaches every `internal/dispatch` listener (events.lua `_resolve`)
		if hooks[event] or (hooks["internal/dispatch"] and event:sub(1, 9) ~= "internal/") then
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

	-- how many live listeners an event has on the tree (the one count: legacy `has_listeners` and
	-- the Rust `listener_count` read it)
	function bus.listener_count(event)
		local n = 0
		for _, hook in ipairs(events._hooks[event] or {}) do
			if not hook.removed then
				n = n + 1
			end
		end
		return n
	end

	-- an event used as a decision point the policy service does not list (a plugin's or a test's
	-- own point): its ordinary listeners vote, each in the context it was registered in
	function bus.voters(event)
		local out = {}
		for _, hook in ipairs(events._hooks[event] or {}) do
			if not hook.removed then
				out[#out + 1] = {
					fn = function(...)
						-- timed by the Rust fold (one record per voter call)
						return cordis.await(invoke(host, hook, table.pack(...)))
					end,
					owner = owner(hook),
					-- the registration's answer time (0 = none: a host that waits for a person)
					timeout_ms = hook.timeout_ms,
				}
			end
		end
		return out
	end

	function bus.emit(event, ...)
		local failures = {}
		sequence(function(err, hook)
			failures[#failures + 1] = { owner(hook), message(err) }
			return true
		end, event, ...)
		return failures
	end

	function bus.emit_checked(event, ...)
		local plugin = "?"
		local ok, err = pcall(sequence, function(_, hook)
			plugin = owner(hook)
			return false
		end, event, ...)
		if ok then
			return nil
		end
		return plugin, message(err)
	end

	-- the first answer that is not nil (or null) wins, `false` included (a refusal); a failing listener is reported (in the
	-- returned failures) and the next one asked, as on the old engine
	function bus.bail(event, ...)
		return bus.bail_each(nil, event, ...)
	end

	-- `before()` runs ahead of every listener (Rust: re-binding a persistence record to its
	-- session, so an earlier listener cannot strip it from a later one)
	function bus.bail_each(before, event, ...)
		local _, hooks, _, args = events:_resolve("bail", event, ...)
		local failures = {}
		for _, hook in ipairs(hooks) do
			if not hook.removed then
				if before then
					before()
				end
				local ok, result = pcall(call, event, hook, args)
				if not ok then
					failures[#failures + 1] = { owner(hook), message(result) }
				elseif result ~= nil and result ~= cordis.null then
					return result, failures
				end
			end
		end
		return nil, failures
	end

	-- around form: `function(value, ..., next)`; the first registered is outermost; `next(...)`
	-- with arguments passes them on in place of the current ones, `next()` keeps them; past the
	-- last listener the value is the result

	-- Checked: a failure stops the chain and raises; `failed.owner` is the plugin of the listener
	-- that raised (the innermost one, as the error passes out through the outer listeners' `next`
	-- calls). Unchecked (the old engine's waterfall): a failing listener is recorded in
	-- `failed.list` and skipped, the value it got goes on to the rest (or, if it had already
	-- called `next`, what the rest returned is kept).
	-- The rest of the chain runs in the emitter's context (B1): a native listener runs in the
	-- context it registered in (X1), and the listeners after it, reached through its `next`, must
	-- not get that context instead of the emitter's (a tool call's frozen sandbox).
	local function waterfall(failed, checked, event, ...)
		local _, hooks, _, args = events:_resolve("waterfall", event, ...)
		local scope = host.capture and host.capture() or nil
		local index = 0
		local dispatch
		dispatch = function(current)
			index = index + 1
			while hooks[index] and hooks[index].removed do
				index = index + 1
			end
			local hook = hooks[index]
			if not hook then
				return current[1]
			end
			local called, rest = false, nil
			local function nextFn(...)
				if called then
					error("next() called multiple times", 2)
				end
				called = true
				local passed = select("#", ...) > 0 and table.pack(...) or current
				if scope then
					rest = scope.run(dispatch, passed)
				else
					rest = dispatch(passed)
				end
				return rest
			end
			local ok, result = pcall(call, event, hook, current, nextFn)
			if not ok then
				if checked then
					failed.owner = failed.owner or owner(hook)
					error(result, 0)
				end
				failed.list[#failed.list + 1] = { owner(hook), message(result) }
				if called then
					return rest
				end
				return dispatch(current)
			end
			return result
		end
		return dispatch(args)
	end

	function bus.waterfall(event, value, ...)
		local failed = { list = {} }
		local ok, result = pcall(waterfall, failed, false, event, value, ...)
		if not ok then
			failed.list[#failed.list + 1] = { "?", message(result) }
			result = nil
		end
		return result, #failed.list > 0 and failed.list or nil
	end

	function bus.waterfall_checked(event, value, ...)
		local failed = {}
		local ok, result = pcall(waterfall, failed, true, event, value, ...)
		if ok then
			return result
		end
		return nil, failed.owner or "?", message(result)
	end

	return bus
end

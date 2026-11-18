-- The transition layer (batch-10 CK-2, removed in CK-5): plugin definitions written against the
-- old Ctx userdata run as cordis components. `legacy(prims)` returns `component(def, origin)`,
-- which wraps a definition table; its `apply` receives a compat ctx (A4: a wrapper at the apply
-- boundary, not mixins over cordis's own accessors) whose old methods register on the plugin's
-- cordis fiber, so they go when it unloads. Every old name used is counted
-- (`legacy.hits`), the count CK-3 and CK-5 drive to zero.
local cordis = require("cordis")
local calls = require("mare_kernel.calls")

-- cordis' own context properties: the old Ctx had none of these, so they are returned as they
-- are, never given the old calling convention (`ctx.logger(name)`, `ctx.events`, …)
local CORDIS_BUILTINS = {
	logger = true,
	events = true,
	reflect = true,
	registry = true,
	fiber = true,
	timer = true,
	loader = true,
}

return function(prims, hooks)
	hooks = hooks or {}
	local hits = {}
	local function hit(name)
		hits[name] = (hits[name] or 0) + 1
	end
	-- the last apply error per plugin, for the failure report (cleared on a successful apply)
	local errors = {}
	-- successful applies per plugin, for the reload report (`applied`): a fiber keeps its uid
	-- across reloads, so this is how a restarted dependent shows up
	local applies = {}

	-- a service value that is not a cordis.Service keeps the old calling convention
	-- `impl.method(impl, caller, ...)`; the caller is the consumer's compat ctx
	-- `name`: the service; a poisoned session refuses its methods before the provider is looked at
	-- (prims.barrier, the kernel proxies' check), on lookup and again on the call
	local function bind(value, caller, name)
		if type(value) ~= "table" or cordis.Service.is(value) then
			return value
		end
		return setmetatable({}, {
			__index = function(_, k)
				if type(k) == "string" then
					prims.barrier(name, k)
				end
				local v = value[k]
				if type(v) ~= "function" then
					return v
				end
				return function(self, ...)
					prims.barrier(name, k)
					if rawequal(self, caller.__proxies[value]) then
						return v(value, caller, ...)
					end
					return v(self, caller, ...)
				end
			end,
			__newindex = function(_, k, v)
				value[k] = v
			end,
		})
	end

	local hidden = { host = true, _host = true, root_spawn = true }

	local compat
	function compat(ctx, def, owner, config)
		-- a reader's proxy per provided value, weak-keyed (an ephemeron: the proxy refers to its
		-- value): a withdrawn registration's value is collected, not kept one per provide
		local c = {
			name = def.name,
			config = config,
			id = owner,
			cordis = ctx,
			__proxies = setmetatable({}, { __mode = "k" }),
		}
		local optional = {}
		for _, name in ipairs(def.optional or {}) do
			optional[name] = true
		end

		-- events on the tree's one bus (CK-E): the registration is Rust's (Kernel::listen through
		-- prims.events.on: a decision point's voter, `priority > 0` first, the local channel, the
		-- answer time), made in an effect of this fiber so it goes with it. Here: the owner switch
		-- and the sticky replay (bus.on adapts value-passing listeners to its waterfall).
		local function listen(event, fn, opts)
			opts = opts or {}
			-- the listener runs as its registrant (owner): what it provides, emits or registers is
			-- attributed to that plugin, as on the old path (A2/M2 owner switch)
			local function run(...)
				return prims.owner.enter(owner, fn, ...)
			end
			local dispose = ctx:effect(function()
				return prims.events.on(owner, event, run, opts)
			end, "ctx:on(" .. tostring(event) .. ")")
			-- a one-shot lifecycle event that already fired (`app/ready`, `ui/ready`: sticky, CK-2
			-- §13; dsh appReady): the late listener runs once, now, with the same arguments
			local fired = hooks.sticky and hooks.sticky[event]
			if fired then
				local ok, err = pcall(prims.owner.enter, owner, fn, table.unpack(fired, 1, fired.n))
				if not ok and prims.handler_failed then
					prims.handler_failed(def.name, "listener for `" .. tostring(event) .. "`", tostring(err))
				end
				if opts.once then
					dispose()
				end
			end
			return function()
				dispose()
			end
		end
		function c:on(event, fn, opts)
			hit("on")
			return listen(event, fn, opts)
		end
		function c:once(event, fn, opts)
			hit("once")
			local o = {}
			for k, v in pairs(opts or {}) do
				o[k] = v
			end
			o.once = true
			return listen(event, fn, o)
		end
		-- the process-local channel is gone (ck2-interface §14.12 ②): on_local is on, and an event
		-- stays in the process because it is not on the public list (mare-protocol headless; the
		-- former local events are its PROCESS_ONLY list). Both go with legacy.
		function c:on_local(event, fn, opts)
			hit("on_local")
			return listen(event, fn, opts)
		end
		function c:declare_local()
			hit("declare_local")
		end
		-- decisions: the one Rust fold (Kernel::policy_with / rewrite: engine listeners, then the
		-- policy service's voters; an unlisted point's listeners on the bus vote), the same path the
		-- policy service's decide takes, without the contract's enum of points (custom points stay)
		for _, mode in ipairs({ "policy", "policy_with", "rewrite" }) do
			c[mode] = function(_, ...)
				hit(mode)
				return prims.events.dispatch(mode, ...)
			end
		end
		-- emit / bail / waterfall and their _checked forms through the Rust entry (the bus); the
		-- old `_local` names are the same dispatch (§14.12 ②)
		for _, name in ipairs({
			"emit",
			"emit_local",
			"emit_checked",
			"emit_checked_local",
			"bail",
			"bail_local",
			"waterfall",
			"waterfall_local",
			"waterfall_checked",
			"waterfall_checked_local",
		}) do
			local mode = name:gsub("_local$", "")
			c[name] = function(_, ...)
				hit(name)
				-- the emitter is the running scope's owner (fidelity A2), set by owner.enter
				return prims.events.dispatch(mode, ...)
			end
		end
		-- listeners are on the tree's bus; the local channel is its own event name there
		-- one count with the Rust side: the bus's channel plus a decision point's policy voters
		function c:has_listeners(event)
			return prims.events.has_listeners(event, false)
		end
		function c:has_local_listeners(event)
			return prims.events.has_listeners(event, true)
		end
		function c:policy_epoch()
			return prims.events.policy_epoch()
		end

		-- lifetime
		function c:on_dispose(fn)
			hit("on_dispose")
			-- an error is reported once, as the old path did (`kernel/error`), and does not stop
			-- the other cleanups
			ctx:effect(function()
				return function()
					local ok, err = pcall(fn)
					if not ok then
						if prims.handler_failed then
							prims.handler_failed(def.name, "cleanup", tostring(err))
						else
							error(err, 0)
						end
					end
				end
			end, "ctx:on_dispose()")
		end
		function c:after(ms, fn)
			hit("after")
			return ctx:after(ms, fn)
		end
		function c:every(ms, fn)
			hit("every")
			return ctx:every(ms, fn)
		end
		function c:spawn(fn, ...)
			hit("spawn")
			return ctx:spawn(fn, ...)
		end

		-- services: the cordis service table is the source of truth
		function c:provide(name, impl, opts)
			hit("provide")
			local contracts = ctx.reflect:get("contracts", false)
			if contracts then
				-- admission runs for this ctx's owner, also when the call comes from outside an
				-- apply (the test harness's root `C`); a refusal keeps its structured value
				-- (`{ code = "already_provided" }`), which the async enter would turn into text
				local ok, result = prims.owner.enter(owner, function()
					return pcall(contracts.provide, contracts, ctx, name, impl, opts)
				end)
				if not ok then
					error(result, 0)
				end
				return result
			end
			return ctx:provide(name, impl)
		end
		local function read(name)
			local value = ctx.reflect:get(name, false)
			if value == nil then
				return nil
			end
			local proxy = c.__proxies[value]
			if not proxy then
				proxy = bind(value, c, name)
				c.__proxies[value] = proxy
			end
			return proxy
		end
		-- `inject(name)` (old: a proxy) or the Cordis form `inject({ names }, fn)`: a child fiber
		-- that runs fn with an old-style ctx while the services are up (undone when one goes away
		-- or is replaced)
		function c:inject(arg, fn)
			if type(arg) == "table" and fn ~= nil then
				return ctx:inject(arg, function(sub)
					fn(compat(sub, def, owner, config))
				end)
			end
			hit("inject(name)")
			return read(arg)
		end
		-- the old `ctx:service(name)`: an unbound view, the caller passes itself
		-- (`view:method(caller, ...)`)
		function c:service(name)
			hit("service")
			local value = ctx.reflect:get(name, false)
			if type(value) ~= "table" or cordis.Service.is(value) then
				return value
			end
			-- one view per caller and provided value: the same provider gives the same view (callers
			-- compare them with rawequal to see whether the provider changed, e.g.
			-- session/store_switch.lua), a new provision gives a new one
			local views = rawget(c, "__views")
			if not views then
				views = setmetatable({}, { __mode = "k" })
				rawset(c, "__views", views)
			end
			if views[value] then
				return views[value]
			end
			local view
			view = setmetatable({}, {
				__index = function(_, k)
					local v = value[k]
					if type(v) ~= "function" then
						return v
					end
					return function(self, ...)
						if rawequal(self, view) then
							return v(value, ...)
						end
						return v(self, ...)
					end
				end,
			})
			views[value] = view
			return view
		end
		-- the JSON-shaped service call by name (contracts, mare-api): same access, arguments and
		-- structured errors as the Ctx userdata's `ctx:call_service`
		function c:call_service(name, method, args, opts)
			hit("call_service")
			local caller = prims.contracts.caller(owner)
			return caller.call_service(caller, name, method, args, opts)
		end
		function c:provides(name)
			return ctx.kernel:provides(name)
		end
		function c:with_service(name, fn)
			hit("with_service")
			-- the scope handed to `fn` is an old-style ctx too, over the follower's sub-context
			local fiber = ctx:inject({ name }, function(sub)
				fn(read(name), compat(sub, def, owner, config))
			end)
			return function()
				fiber:dispose()
			end
		end
		function c:permitted(service, method)
			return mare.contracts.permitted(service, method)
		end
		function c:validate(service, method, value)
			return mare.contracts.validate(service, method, value)
		end

		-- introspection and reload (the `kernel` host plugin's job once written)
		function c:log(level, msg)
			return prims.owner.enter(owner, mare.log, level, msg)
		end
		-- the `kernel` host plugin's service (fable §1.1)
		function c:reload(name)
			hit("reload")
			return ctx.kernel:reload(name)
		end
		function c:reload_barrier()
			return ctx.kernel:reload_barrier()
		end
		function c:plugins()
			hit("plugins")
			return ctx.kernel:plugins()
		end
		function c:problems()
			hit("problems")
			return ctx.kernel:problems()
		end
		function c:is_builtin()
			return ctx.kernel:is_builtin(def.name)
		end
		function c:profile_mark(label)
			return mare.profile.mark(label)
		end
		function c:profile()
			return mare.profile.report()
		end
		function c:slow_callbacks()
			return mare.profile.slow_callbacks()
		end
		function c:callback_timings(limit)
			return mare.profile.callback_timings(limit)
		end

		-- `ctx.<service>` for the definition's inject and optional names
		return setmetatable(c, {
			__index = function(_, k)
				-- the old Ctx had no host: the cordis context's host facade is not forwarded
				-- (fidelity B2-1; cordis-native components see only the facade)
				if type(k) ~= "string" or hidden[k] then
					return nil
				end
				if optional[k] then
					hit("optional")
					return read(k)
				end
				local ok, value = pcall(function()
					return ctx[k]
				end)
				if ok and value ~= nil and CORDIS_BUILTINS[k] then
					return value
				end
				if ok and value ~= nil then
					local proxy = c.__proxies[value]
					if not proxy then
						proxy = bind(value, c, k)
						c.__proxies[value] = proxy
					end
					return proxy
				end
				-- the old Ctx read any service by name, declared or not (counted: CK-3 declares them)
				hit("undeclared " .. k)
				return read(k)
			end,
		})
	end

	---A cordis component for an old-style definition table.
	local function component(def, origin)
		-- A8: every component injects the host plugins its mixins read (`ctx:after/every/spawn`
		-- read `task`); upstream's mixin accessors resolve through the consumer's inject
		local inject
		if def.cordis == true then
			-- a native definition (`cordis = true`) declares what it reads, `task`/`kernel`
			-- included; every name is required, as upstream (optional services: ctx:inject({ name }, fn))
			inject = def.inject
		else
			inject = { "task", "kernel" }
			for _, name in ipairs(def.inject or {}) do
				if name ~= "task" and name ~= "kernel" then
					inject[#inject + 1] = name
				end
			end
		end
		local apply = def.apply
		return {
			name = def.name,
			inject = inject,
			provide = def.provide,
			apply = function(ctx, config)
				-- the plugin's lua/ dir, again on every apply: the previous fiber's unload dropped it
				-- together with its modules (unload_modules), possibly after this definition's
				-- component was built
				if prims.module_dir then
					prims.module_dir(def.name)
				end
				local owner = prims.owner.open(def.name, origin or "builtin")
				-- the row's fiber acts for this owner from now on (calls.owners: a remote service
				-- called during the apply already sees its caller)
				calls.owners[ctx.fiber] = owner
				ctx:effect(function()
					return function()
						calls.owners[ctx.fiber] = nil
						prims.owner.close(owner)
						-- its modules go with it (the next apply requires their current files)
						if prims.unload_modules then
							prims.unload_modules(def.name)
						end
					end
				end, "owner")
				if not apply then
					if prims.mark_active then
						prims.mark_active(def.name, owner, config)
					end
					applies[def.name] = (applies[def.name] or 0) + 1
					return
				end
				-- `cordis = true`: a native definition gets the cordis ctx itself, no compat layer
				-- (CK-3 migration switch; removed with this file once every built-in is native)
				local c = def.cordis == true and ctx or compat(ctx, def, owner, config)
				errors[def.name] = nil
				local ok, result = pcall(prims.owner.enter, owner, apply, c, config)
				if not ok then
					errors[def.name] = tostring(type(result) == "table" and result.message or result)
					error(result, 0)
				end
				applies[def.name] = (applies[def.name] or 0) + 1
				-- interim: the kernel's active set follows the fiber (prims.mark_active)
				if prims.mark_active then
					prims.mark_active(def.name, owner, config)
					ctx:effect(function()
						return function()
							prims.mark_active(def.name, nil)
						end
					end, "active")
				end
				return result
			end,
		}
	end

	-- `compat` is exported for the test harness only (booted.test_ctx): the tests' root `C`
	return { component = component, compat = compat, hits = hits, errors = errors, applies = applies }
end

-- The kernel's startup fragment (batch-10 CK-0 T5): the cordis host on mare.task and the root
-- context. `prims` are kernel-internal primitives passed in from Rust (lua_env/cordis_host.rs,
-- Kernel::cordis_boot); they are never a global or a module, so plugins cannot get at the
-- host and cannot build a second tree.
--
--   prims.capture() -> scope   the running code's execution context (peer grant + tool context)
--   scope:is_current()         whether that is the context running now
--   scope:run(fn, ...)         call fn in that context and wait for it (async)
--   scope:spawn(fn)            start fn as a task in that context
--   prims.spawn_root(fn)       start fn as a task in the host's own context, owned by no plugin
return function(prims)
	local cordis = require("cordis")

	local host = {}

	-- the library's own tasks (job-queue drainers, deferred starts): host context, no owner
	function host.spawn(fn)
		prims.spawn_root(fn)
	end

	-- a latch is a cancellation token: cancel wakes the waiters without resuming them inline
	function host.latch()
		local token = mare.task.token()
		return {
			-- the mare token behind this latch, for host.sleep(ms, latch)
			_token = token,
			open = function()
				token:cancel()
			end,
			wait = function()
				token:wait()
			end,
		}
	end

	-- mare.task.sleep takes whole milliseconds (it truncates): round a positive fraction up so
	-- that a timer never fires before its deadline (plug-b12 #6)
	-- with a latch (api-core §1, cordis-lua v0.2.1), the sleep also ends when the latch opens:
	-- a cleared timer's task ends at once
	function host.sleep(ms, latch)
		local token = latch and latch._token
		ms = ms > 0 and math.ceil(ms) or 0
		if token then
			mare.task.sleep(ms, token)
		else
			mare.task.sleep(ms)
		end
	end

	-- monotonic milliseconds (mare.task.now is wall-clock epoch time)
	function host.now()
		return mare.task.clock()
	end

	-- extension X1: user callbacks run in the context they were registered in. prims.capture()
	-- returns one shared scope for the host's own context, so its wrapper is built once too
	-- (startup opt); every other capture gets its own
	local rootScope, rootWrapper
	local function wrap(scope)
		return {
			run = function(fn, ...)
				if scope:is_current() then
					return fn(...)
				end
				return scope:run(fn, ...)
			end,
			-- cordis-lua X3: a handle that can cancel the task (a fiber disposed while applying)
			spawn = function(fn)
				local task = scope:spawn(fn)
				return {
					cancel = function()
						task:cancel()
					end,
				}
			end,
		}
	end
	function host.capture()
		local scope = prims.capture()
		if rawequal(scope, rootScope) then
			return rootWrapper
		end
		local wrapper = wrap(scope)
		if rootScope == nil and scope:is_root() then
			rootScope, rootWrapper = scope, wrapper
		end
		return wrapper
	end

	local root = cordis.Context.new({ host = host })
	local booted = { cordis = cordis, host = host, root = root }
	-- mare-api (one bus): mare's event dispatch on the root's events service; the Rust emitters call it
	booted.bus = require("mare_kernel.bus")(root, prims)
	if not prims.rows then
		return booted -- CK-0: the host alone
	end

	-- the library's logger (load failures, cleanup errors) goes to mare's log
	-- the error a fiber's apply failed with is reported as "plugin X failed", not again here
	local function applyError(err)
		for _, rt in root.registry._internal:pairs() do
			for _, fiber in ipairs(rt.fibers:values()) do
				if fiber._error ~= nil and rawequal(fiber._error, err) then
					return true
				end
			end
		end
		return false
	end
	root.logger:exporter({
		levels = { default = cordis.LoggerLevel.WARN },
		export = function(message)
			local text = cordis.Logger.format({}, message)
			pcall(mare.log, message.type == "error" and "error" or "warn", "[" .. message.name .. "] " .. text)
			-- a plugin's error that cordis only logs (an effect cleanup that raised, a task or timer
			-- callback through the task host plugin) is shown like the kernel's own callbacks':
			-- problems, log and `kernel/error` (SPEC 3.6 part five)
			if message.type == "error" and prims.handler_failed then
				local err = message.args and message.args[1]
				if not applyError(err) then
					pcall(prims.handler_failed, message.name, "callback", text)
				end
			end
		end,
	})

	-- CK-2: host plugins, outside the plugin tree
	-- mare.Service (mare-fix, ck2-interface.md §11): built once over prims and reachable to
	-- plugins as `mare.Service` (`cordis.class("X", mare.Service)`)
	booted.Service = require("mare_kernel.service")(prims)
	if type(mare) == "table" then
		mare.Service = booted.Service
	end

	root:use(require("mare_kernel.plugins.task"), { prims = prims })
	-- mare-api (ck2-interface.md §10): contract admission and the guarded provision; `legacy` routes
	-- `ctx:provide` here
	root:use(require("mare_kernel.plugins.contracts"), { prims = prims })
	-- mare-api (CK-E): every RPC connection is a fiber; remote hooks are listeners on it
	root:use(require("mare_kernel.plugins.rpc"), { prims = prims })
	-- mare-api (§14.12 ①): `ctx.bus`, a native plugin's entry for mare events (the Rust entry: taps,
	-- blocked turns, record)
	root:use(require("mare_kernel.plugins.bus"), { prims = prims, bus = booted.bus })
	-- the `kernel` service (introspection and reload, the old Ctx methods); a mare.Service, so it
	-- comes after `mare.Service` and the contracts host plugin
	booted.kernelFiber = root:use(require("mare_kernel.plugins.kernel")(prims, booted.Service))
	-- mare-api (CK-E): security decision points as a registration service (batch-10 §2.4.3)
	booted.policyFiber = root:use(require("mare_kernel.plugins.policy")(prims, booted.Service, booted.bus))
	local hooks = {}

	-- Sticky one-shot lifecycle events (CK-2 §13, dsh appReady): once `app/ready` or `ui/ready`
	-- fired, a listener registered later through the transition layer runs once at once with the
	-- same arguments — for the deferred start only: `booted.end_sticky()` (Kernel::start_deferred,
	-- once the deferred rows started) ends it, as on the old path, so a plugin restarted by
	-- `/reload` never runs its startup again (Fable batch 11: `-r <id>` reopened <id>). Recorded by
	-- a listener of the boot fragment's own; the emitters stay where they are.
	hooks.sticky = {}
	function booted.end_sticky()
		hooks.sticky = nil
	end
	for _, event in ipairs({ "app/ready", "ui/ready" }) do
		-- the latest firing: a replay carries the arguments the event last had. On the bus
		-- directly (Kernel::listen would boot the tree, which is booting now), as an effect of the
		-- root, so closing the tree (shutdown) removes the listener too.
		root:effect(function()
			return booted.bus.on(event, function(...)
				if hooks.sticky then
					hooks.sticky[event] = table.pack(...)
				end
			end, { owner = "boot" })
		end, "sticky " .. event)
	end
	-- the same for a native listener (`ctx:on` on a cordis ctx, ck2-interface §14.10): one
	-- registered after the event fired runs once, now, with its latest arguments; a failure is
	-- reported like a listener's. Returns nil: the registration itself goes on as usual.
	root:effect(function()
		return root.events:on("internal/listener", function(ctx, name, listener)
			-- nil once the deferred rows started (booted.end_sticky): no replay after that
			local fired = type(name) == "string" and hooks.sticky and hooks.sticky[name]
			if fired then
				local ok, err = pcall(listener, table.unpack(fired, 1, fired.n))
				if not ok and prims.handler_failed then
					local fiber = ctx and ctx.fiber
					pcall(
						prims.handler_failed,
						fiber and fiber.name or "?",
						"listener for `" .. name .. "`",
						tostring(err)
					)
				end
			end
			return nil
		end)
	end, "sticky replay")

	local legacy = require("mare_kernel.legacy")(prims, hooks)
	booted.legacy = legacy
	-- the host's own fiber: the Rust host's native registrations (CK-3 steps 3, 4)
	booted.hostFiber = require("mare_kernel.host_fiber")(root, prims, legacy, booted.bus)

	-- a row's component: its lua/ dir first (now at row time, batch-10 §2.8), then the definition
	-- wrapped by the transition layer (ck2-interface.md §2)
	-- the component each plugin was last built from: what a failed reload puts back
	local components = {}
	local rowFibers = setmetatable({}, { __mode = "k" })
	local function component(row)
		prims.module_dir(row.name)
		local def = prims.definition(row.name)
		if not def then
			error("module '" .. row.name .. "' not found:", 0)
		end
		local c = legacy.component(def, row.origin)
		-- every row's fiber, weakly, by name: one whose unload is in flight has left its runtime's
		-- list, and booted.unsettled() still names it
		local apply = c.apply
		c.apply = function(ctx, ...)
			rowFibers[ctx.fiber] = row.name
			return apply(ctx, ...)
		end
		components[row.name] = c
		return c
	end
	booted.component = component

	-- The plugin tree: the `loader` host plugin (cordis-ext, ck2-interface.md §4) over the rows.
	local origins = {}
	local function rows()
		local list = prims.rows()
		for _, row in ipairs(list) do
			origins[row.id] = row.origin
		end
		return list
	end
	-- boot itself is synchronous; start / reload (async, from Rust) wait for the loader's fiber
	local loaderFiber = root:use(require("mare_kernel.plugins.loader"), {
		prims = prims,
		component = function(name)
			return component({ name = name, origin = origins[name] })
		end,
	})
	local function loader()
		cordis.await(loaderFiber)
		local service = root.reflect:get("loader", false)
		if not service then
			error(
				("the loader host plugin is not running (%s): %s"):format(
					tostring(loaderFiber.state),
					tostring(loaderFiber._error)
				),
				0
			)
		end
		return service
	end
	booted.loader = loader
	local function stateOf(id)
		for _, item in ipairs(loader():dump()) do
			if item.id == id then
				return item.state
			end
		end
	end
	local function failed()
		local out = {}
		for _, item in ipairs(loader():dump()) do
			if item.state == "FAILED" then
				local err = legacy.errors[item.id]
				out[#out + 1] = "plugin " .. item.id .. " failed" .. (err and (": " .. err) or "")
			end
		end
		return out
	end

	-- interim (until the kernel's Rust readers move to cordis): a service by name from the root,
	-- for Kernel::service when the tree runs on cordis
	-- Bounded shutdown (R7, Kernel::shutdown_until): `booted.close()` closes the tree for good
	-- (cordis-lua X2 `root:close()`) and returns its Future (the same one when called again);
	-- `booted.unsettled()` lists, by plugin name, what has not finished unloading, for Rust to
	-- report as unconfirmed when its deadline passes. A fiber leaves its runtime's list when its
	-- disposal starts, so `close()` takes a snapshot of every fiber first.
	local function nameOf(fiber)
		while fiber and fiber ~= root.fiber do
			local rt = fiber.runtime
			local name = rt and (rt.name or (type(rt.callback) == "table" and rawget(rt.callback, "name")))
			if type(name) == "string" then
				return name
			end
			-- an anonymous fiber (an inject follower, a with_service scope) is its plugin's
			fiber = fiber.parent and fiber.parent.fiber
		end
		return nil
	end
	local function snapshot()
		local out = {}
		for _, rt in root.registry._internal:pairs() do
			for _, fiber in ipairs(rt.fibers:values()) do
				out[#out + 1] = fiber
			end
		end
		return out
	end
	-- what waits now: every enabled row left PENDING, with the services it waits for (a reload's
	-- report and a config reload's, Kernel::waiting, whichever path changed the tree)
	function booted.pending()
		local out = {}
		for _, item in ipairs(loader():dump()) do
			if item.state == "PENDING" and not item.disabled then
				local waits = item.missing
				out[#out + 1] = "plugin "
					.. item.id
					.. " is waiting for "
					.. ((waits and #waits > 0) and table.concat(waits, ", ") or "a service")
			end
		end
		return out
	end

	local closing, closeSnapshot
	function booted.close()
		if not closing then
			closeSnapshot = snapshot()
			closing = root:close()
		end
		return closing
	end
	function booted.unsettled()
		local seen, out = {}, {}
		for _, fiber in ipairs(closeSnapshot or snapshot()) do
			if fiber.state ~= cordis.FiberState.DISPOSED then
				local name = nameOf(fiber) or "?"
				if not seen[name] then
					seen[name] = true
					out[#out + 1] = name
				end
			end
		end
		-- a row whose unload began before the close (a reload, a plugin turned off) is in no
		-- runtime's list any more
		for fiber, name in pairs(rowFibers) do
			if fiber.state ~= cordis.FiberState.DISPOSED and not seen[name] then
				seen[name] = true
				out[#out + 1] = name
			end
		end
		table.sort(out)
		return out
	end

	-- Test harness (tests/common `expose`, global `C`), tree mode: an old-style ctx over the root
	-- context, under an owner `<root>` like the old root Ctx. Events go to the engine the plugins'
	-- listeners are on; services are read as the transition layer reads them (a mare.Service
	-- unchanged, a plain-table provider with the caller); `C.cordis` is the native root ctx.
	-- Goes with the transition layer at the end of CK-3.
	local testCtx
	function booted.test_ctx()
		if not testCtx then
			local owner = prims.owner.open("<root>", "root")
			testCtx = legacy.compat(root, { name = "<root>" }, owner, {})
		end
		return testCtx
	end

	function booted.service(name)
		return root.reflect:get(name, false)
	end

	-- The built-in rows settle first, then the rest, as on the old path where user and project
	-- plugins applied after the built-ins. A plugin that reads a service without declaring it
	-- (the old Ctx allowed any name; counted in legacy.hits, declared by CK-3) then finds it up.
	local function start()
		local list = rows()
		local builtins = {}
		for _, row in ipairs(list) do
			if row.origin == "builtin" then
				builtins[#builtins + 1] = row
			end
		end
		if #builtins < #list then
			loader():apply_rows(builtins):await()
		end
		loader():apply_rows(list):await()
		return { failures = failed() }
	end

	-- `/reload [name]`: Rust has prepared and committed the new definitions. One plugin:
	-- `loader:replace` (its dependents reload as cordis sees the provider change; on failure the
	-- old definition is put back). All: the tree follows the new row list.
	-- `/reload [name]`: Rust has prepared and committed the new definitions; `targets` are the
	-- plugins to restart (the old path's set: the named one and its dependents, every plugin on a
	-- full reload, the changed ones on a config reload).
	-- One running plugin: `loader:replace` (its dependents follow the provider change; if the new
	-- definition fails, the old one is put back). Otherwise: the rows without the targets first
	-- (the loader disposes them and waits; cordis unloads dependents before their providers), then
	-- the whole row list, which builds each target again from its new definition and config.
	local function reload(name, targets)
		local list = rows()
		local failures = {}
		local restored, kept, pending = {}, {}, nil
		local before = {}
		for id, n in pairs(legacy.applies) do
			before[id] = n
		end
		-- rows already in the tree before this reload; one of them that never applied (a deferred
		-- plugin not started yet, CK-2 §13) and starts now is not reported as reloaded
		local old = {}
		for _, row in ipairs(loader().root.data) do
			old[row.id] = row
		end
		local targeted = {}
		for _, t in ipairs(targets or {}) do
			targeted[t] = true
		end
		local running = false
		if name then
			for _, item in ipairs(loader():dump()) do
				if item.id == name and item.state ~= nil and item.state ~= "NONE" then
					running = not item.disabled
				end
			end
		end
		if name and running then
			local prev = components[name]
			local ok, err = pcall(function()
				loader():replace(name, component({ name = name, origin = origins[name] })):await()
			end)
			if not ok then
				failures[#failures + 1] = "plugin " .. name .. " failed: " .. tostring(err)
				-- loader:replace has put the old definition back; Rust restores it too
				components[name] = prev
				if stateOf(name) == "ACTIVE" then
					restored[#restored + 1] = name
				end
			end
		else
			-- which rows restart. A user's `/reload` (Rust passes `targets`) restarts every target,
			-- as on the old path: a built-in that reads files in `apply` (themes, prompts, skills,
			-- agent definitions) picks up edited files. A rows-driven reload (config change,
			-- Kernel::apply_rows_report: no targets) restarts only the rows whose definition
			-- fingerprint changed (`row.fingerprint`: the definition source and its lua/ modules,
			-- rows.rs), as Cordis' HMR does; config changes are applied by the loader itself.
			local restart = {}
			if targets ~= nil then
				restart = targeted
			else
				for _, row in ipairs(list) do
					local prior = old[row.id]
					if prior and prior.fingerprint ~= row.fingerprint then
						restart[row.id] = true
					end
				end
			end
			-- one at a time, last row first: first the rows that are gone (the old path unloaded
			-- them before reloading), then the targets
			local current = {}
			for _, row in ipairs(loader().root.data) do
				current[#current + 1] = row
			end
			local present = {}
			for _, row in ipairs(list) do
				present[row.id] = true
			end
			local function leave(pick)
				for i = #current, 1, -1 do
					if pick(current[i].id) then
						table.remove(current, i)
						-- a copy: the loader keeps the list it is given as its own row data
						loader():apply_rows(table.move(current, 1, #current, 1, {})):await()
					end
				end
			end
			local prev = {}
			for id in pairs(restart) do
				prev[id] = components[id]
			end
			leave(function(id)
				return not present[id]
			end)
			leave(function(id)
				return restart[id]
			end)
			loader():apply_rows(list):await()
			-- a restarted plugin whose new definition fails (FAILED) runs on its previous one again
			-- (SPEC §3.6: the last good definition keeps running; `restored`). One left PENDING
			-- waits for a service nobody provides: Cordis semantics, not a failure; it stays and is
			-- reported in `pending` with what it waits for (an inject cycle never gets here: the
			-- host refuses it before the switch). Rows are taken in order: putting one back can let
			-- a later one start on its own.
			for _, row in ipairs(list) do
				local id = row.id
				local state = restart[id] and stateOf(id)
				if state == "FAILED" and prev[id] and not row.disabled then
					local err = legacy.errors[id]
					failures[#failures + 1] = "plugin " .. id .. " failed" .. (err and (": " .. err) or "")
					pcall(function()
						loader():replace(id, prev[id]):await()
					end)
					if stateOf(id) == "ACTIVE" then
						components[id] = prev[id]
						restored[#restored + 1] = id
						-- the fingerprint it ran under before this reload: the next rows-driven
						-- reload sees the new definition as changed and retries it
						row.fingerprint = old[id] and old[id].fingerprint
					end
				end
			end
		end
		pending = booted.pending()
		for _, f in ipairs(failed()) do
			failures[#failures + 1] = f
		end
		-- applied: every plugin that applied again during this reload and runs now (a restarted
		-- dependent included), in row order; a plugin put back on a definition it already ran
		-- counts only when it was re-enabled (`restored`)
		local keptSet = {}
		for _, id in ipairs(kept) do
			keptSet[id] = true
		end
		local applied = {}
		for _, row in ipairs(list) do
			local id = row.id
			local firstStart = old[id] ~= nil and before[id] == nil
			if
				not keptSet[id]
				and not firstStart
				and (legacy.applies[id] or 0) > (before[id] or 0)
				and stateOf(id) == "ACTIVE"
			then
				applied[#applied + 1] = id
			end
		end
		return { applied = applied, failures = failures, restored = restored, kept = kept, pending = pending }
	end
	-- CK-1 M3: start and reload run in the host's own context (prims.run_root), so the fibers they
	-- build capture the root scope, never the grant of whoever triggered the reload
	local function inRoot(fn)
		return function(...)
			if prims.run_root then
				return prims.run_root(fn, ...)
			end
			return fn(...)
		end
	end
	booted.start = inRoot(start)
	booted.reload = inRoot(reload)
	hooks.reload = booted.reload

	return booted
end

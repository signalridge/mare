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
	function host.sleep(ms)
		if ms > 0 then
			mare.task.sleep(math.ceil(ms))
		else
			mare.task.sleep(0)
		end
	end

	-- monotonic milliseconds (mare.task.now is wall-clock epoch time)
	function host.now()
		return mare.task.clock()
	end

	-- extension X1: user callbacks run in the context they were registered in
	function host.capture()
		local scope = prims.capture()
		return {
			run = function(fn, ...)
				if scope:is_current() then
					return fn(...)
				end
				return scope:run(fn, ...)
			end,
			spawn = function(fn)
				scope:spawn(fn)
			end,
		}
	end

	local root = cordis.Context.new({ host = host })
	local booted = { cordis = cordis, host = host, root = root }
	if not prims.rows then
		return booted -- CK-0: the host alone
	end

	-- CK-2: host plugins, outside the plugin tree
	root:use(require("mare_kernel.plugins.task"))
	local hooks = {}
	local legacy = require("mare_kernel.legacy")(prims, hooks)
	booted.legacy = legacy

	-- a row's component: its lua/ dir first (now at row time, batch-10 §2.8), then the definition
	-- wrapped by the transition layer (ck2-interface.md §2)
	local function component(row)
		prims.module_dir(row.name)
		local def = prims.definition(row.name)
		if not def then
			error("module '" .. row.name .. "' not found:", 0)
		end
		return legacy.component(def, row.origin)
	end
	booted.component = component

	-- The plugin tree. Interim until the loader host plugin (cordis-ext) takes over
	-- (ck2-interface.md §4): one fiber per enabled row, in row order (batch-10 §6.2 T11 fallback).
	local fibers, configs = {}, {}
	local function key(config)
		local ok, s = pcall(mare.json.encode, config)
		return ok and s or tostring(config)
	end
	local function settle(list)
		local failures = {}
		for _, f in ipairs(list) do
			local ok, err = pcall(cordis.await, f:await())
			if not ok then
				failures[#failures + 1] = "plugin " .. f.name .. " failed: " .. tostring(err)
			end
		end
		return failures
	end
	local function use(row)
		local ok, f = pcall(root.use, root, component(row), row.config)
		if not ok then
			return nil, "plugin " .. row.name .. " failed: " .. tostring(f)
		end
		fibers[row.id], configs[row.id] = f, key(row.config)
		return f
	end

	function booted.start()
		local started, failures = {}, {}
		for _, row in ipairs(prims.rows()) do
			if not row.disabled then
				local f, err = use(row)
				started[#started + 1] = f
				failures[#failures + 1] = err
			end
		end
		for _, e in ipairs(settle(started)) do
			failures[#failures + 1] = e
		end
		return { failures = failures }
	end

	-- `/reload [name]`: Rust has prepared and committed the new definitions. One plugin: dispose
	-- its fiber and start the new definition (its dependents reload as cordis sees the provider
	-- change). All: start, update or dispose fibers to match the new row list.
	function booted.reload(name)
		local applied, failures, touched = {}, {}, {}
		for _, row in ipairs(prims.rows()) do
			local old = fibers[row.id]
			if name == nil or row.id == name then
				if row.disabled then
					if old then
						cordis.await(old:dispose())
						fibers[row.id] = nil
					end
				elseif name ~= nil or not old or configs[row.id] ~= key(row.config) then
					if old then
						cordis.await(old:dispose())
					end
					local f, err = use(row)
					if f then
						touched[#touched + 1] = f
						applied[#applied + 1] = row.name
					else
						failures[#failures + 1] = err
					end
				end
			end
		end
		for _, e in ipairs(settle(touched)) do
			failures[#failures + 1] = e
		end
		return { applied = applied, failures = failures }
	end
	hooks.reload = booted.reload

	return booted
end

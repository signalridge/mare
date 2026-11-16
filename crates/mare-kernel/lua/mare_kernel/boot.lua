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
	return { cordis = cordis, host = host, root = root }
end

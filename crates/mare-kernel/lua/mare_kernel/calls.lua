-- What the service guards share (service.lua for mare.Service, rpc.lua): coded error values (SPEC 5.8.1: `{ code, message }`, printed "code: message") and
-- the caller's fiber, to refuse a call made through a context that has gone away.
local cordis = require("cordis")

local M = {}

-- Service instances that have passed contract admission, with the name they were admitted under;
-- weak keys (do not extend their lifetime).
M.admitted = setmetatable({}, { __mode = "k" })

local UNLOADING, DISPOSED = cordis.FiberState.UNLOADING, cordis.FiberState.DISPOSED

local ERROR = {
	__tostring = function(e)
		return e.code .. ": " .. e.message
	end,
}

---A coded error value.
function M.coded(code, message)
	return setmetatable({ code = code, message = message }, ERROR)
end

---The caller's fiber and cordis ctx, when the caller is a cordis ctx.
function M.caller_fiber(caller)
	if type(caller) ~= "table" or not cordis.Context.is(caller) then
		return nil
	end
	return caller.fiber, caller
end

---Resolve `(conn_id, owner_id)` walking `M.fibers_up(fiber)` nearest-first.
function M.resolve_caller(fiber, rpc_ids)
	local conn_id, owner_id
	for f in M.fibers_up(fiber) do
		if not conn_id and rpc_ids then
			conn_id = rpc_ids[f]
		end
		if not owner_id then
			owner_id = conn_id or M.owners[f]
		end
		if conn_id and owner_id then
			break
		end
	end
	return conn_id, owner_id
end

---Enter `owner_id` (no-op when nil) while invoking `fn`, propagating Lua errors cleanly.
function M.as_owner(prims, owner_id, fn)
	if not owner_id then
		return fn()
	end
	local results = prims.owner.enter(owner_id, function()
		return table.pack(pcall(fn))
	end)
	if not results[1] then
		error(results[2], 0)
	end
	return table.unpack(results, 2, results.n)
end

---The fibers from `fiber` up, nearest first, as an iterator. The walk ends at `stop` (exclusive) and
---at the root: a fiber without a runtime, or one whose parent context's fiber is itself (cordis'
---root, fiber.lua `Fiber.__get.name`).
function M.fibers_up(fiber, stop)
	return function()
		local current = fiber
		if not current or current == stop or not current.runtime then
			return nil
		end
		local parent = current.parent and current.parent.fiber
		fiber = not rawequal(parent, current) and parent or nil
		return current
	end
end

---The name of the plugin a fiber belongs to: the nearest fiber up to `stop` (exclusive) whose
---runtime is named (a row, a host plugin, an rpc connection); an anonymous fiber (an inject
---follower, a with_service scope, a child service) is its plugin's.
function M.plugin_of(fiber, stop)
	for f in M.fibers_up(fiber, stop) do
		local rt = f.runtime
		local name = rt.name or (type(rt.callback) == "table" and rawget(rt.callback, "name"))
		if type(name) == "string" then
			return name
		end
	end
	return nil
end

---The owner record of each plugin row's fiber, from the row's `prims.owner.open` (before its
---apply runs) to its close; weak, a disposed fiber drops out. A caller's owner is the first fiber
---up its chain (fibers_up) that has one: a child service or follower is its row's.
M.owners = setmetatable({}, { __mode = "k" })

---One slot per service (SPEC 3.2): a name already provided in `ctx` is refused with a code, never
---with cordis's message text (mare.Service's constructor).
function M.refuse_taken(ctx, name, level)
	if ctx.reflect:_getImpl(name, false) then
		error(M.coded("already_provided", ("service `%s` is already provided"):format(name)), level + 1)
	end
end

---Whether a fiber has gone (or is going) away.
function M.inactive(fiber)
	return fiber.uid == nil or fiber.state == UNLOADING or fiber.state == DISPOSED
end

---Format a cordis/Lua error value into a message string.
function M.error_message(err)
	return tostring(type(err) == "table" and err.message or err)
end

---Visit every fiber currently in `root`'s registry (`root` is any cordis Context).
function M.each_fiber(root, fn)
	for _, rt in root.registry._internal:pairs() do
		for _, fiber in ipairs(rt.fibers:values()) do
			fn(fiber)
		end
	end
end

---Whether `fiber` is a child component (`ctx:plugin(Service)` or named component) rather than an
---anonymous `ctx:inject` follower.
function M.is_child_component(fiber)
	local rt = fiber.runtime
	return rt ~= nil and (rt.name ~= nil or cordis.class.is(rt.callback) or fiber.provisions:size() > 0)
end

return M

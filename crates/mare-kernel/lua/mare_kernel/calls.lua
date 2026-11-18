-- What the service guards share (contracts.lua for plain-table providers, service.lua for
-- mare.Service): coded error values (SPEC 5.8.1: `{ code, message }`, printed "code: message") and
-- the caller's fiber, to refuse a call made through a context that has gone away.
local cordis = require("cordis")

local M = {}

local UNLOADING, DISPOSED = 5, 4

local ERROR = {
	__tostring = function(e)
		return e.code .. ": " .. e.message
	end,
}

---A coded error value.
function M.coded(code, message)
	return setmetatable({ code = code, message = message }, ERROR)
end

---The caller's fiber and cordis ctx, when the caller is a plugin context (a legacy compat ctx or a
---cordis ctx).
function M.caller_fiber(caller)
	if type(caller) ~= "table" then
		return nil
	end
	local ctx = rawget(caller, "cordis") or (cordis.Context.is(caller) and caller) or nil
	return ctx and ctx.fiber, ctx
end

---The name of the plugin a fiber belongs to: the nearest fiber up to `stop` (exclusive) whose
---runtime is named (a row, a host plugin, an rpc connection); an anonymous fiber (an inject
---follower, a with_service scope, a child service) is its plugin's.
function M.plugin_of(fiber, stop)
	while fiber and fiber ~= stop do
		local rt = fiber.runtime
		local name = rt and (rt.name or (type(rt.callback) == "table" and rawget(rt.callback, "name")))
		if type(name) == "string" then
			return name
		end
		fiber = fiber.parent and fiber.parent.fiber
	end
	return nil
end

---Whether a fiber has gone (or is going) away.
function M.inactive(fiber)
	return fiber.uid == nil or fiber.state == UNLOADING or fiber.state == DISPOSED
end

return M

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
M.ERROR = ERROR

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

---Whether a fiber has gone (or is going) away.
function M.inactive(fiber)
	return fiber.uid == nil or fiber.state == UNLOADING or fiber.state == DISPOSED
end

return M

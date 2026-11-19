-- Host plugin `host_internal`: host-internal capabilities (`set_session_identity`,
-- `request_lease`) exposed as a non-public `cordis.Service` (not on global `mare`, not in
-- `types/`), whose underlying Rust primitives verify the consumer context's fiber owner belongs
-- to the authorized built-in plugin (`session` / `agent`) — even when invoked indirectly inside a
-- name-only service call triggered by another built-in (e.g. `ui` -> `agent` / `session`).
local cordis = require("cordis")
local calls = require("mare_kernel.calls")

local function consumer_owner(self)
	local ctx = type(self) == "table" and self.ctx or nil
	local fiber = calls.caller_fiber(ctx)
	for f in calls.fibers_up(fiber) do
		local owner = calls.owners[f]
		if owner ~= nil then
			return owner
		end
	end
	return nil
end

return function(prims)
	local call = prims.host_internal_call
	local enter = prims.owner.enter
	local HostInternalService = cordis.class("HostInternalService", cordis.Service)

	function HostInternalService:constructor(ctx)
		cordis.Service.constructor(self, ctx, "host_internal")
	end

	function HostInternalService:set_session_identity(id)
		local owner = consumer_owner(self)
		if owner == nil then
			error("permission denied: host-internal `session` capability is restricted to built-in `session` plugin", 2)
		end
		return enter(owner, call, "session", "set_session_identity", id)
	end

	function HostInternalService:request_lease()
		local owner = consumer_owner(self)
		if owner == nil then
			error("permission denied: host-internal `agent` capability is restricted to built-in `agent` plugin", 2)
		end
		return enter(owner, call, "agent", "request_lease")
	end

	return HostInternalService
end

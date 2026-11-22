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

local function assert_owner(self, plugin_name)
	local owner = consumer_owner(self)
	if owner == nil then
		error(
			("permission denied: host-internal `%s` capability is restricted to built-in `%s` plugin"):format(
				plugin_name,
				plugin_name
			),
			3
		)
	end
	return owner
end

return function(prims)
	local call = prims.host_internal_call
	local call_async = prims.host_internal_call_async
	local enter = prims.owner.enter
	local HostInternalService = cordis.class("HostInternalService", cordis.Service)

	function HostInternalService:constructor(ctx)
		cordis.Service.constructor(self, ctx, "host_internal")
	end

	local function call_internal(self, capability, plugin_label, ...)
		local owner = assert_owner(self, plugin_label)
		return enter(owner, call, plugin_label, capability, ...)
	end

	function HostInternalService:set_session_identity(id)
		return call_internal(self, "set_session_identity", "session", id)
	end

	function HostInternalService:request_lease()
		return call_internal(self, "request_lease", "agent")
	end

	function HostInternalService:baseline_read(baseline_id, part, cursor)
		return call_internal(self, "baseline_read", "baseline", baseline_id, part, cursor)
	end

	function HostInternalService:run_query(fn, ...)
		local owner = assert_owner(self, "session")
		return enter(owner, call_async, "session", "run_query", fn, ...)
	end

	function HostInternalService:mark_committed()
		return call_internal(self, "mark_committed", "agent")
	end

	function HostInternalService:register_fork_prep(fn)
		return call_internal(self, "register_fork_prep", "session", fn)
	end

	function HostInternalService:take_fork_verified_images()
		return call_internal(self, "take_fork_verified_images", "session")
	end

	function HostInternalService:caller_owner()
		return call_internal(self, "caller_owner", "session")
	end

	function HostInternalService:loaded_sessions()
		return call_internal(self, "loaded_sessions", "session")
	end

	function HostInternalService:validate_workspace_root(path)
		return call_internal(self, "validate_workspace_root", "session", path)
	end

	function HostInternalService:replace_workspace_dirs(dirs)
		return call_internal(self, "replace_workspace_dirs", "session", dirs)
	end

	function HostInternalService:check_sandbox_set(spec)
		return call_internal(self, "check_sandbox_set", "session", spec)
	end

	return HostInternalService
end

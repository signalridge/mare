-- proc: caller-owned sandboxed piped and PTY child processes (`proc.{spawn,write,resize,kill}`).
local function require_owner(caller)
	local id = require("mare_lib").caller_id(caller)
	assert(type(id) == "number", "proc handle requires an owner context")
	return id
end

local function raise_if_err(ok, code, msg)
	if ok then
		return
	end
	if type(code) == "string" and code ~= "" then
		require("mare_lib").fail("proc." .. code, tostring(msg or code))
	end
	error(tostring(msg or "proc error"), 0)
end

return {
	name = "proc",
	provide = { "proc" },
	apply = function(ctx)
		local lib = require("mare_lib")
		local owners = {}

		local function close_owner(owner_id)
			local mgr = owners[owner_id]
			if not mgr then
				return
			end
			owners[owner_id] = nil
			mgr:close_all()
		end

		local function owner_manager(caller, create)
			local owner_id = require_owner(caller)
			local mgr = owners[owner_id]
			if not mgr and create then
				mgr = mare.proc.manager()
				owners[owner_id] = mgr
				caller:effect(function()
					return function()
						close_owner(owner_id)
					end
				end, "proc owner")
			end
			return mgr, owner_id
		end

		local service = {}

		function service.spawn(_, caller, opts)
			assert(type(opts) == "table", "proc.spawn expects an options table")
			local mgr = owner_manager(caller, true)
			local ok, res, err = mgr:spawn(opts)
			raise_if_err(ok ~= nil, res, err)
			return ok
		end

		function service.write(_, caller, opts)
			assert(type(opts) == "table", "proc.write expects an options table")
			local mgr = owner_manager(caller, false)
			if not mgr then
				lib.fail("proc.invalid_arguments", "unknown process_id `" .. tostring(opts.process_id) .. "`")
			end
			local ok, code, err = mgr:write(opts)
			raise_if_err(ok, code, err)
			return {}
		end

		function service.resize(_, caller, opts)
			assert(type(opts) == "table", "proc.resize expects an options table")
			local mgr = owner_manager(caller, false)
			if not mgr then
				lib.fail("proc.invalid_arguments", "unknown process_id `" .. tostring(opts.process_id) .. "`")
			end
			local ok, code, err = mgr:resize(opts)
			raise_if_err(ok, code, err)
			return {}
		end

		function service.kill(_, caller, opts)
			assert(type(opts) == "table", "proc.kill expects an options table")
			local mgr = owner_manager(caller, false)
			if not mgr then
				lib.fail("proc.invalid_arguments", "unknown process_id `" .. tostring(opts.process_id) .. "`")
			end
			local ok, code, err = mgr:kill(opts)
			raise_if_err(ok, code, err)
			return {}
		end

		ctx:effect(function()
			return function()
				local ids = {}
				for id in pairs(owners) do
					ids[#ids + 1] = id
				end
				for _, id in ipairs(ids) do
					close_owner(id)
				end
			end
		end, "proc service")

		lib.service(ctx, "proc", service)
	end,
}

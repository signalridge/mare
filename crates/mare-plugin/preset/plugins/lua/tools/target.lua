-- tools.target: tool class classification, hiding rules, target-aware call_cwd,
-- ENV_* error formatting, and remote target resolution for the tools pipeline.
-- Part of the `tools` plugin (plugins/tools.lua), loaded lazily when a session is bound
-- to a remote environment or via pipeline_guard.

-- Capabilities provided by remote exec protocol v1 in this phase (P2a).
local REMOTE_CAPS = {
	fs = true,
	proc = true,
	pty = false,
}

local M = {}

--- Return the active remote binding `{env_id, cwd, fingerprint}` or nil when running locally.
function M.active_binding(envs)
	return envs and envs.child_binding and envs:child_binding() or nil
end

--- Classify a tool definition in the context of an execution environment.
--- Returns `"target"` (runs on bound remote target), `"local"` (local-machine only),
--- or `"independent"` (web, subagent, todo, MCP, etc.).
function M.classify(def, binding)
	if not def then
		return "independent"
	end
	local t = def.target
	if t == "local" then
		return "local"
	end
	if type(t) == "table" then
		if binding ~= nil then
			for _, cap in ipairs(t) do
				if not REMOTE_CAPS[cap] then
					return "local"
				end
			end
		end
		return "target"
	end
	-- Inference rule: any tool without `target` that declares `access` or `command_tool`
	-- touches this machine's files or processes and counts as local-machine.
	if def.access ~= nil or def.command_tool == true then
		return "local"
	end
	return "independent"
end

--- Whether a tool should be hidden from the model's tool list in this session.
function M.is_hidden(def, binding)
	if binding == nil then
		return false
	end
	return M.classify(def, binding) == "local"
end

--- Build the model-facing ENV_UNSUPPORTED refusal for a local-machine tool in a bound session.
function M.unsupported_error(tool_name, binding)
	local id = type(binding) == "table" and binding.env_id or tostring(binding or "remote")
	return {
		content = ("Tool %s works only on the user's machine and this session runs on %s."):format(
			tostring(tool_name),
			id
		),
		is_error = true,
		error_code = "ENV_UNSUPPORTED",
		refused = true,
	}
end

--- Build a target pin `{id, generation, cwd}` for snapshot hashing and approval re-checks.
function M.pin(binding, envs)
	if binding == nil then
		return nil
	end
	local cur = (envs and envs.current) and envs:current() or nil
	return {
		id = binding.env_id,
		generation = binding.fingerprint,
		cwd = binding.cwd,
		missing = (cur and cur.missing == true) or nil,
		changed = (cur and cur.changed == true) or nil,
	}
end

--- Whether two target pins match identically.
function M.same_pin(a, b)
	if a == nil and b == nil then
		return true
	end
	if type(a) ~= "table" or type(b) ~= "table" then
		return false
	end
	return a.id == b.id
		and a.generation == b.generation
		and a.cwd == b.cwd
		and (a.missing == true) == (b.missing == true)
		and (a.changed == true) == (b.changed == true)
end

--- Return a target pin for the currently active binding in `envs`, or nil when local.
function M.active_pin(envs)
	return M.pin(M.active_binding(envs), envs)
end

--- Return an ENV_CHANGED (or ENV_NOT_DECLARED) refusal when the active binding drifted from `target_pin`.
function M.check_pin_changed(target_pin, envs)
	if not target_pin then
		return nil
	end
	local cur_pin = M.active_pin(envs)
	if M.same_pin(target_pin, cur_pin) then
		return nil
	end
	if cur_pin and cur_pin.missing == true then
		return {
			content = M.format_env_error(target_pin.id, nil, "ENV_NOT_DECLARED"),
			is_error = true,
			error_code = "ENV_NOT_DECLARED",
			refused = true,
		}
	end
	return {
		content = M.format_env_error(target_pin.id, nil, "ENV_CHANGED"),
		is_error = true,
		error_code = "ENV_CHANGED",
		refused = true,
	}
end

--- Return an ENV_CHANGED (or ENV_NOT_DECLARED) refusal when drifted; otherwise emit `tool/snapshot-void`.
function M.env_changed_or_void(ctx, frozen, target_pin, envs)
	local refusal = M.check_pin_changed(target_pin, envs)
	if refusal then
		return refusal
	end
	ctx.bus:emit("tool/snapshot-void", {
		call = { id = frozen.id, name = frozen.name },
		reason = "the call changed before it ran",
	})
	return nil
end

--- Return true iff `raw_path` is inside the active session's local spill directory.
function M.is_local_spill_path(raw_path, session_id)
	return require("mare_lib.local_spill").is_local_spill_path(raw_path, session_id)
end

--- Resolve the effective working directory for a tool call.
--- For a target-aware tool in a remote-bound session, base is the bound remote cwd (never local),
--- except when `read` targets a file inside this session's local spill directory.
function M.call_cwd(def, arguments, tools, envs, session_svc)
	local binding = M.active_binding(envs)
	local base
	if binding and M.classify(def, binding) == "target" then
		local sid = session_svc and session_svc.info and session_svc:info().session_id or nil
		if def.name == "read" and type(arguments) == "table" and M.is_local_spill_path(arguments.path, sid) then
			base = mare.cwd
		else
			base = binding.cwd
		end
	else
		base = def.uses_shell_cwd and tools.cwd() or mare.cwd
	end
	if type(def.resolve_cwd) == "function" then
		return def.resolve_cwd(arguments, base)
	end
	return base
end

--- Resolve and open the bound remote target for a target-aware tool call.
--- Returns `target, nil` on success or `nil, tool_result_error` on failure.
function M.resolve_remote(envs, binding, cancel)
	if not (envs and envs.resolve) then
		return nil,
			{
				content = ("This session is bound to %s, which is no longer configured. Tell the user."):format(
					binding.env_id
				),
				is_error = true,
				error_code = "ENV_NOT_DECLARED",
				refused = true,
				_mare_not_denied = true,
			}
	end
	local target, err, code = envs:resolve(nil, cancel)
	if not target then
		local err_code = code or "ENV_OFFLINE"
		if err_code == "CANCELLED" then
			return nil, {
				content = "Tool call cancelled",
				is_error = true,
				cancelled = true,
			}
		end
		local not_denied = (err_code == "ENV_OFFLINE" or err_code == "ENV_EXECUTOR_MISSING" or err_code == "ENV_LOST")
			or nil
		return nil,
			{
				content = tostring(err or ("Could not reach " .. binding.env_id)),
				is_error = true,
				error_code = err_code,
				refused = true,
				_mare_not_denied = not_denied,
			}
	end
	return target, nil
end

--- Format a transport or environment error code returned by `Target.fs` / `Target.proc`.
---@param id string
---@param err any
---@param code? string
---@param opts? { audience?: "model"|"user", bin?: string }
---@return string
function M.format_env_error(id, err, code, opts)
	return require("mare_lib.env_error")(id, err, code, opts)
end

--- Return true when `tag` is an environment transport error code (`ENV_*`).
function M.is_env_code(tag)
	return type(tag) == "string" and tag:sub(1, 4) == "ENV_"
end

local real_roots_cache = setmetatable({}, { __mode = "k" })

local function resolve_real_root(target, p)
	if not (p and p ~= "" and target.fs and target.fs.realpath) then
		return nil
	end
	local ok, real = pcall(target.fs.realpath, p)
	if ok and type(real) == "string" and real ~= "" then
		return real
	end
	return nil
end

local function cached_real_roots(target, home, cwd)
	local epoch = target.epoch and target:epoch() or 0
	local entry = real_roots_cache[target]
	if not entry or entry.epoch ~= epoch then
		entry = { epoch = epoch, home = nil, real_home = nil, cwds = {} }
		real_roots_cache[target] = entry
	end
	local real_home
	if home and home ~= "" then
		if entry.home == home and entry.real_home then
			real_home = entry.real_home
		else
			local resolved = resolve_real_root(target, home)
			if resolved then
				-- Cache only after a real answer returns; concurrent calls may both query, and failures never stick.
				local cur = real_roots_cache[target]
				if cur and cur.epoch == epoch then
					cur.home = home
					cur.real_home = resolved
				end
				real_home = resolved
			end
		end
	end
	local real_cwd
	if cwd and cwd ~= "" then
		local cached = entry.cwds[cwd]
		if cached then
			real_cwd = cached
		else
			local resolved = resolve_real_root(target, cwd)
			if resolved then
				local cur = real_roots_cache[target]
				if cur and cur.epoch == epoch then
					cur.cwds[cwd] = resolved
				end
				real_cwd = resolved
			end
		end
	end
	return real_home, real_cwd
end

--- Guard entry for tools.pipeline_guard: refuses local-machine tools in remote-bound sessions
--- before approval, resolves the remote target for target-aware tools (except `read` of this
--- session's local spill dir), and marks remote calls unconfined with `info.environment = binding.id`.
--- Returns `refusal_or_nil, remote_target_or_nil, pin_or_nil`.
function M.prepare_guard(envs, def, call, info, cancel, session_id)
	local binding = M.active_binding(envs)
	if not binding then
		return nil, nil, nil
	end
	if
		call.name == "read"
		and type(call.arguments) == "table"
		and M.is_local_spill_path(call.arguments.path, session_id)
	then
		if type(info) == "table" then
			info.local_spill = true
		end
		return nil, nil, nil
	end
	local class = M.classify(def, binding)
	if class == "local" then
		return M.unsupported_error(call.name, binding), nil, nil
	end
	if class == "target" then
		local target, err = M.resolve_remote(envs, binding, cancel)
		if not target then
			return err, nil, nil
		end
		if type(info) == "table" then
			local tinfo = target.info and target:info() or nil
			local env_home = (tinfo and type(tinfo.home) == "string" and tinfo.home ~= "") and tinfo.home or nil
			local real_home, real_cwd = cached_real_roots(target, env_home, binding.cwd)
			info.unconfined = true
			info.environment = binding.env_id
			info.environment_home = env_home
			info.environment_real_home = real_home
			info.environment_cwd = binding.cwd
			info.environment_real_cwd = real_cwd
		end
		return nil, target, M.pin(binding, envs)
	end
	return nil, nil, nil
end

--- Return the remote target's home directory from cached `TargetInfo`, if known.
function M.env_home(target)
	if not target or target:is_local() then
		return nil
	end
	local info = target:info()
	return info and info.home or nil
end

--- Refuse if `tool/rewrite` redirected a local spill read outside this session's spill directory.
function M.check_rewrite_target(rewritten, info, session_id)
	if type(info) == "table" and info.local_spill == true then
		if type(rewritten) ~= "table" or not M.is_local_spill_path(rewritten.path, session_id) then
			return {
				content = "Tool call blocked: tool/rewrite redirected a local spill read outside the session spill directory",
				is_error = true,
				refused = true,
			}
		end
	end
	return nil
end

return M

-- session.workspace_dirs: helper for extending `workspace-write` sandbox roots on `/add-dir`
-- and refusing extra local directories when the session is bound to a remote environment.
local M = {}

--- Return the active remote binding id if the session is bound remote, else nil.
function M.remote_env_id(ctx)
	local envs = ctx and ctx.get and ctx:get("environments") or nil
	if not (envs and envs.child_binding) then
		return nil
	end
	local b = envs:child_binding()
	if type(b) == "table" and type(b.env_id) == "string" and b.env_id ~= "" and b.env_id ~= "local" then
		return b.env_id
	end
	return nil
end

--- Build a `workspace-write` SandboxSpec with `added_dirs` appended to its writable roots.
function M.build_extended_sandbox_spec(cur_pol, added_dirs)
	local spec = {
		level = cur_pol.level,
		cwd = cur_pol.cwd,
		exclude_tmpdir_env_var = cur_pol.exclude_tmpdir_env_var,
		exclude_slash_tmp = cur_pol.exclude_slash_tmp,
		readable = cur_pol.readable and table.copy(cur_pol.readable) or {},
		deny_read = cur_pol.deny_read and table.copy(cur_pol.deny_read) or {},
		restrict_read = cur_pol.restrict_read,
		reads_pinned = cur_pol.reads_pinned,
		profile = cur_pol.profile,
		network = cur_pol.network,
		unix_sockets = cur_pol.unix_sockets and table.copy(cur_pol.unix_sockets) or nil,
		accept_partial = cur_pol.accept_partial and table.copy(cur_pol.accept_partial) or nil,
	}
	if cur_pol.write ~= nil then
		local roots = table.copy(cur_pol.write)
		for _, dir_path in ipairs(added_dirs) do
			roots[#roots + 1] = dir_path
		end
		spec.write = roots
	else
		local roots = cur_pol.writable and table.copy(cur_pol.writable) or {}
		for _, dir_path in ipairs(added_dirs) do
			roots[#roots + 1] = dir_path
		end
		spec.writable = roots
	end
	return spec
end

return M

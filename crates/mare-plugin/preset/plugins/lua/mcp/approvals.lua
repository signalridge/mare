-- mcp.approvals: the approval hash (canon, byte-stable: persisted in mcp-approvals.json) and the
-- per-project enabled/disabled map;
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local read_json, write_json = D.read_json, D.write_json
	local approvals_path, disabled_path = D.approvals_path, D.disabled_path

	-- canonical JSON (sorted keys) for the approval hash. Deliberately not mare.json.encode (which
	-- sorts keys too nowadays): this hash is persisted in mcp-approvals.json, so its exact bytes
	-- must never change. They differ at the edges (a table with both list items and keys is a list
	-- here, a decoded empty JSON array is `{}` here but `[]` in encode, and encode reorders
	-- `properties` next to an `x-mare-order` key); any difference would re-ask every approval.
	local function canon(v)
		local t = type(v)
		if t == "table" then
			if #v > 0 or next(v) == nil then
				local parts = {}
				for i = 1, #v do
					parts[i] = canon(v[i])
				end
				if #v > 0 then
					return "[" .. table.concat(parts, ",") .. "]"
				end
			end
			local keys = {}
			for k in pairs(v) do
				keys[#keys + 1] = tostring(k)
			end
			table.sort(keys)
			local parts = {}
			for _, k in ipairs(keys) do
				parts[#parts + 1] = mare.json.encode(k) .. ":" .. canon(v[k])
			end
			return "{" .. table.concat(parts, ",") .. "}"
		end
		return mare.json.encode(v)
	end
	-- ---- persistent state: approvals and per-project enabled/disabled ------------------

	local function approvals()
		local j = read_json(approvals_path)
		return type(j) == "table" and type(j.approved) == "table" and j or { approved = {} }
	end
	local function disabled_map()
		local j = read_json(disabled_path)
		j = type(j) == "table" and j or {}
		j[mare.cwd] = type(j[mare.cwd]) == "table" and j[mare.cwd] or {}
		return j
	end
	local function approval_key(e)
		local r = e.raw
		local identity = {
			command = r.command,
			args = r.args,
			env = r.env,
			env_file = r.env_file,
			env_include = r.env_include,
			env_exclude = r.env_exclude,
			cwd = r.cwd,
			url = r.url,
			headers = r.headers,
			env_http_headers = r.env_http_headers,
			bearer_token = r.bearer_token,
			bearer_token_env_var = r.bearer_token_env_var,
			oauth = r.oauth,
			tls = r.tls,
			type = r.type,
			tier = r.tier,
			tools = r.tools,
			enabled_tools = r.enabled_tools,
			disabled_tools = r.disabled_tools,
		}
		return e.name .. "|" .. mare.crypto.sha256(canon(identity)):sub(1, 16)
	end
	local function needs_approval(e)
		return e.source == "project" or e.source == "env"
	end
	local function approved(e)
		return not needs_approval(e) or approvals().approved[approval_key(e)] ~= nil
	end
	local function approve(e)
		local a = approvals()
		a.approved[approval_key(e)] = mare.task.now and mare.task.now() or true
		write_json(approvals_path, a)
	end
	local function enabled(e)
		local d = disabled_map()[mare.cwd][e.name]
		if d ~= nil then
			return d == false
		end
		return e.raw.enabled ~= false
	end
	local function set_enabled(e, on)
		local m = disabled_map()
		m[mare.cwd][e.name] = not on
		write_json(disabled_path, m)
	end

	return { approved = approved, approve = approve, enabled = enabled, set_enabled = set_enabled }
end

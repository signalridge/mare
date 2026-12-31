-- changes.remote: remote-target helpers for /diff and /rewind, keeping changes.lua under its
-- size baseline. Remote entries carry `f.env` and `f.generation`; they are never read from or
-- observed against the local filesystem.
local T = mare.i18n.bind("changes")
local M = {}

function M.display_path(f, rel)
	if type(f) == "table" and type(f.env) == "string" and f.env ~= "" then
		return f.env .. ":" .. tostring(f.path)
	end
	return rel(f.path)
end

function M.read_local_only(f)
	if type(f) == "table" and type(f.env) == "string" and f.env ~= "" then
		return nil
	end
	return mare.fs.read(f.path)
end

function M.restore_targets(envs)
	local targets = {}
	if envs and envs.current then
		local ok, cur = pcall(envs.current, envs)
		if
			ok
			and type(cur) == "table"
			and type(cur.env_id) == "string"
			and cur.env_id ~= ""
			and cur.env_id ~= "local"
			and cur.target ~= nil
			and not cur.missing
			and not cur.changed
		then
			targets[cur.env_id] = cur.target
		end
	end
	return targets
end

function M.invalidate_observations(tools, r, raw_turns, targets)
	if not (tools and tools.observe) then
		return
	end
	local remote_by_label = {}
	for _, t in ipairs(raw_turns or {}) do
		for _, f in ipairs(t.files or {}) do
			if type(f.env) == "string" and f.env ~= "" then
				remote_by_label[f.env .. ":" .. tostring(f.path)] = f
			end
		end
	end
	for _, p in ipairs(r.restored or {}) do
		local rf = remote_by_label[p]
		if rf then
			local target = targets and targets[rf.env] or nil
			if target then
				pcall(tools.observe, tools, rf.path, nil, { target = target })
			end
		else
			pcall(tools.observe, tools, p)
		end
	end
end

function M.file_key(f)
	if type(f) == "table" and type(f.env) == "string" and f.env ~= "" then
		return f.env .. ":" .. tostring(f.path)
	end
	return tostring(f.path)
end

function M.format_report(r, label)
	local parts = {
		T("Rewound files to before “{label}”: {n} restored", {
			label = tostring(label),
			n = tostring(#(r.restored or {})),
		}),
	}
	if #(r.missing or {}) > 0 then
		parts[#parts + 1] = T("{n} without a backup (not restored): {paths}", {
			n = tostring(#r.missing),
			paths = table.concat(r.missing, ", "),
		})
	end
	if #(r.refused or {}) > 0 then
		parts[#parts + 1] = T("{n} refused (now a link): {paths}", {
			n = tostring(#r.refused),
			paths = table.concat(r.refused, ", "),
		})
	end
	if #(r.interleaved or {}) > 0 then
		parts[#parts + 1] = T("{n} changed by another turn in between (not restored): {paths}", {
			n = tostring(#r.interleaved),
			paths = table.concat(r.interleaved, ", "),
		})
	end
	if #(r.failed or {}) > 0 then
		local order, groups = {}, {}
		for _, x in ipairs(r.failed) do
			local err = tostring(x.error)
			if not groups[err] then
				groups[err] = {}
				order[#order + 1] = err
			end
			groups[err][#groups[err] + 1] = x.path
		end
		local f = {}
		for _, err in ipairs(order) do
			f[#f + 1] = table.concat(groups[err], ", ") .. " (" .. err .. ")"
		end
		parts[#parts + 1] = T("failed: {items}", { items = table.concat(f, ", ") })
	end
	local bad = #(r.missing or {}) + #(r.refused or {}) + #(r.interleaved or {}) + #(r.failed or {}) > 0
	return table.concat(parts, "; "), bad
end

return M

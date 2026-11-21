-- permissions.escalation: escalation requests as per-dimension increments over the preset's
-- sandbox; part of the `permissions` plugin (plugins/permissions.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local copy = D.copy
	local with_common, base_spec = D.presets.with_common, D.presets.base_spec

	---------------------------------------------------------------------------
	-- escalation requests
	---------------------------------------------------------------------------
	---------------------------------------------------------------------------
	-- per-dimension increments (SPEC §5.9 part one; Codex AdditionalPermissionProfile):
	-- inc = { all = true } | { network = true | { host, ... }, write = { abs dir, ... } }
	-- An escalation adds only what it names to the base policy; the network opens only when
	-- an increment says so explicitly.
	---------------------------------------------------------------------------
	local S = mare.proc.sandbox
	local function inc_empty(inc)
		if not inc then
			return true
		end
		local network = inc.network == true or (type(inc.network) == "table" and #inc.network > 0)
		return not inc.all and not network and not (inc.write and #inc.write > 0) and not (inc.read and #inc.read > 0)
	end
	local function hosts_cover(hosts, h)
		if type(hosts) ~= "table" or #hosts == 0 then
			return false
		end
		return S.check("network", h, { level = "read-only", network = { allow = hosts, allow_local = true } }) == true
	end
	--- one approved store per kind accumulates as a union
	local function inc_union(a, b)
		if inc_empty(a) then
			return b and copy(b) or {}
		end
		if inc_empty(b) then
			return copy(a)
		end
		if a.all or b.all then
			return { all = true }
		end
		local out = { write = {}, read = {} }
		if a.network == true or b.network == true then
			out.network = true
		elseif a.network or b.network then
			local net = {}
			for _, x in ipairs({ a.network or {}, b.network or {} }) do
				for _, h in ipairs(x) do
					table.insert(net, h)
				end
			end
			out.network = net
		end
		for _, x in ipairs({ a.write or {}, b.write or {} }) do
			for _, w in ipairs(x) do
				table.insert(out.write, w)
			end
		end
		for _, x in ipairs({ a.read or {}, b.read or {} }) do
			for _, r in ipairs(x) do
				table.insert(out.read, r)
			end
		end
		return out
	end
	--- the part of `req` not already inside `store` (nil when fully covered)
	local function inc_remainder(req, store)
		store = store or {}
		if req.all then
			return not store.all and { all = true } or nil
		end
		if store.all then
			return nil
		end
		local out = { write = {}, read = {} }
		if req.network == true and store.network ~= true then
			out.network = true
		elseif type(req.network) == "table" and store.network ~= true then
			local miss = {}
			for _, h in ipairs(req.network) do
				if not hosts_cover(store.network, h) then
					miss[#miss + 1] = h
				end
			end
			if #miss > 0 then
				out.network = miss
			end
		end
		for _, w in ipairs(req.write or {}) do
			if not S.within(w, store.write or {}, { stable_roots = true }) then
				table.insert(out.write, w)
			end
		end
		for _, r in ipairs(req.read or {}) do
			if not S.within(r, store.read or {}, { stable_roots = true }) then
				table.insert(out.read, r)
			end
		end
		return not inc_empty(out) and out or nil
	end
	local function workspace_root()
		local ok, phys = pcall(mare.fs.realpath, mare.cwd)
		return (ok and type(phys) == "string" and phys ~= "") and phys or mare.cwd
	end
	--- an approval narrows the request, never widens it (Codex session/mod.rs): network only
	--- if both allow it, paths only inside the request; anything unapproved is dropped
	local function inc_narrow(req, appr)
		if type(appr) ~= "table" then
			return req
		end
		if req.all then
			return appr.all and req or inc_narrow({ network = true, write = { workspace_root() } }, appr)
		end
		local out = { write = {}, read = {} }
		if appr.all then
			return copy(req)
		end
		if req.network == true then
			out.network = appr.network
		elseif type(req.network) == "table" then
			if appr.network == true then
				out.network = req.network
			elseif type(appr.network) == "table" then
				local keep = {}
				for _, h in ipairs(req.network) do
					if hosts_cover(appr.network, h) then
						keep[#keep + 1] = h
					end
				end
				for _, h in ipairs(appr.network) do
					if hosts_cover(req.network, h) then
						keep[#keep + 1] = h
					end
				end
				out.network = #keep > 0 and keep or nil
			end
		end
		for _, kind in ipairs({ "read", "write" }) do
			for _, path in ipairs(req[kind] or {}) do
				if S.within(path, appr[kind] or {}, { stable_roots = true }) then
					table.insert(out[kind], path)
				end
				for _, allowed in ipairs(appr[kind] or {}) do
					if S.within(allowed, { path }, { stable_roots = true }) then
						table.insert(out[kind], allowed)
					end
				end
			end
		end
		return out
	end
	--- does the base policy already allow everything `inc` asks for?
	local function base_covers(base, inc)
		if base == false then
			return true
		end
		if inc.all then
			return false
		end
		if inc.network == true and base.network ~= true then
			return false
		end
		if type(inc.network) == "table" and base.network ~= true then
			for _, h in ipairs(inc.network) do
				if S.check("network", h, base) ~= true then
					return false
				end
			end
		end
		for _, w in ipairs(inc.write or {}) do
			if S.check("write", w .. "/.mare-probe", base) ~= true then
				return false
			end
		end
		for _, r in ipairs(inc.read or {}) do
			if S.check("read", r, base) ~= true then
				return false
			end
		end
		return true
	end
	--- base + increment → the call's spec ("danger-full-access" spelled out for `all`)
	local function apply_inc(base, inc)
		if inc.all then
			return "danger-full-access"
		end
		if base == false then
			return nil
		end
		local s = copy(base)
		if s.network == nil then
			s.network = false -- spelled out: a missing network is restricted
		end
		if inc.write and #inc.write > 0 then
			if s.level == "read-only" then
				-- only the requested paths become writable (not the workspace)
				s.level = "workspace-write"
				s.exclude_tmpdir_env_var, s.exclude_slash_tmp = true, true
				s.writable = nil
				s.write = copy(inc.write)
			else
				s.writable = s.writable or {}
				for _, w in ipairs(inc.write) do
					table.insert(s.writable, w)
				end
			end
		end
		if inc.read and #inc.read > 0 then
			s.readable = s.readable or {}
			for _, r in ipairs(inc.read) do
				table.insert(s.readable, r)
			end
		end
		if inc.network == true then
			s.network = true
		elseif type(inc.network) == "table" and s.network ~= true then
			if type(s.network) == "table" then
				s.network.allow = s.network.allow or {}
				for _, h in ipairs(inc.network) do
					table.insert(s.network.allow, h)
				end
			else
				s.network = { default = "deny", allow = copy(inc.network) }
			end
		end
		return with_common(s)
	end
	-- a path separator, and a path's parent directory: Windows paths resolve with `\` (and
	-- may mix in `/`); elsewhere `\` is an ordinary file name character
	local SEP = mare.os == "windows" and "[/\\]" or "/"
	local PARENT = mare.os == "windows" and "^(.*)[/\\][^/\\]*$" or "^(.*)/[^/]*$"
	--- `sandbox_permissions` → increment
	local function scope_inc(scope)
		if scope == "all" or scope == "danger-full-access" then
			return { all = true }
		elseif scope == "network" then
			return { network = true }
		elseif scope == "workspace-write" then
			return { write = { workspace_root() } }
		end
		local host = scope:match("^network:(.+)$")
		if host then
			return { network = { host } }
		end
		local path = scope:match("^write:(.+)$")
		if path then
			local abs = mare.fs.resolve(path)
			local st = mare.fs.stat(abs)
			-- a worktree/submodule `.git` is a pointer file: `write:.git` grants the gitdir it
			-- names (where git actually writes), not the workspace around it
			if st and st.kind ~= "dir" and abs:match(SEP .. "%.git$") then
				local ptr = mare.fs.read(abs)
				local gd = ptr and ptr:match("^%s*gitdir:%s*(.-)%s*$")
				if gd and gd ~= "" then
					if not gd:match("^/") and not gd:match("^%a:[/\\]") then
						gd = (abs:match(PARENT) or ".") .. "/" .. gd
					end
					local gst = mare.fs.stat(gd)
					if gst and gst.kind == "dir" then
						return { write = { mare.fs.realpath(gd) or mare.fs.resolve(gd) } }
					end
				end
			end
			-- a file (existing, or one the command is about to create) is checked against its
			-- parent directory: the grant is that directory
			if not st or st.kind ~= "dir" then
				abs = abs:match(PARENT) or abs
				st = mare.fs.stat(abs)
				if st and st.kind ~= "dir" then
					st = nil
				end
			end
			if not st then
				return nil, "write scope: neither " .. path .. " nor its parent directory exists"
			end
			return { write = { abs } }
		end
		return nil,
			"invalid sandbox_permissions: "
				.. tostring(scope)
				.. ' (use "network", "network:<host>", "write:<path>" or "all")'
	end
	--- human text for an increment (dialogs)
	local function inc_text(inc)
		if inc.all then
			return "all (no sandbox)"
		end
		local parts = {}
		if inc.network == true then
			parts[#parts + 1] = "network"
		elseif type(inc.network) == "table" then
			parts[#parts + 1] = "network:" .. table.concat(inc.network, ",")
		end
		for _, r in ipairs(inc.read or {}) do
			parts[#parts + 1] = "read:" .. r
		end
		for _, w in ipairs(inc.write or {}) do
			parts[#parts + 1] = "write:" .. w
		end
		return table.concat(parts, " ")
	end
	--- the base policy with only file writes widened to the workspace (an approved write
	--- under read-only): network, reads and sockets stay as they were
	local function writes_widened(base)
		return apply_inc(base, { write = { workspace_root() } })
	end
	--- widen the current preset's sandbox by one requested scope.
	--- -> spec | nil, err ; wider = whether approval is needed ; inc = the increment
	local function widen(scope)
		local base = base_spec()
		if base == false then
			return nil, nil, false -- already unrestricted: no per-call override
		end
		local inc, err = scope_inc(scope)
		if not inc then
			return nil, err
		end
		if base_covers(base, inc) then
			return base, nil, false, inc
		end
		return apply_inc(base, inc), nil, true, inc
	end

	return {
		inc_empty = inc_empty,
		apply_inc = apply_inc,
		base_covers = base_covers,
		inc_union = inc_union,
		inc_remainder = inc_remainder,
		inc_narrow = inc_narrow,
		inc_text = inc_text,
		writes_widened = writes_widened,
		widen = widen,
	}
end

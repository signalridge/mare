-- llm.auth_store: auth.json reads and writes (corrupt-file guard, lock); part of the `llm` plugin (plugins/llm.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, llm = D.ctx, D.llm

	--- auth.json helpers shared by providers (pi-style, mode 0600).
	--- read_auth() -> table (empty when the file is missing) | nil, err when it is corrupt: the
	--- file is copied to auth.json.bak and nothing is written over it (pi auth-storage.ts:
	--- a parse error keeps the file and refuses writes, instead of replacing every
	--- credential with an empty object)
	local warned_corrupt = false
	local function read_auth()
		local s = mare.fs.read(mare.paths.auth)
		if not s or s:match("^%s*$") then
			return {}
		end
		local ok, t = pcall(mare.json.decode, s)
		if ok and type(t) == "table" then
			return t
		end
		local bak = mare.paths.auth .. ".bak"
		if mare.fs.read(bak) ~= s then
			pcall(mare.fs.write, bak, s, { mode = 384, atomic = true })
		end
		local err = (
			"%s is corrupt (not valid JSON): saved credentials can't be read or changed "
			.. "until it's fixed — a copy is in %s; fix the file or delete it and log in again"
		):format(mare.paths.auth, bak)
		if not warned_corrupt then
			warned_corrupt = true
			mare.log("warn", err)
			if mare.ui.connected() then
				mare.ui.notify(err, "error")
			end
		end
		return nil, err
	end
	function llm.auth_get(_, _, key)
		-- a credential file other users can read is refused, not used (dsh credentials-local)
		local st = mare.fs.stat(mare.paths.auth)
		if st and st.mode and st.mode & 63 ~= 0 then -- 63 = 0o077
			error(
				("%s is readable by other users (mode %o): refusing to use it — run `mare doctor --fix` (or chmod 600)"):format(
					mare.paths.auth,
					st.mode
				),
				0
			)
		end
		local t = read_auth()
		return t and t[key]
	end
	--- set (value = nil removes) one entry. The read-modify-write holds the cross-process
	--- auth lock (pi auth-storage withLock) unless the caller already holds it (`opts.locked`,
	--- e.g. an OAuth refresh); a corrupt file is never overwritten.
	-- Compare the persisted credential record, including its current token generation.
	-- Never compare only account_id: a new login to the same account must also win.
	local function same(a, b)
		if type(a) ~= type(b) then
			return false
		end
		if type(a) ~= "table" then
			return a == b
		end
		for k, v in pairs(a) do
			if not same(v, b[k]) then
				return false
			end
		end
		for k in pairs(b) do
			if a[k] == nil then
				return false
			end
		end
		return true
	end
	function llm.auth_set(_, _, key, value, opts)
		local guard = not (opts and opts.locked) and mare.lock.file(mare.paths.auth .. ".lock", { timeout_ms = 30000 })
		local ok, err = pcall(function()
			local t, rerr = read_auth()
			if not t then
				error(rerr, 0)
			end
			if opts and opts.expected ~= nil and not same(t[key], opts.expected) then
				return false
			end
			t[key] = value
			assert(
				mare.fs.write(mare.paths.auth, mare.json.encode(t, { pretty = true }), { mode = 384, atomic = true })
			)
			return true
		end)
		if guard then
			guard:release()
		end
		if not ok then
			error(err, 0)
		end
		return err
	end

	return { read_auth = read_auth, same = same }
end

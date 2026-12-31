-- tools.file_guard: paths, read-before-edit observations, guarded atomic writes and file locks;
-- part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local tools = D.registry.tools

	---------------------------------------------------------------------------
	-- built-in tools
	---------------------------------------------------------------------------

	local function is_remote(target)
		return target ~= nil and not target:is_local()
	end
	local function is_env_code(code)
		return type(code) == "string" and code:sub(1, 4) == "ENV_"
	end
	---@param target mare.Target
	local function env_err_msg(target, err, code)
		return require("tools.target").format_env_error(target:id(), err, code)
	end
	local function split_posix_parent(p)
		local dir, name = p:match("^(.*)/([^/]+)$")
		if not dir then
			return nil, nil
		end
		if dir == "" then
			dir = "/"
		end
		return dir, name
	end
	local function remote_abs(p, target, base_cwd)
		return target.fs.resolve(p, base_cwd)
	end
	local function remote_short(p, target, base_cwd)
		local full = remote_abs(p or "", target, base_cwd)
		local display = full
		if type(base_cwd) == "string" and base_cwd ~= "" then
			local prefix = base_cwd == "/" and "/" or (base_cwd:gsub("/+$", "") .. "/")
			if full:sub(1, #prefix) == prefix then
				display = full:sub(#prefix + 1)
			end
		end
		return target:id() .. ":" .. display
	end
	local rel = require("mare_lib").rel
	local function short_path_for(path, target, base_cwd)
		if is_remote(target) then
			return remote_short(path, target, base_cwd)
		end
		return rel(path)
	end

	local function abs(p, target, base_cwd)
		if is_remote(target) then
			return remote_abs(p, target, base_cwd)
		end
		return mare.fs.resolve(p)
	end
	local function short(p, target, base_cwd)
		if is_remote(target) then
			return remote_short(p, target, base_cwd)
		end
		return rel(abs(p or ""))
	end

	---------------------------------------------------------------------------
	-- "read before edit" ( fs-observation-policy; on by default like
	-- before editing). `read` records the version it saw (size, mtime, content hash); edit,
	-- apply_patch and overwriting write need that record and refuse when the file changed
	-- since; new files are created without clobbering one created meanwhile. Records are per
	-- session and not persisted.
	-- Extension points: tools:observe / tools:observation, `read_before_edit = false`.
	---------------------------------------------------------------------------
	local observed = {} -- resolved path -> {kind = "present", size, mtime, hash} | {kind = "absent"}
	ctx:on("session/changed", function()
		observed = {}
	end)
	-- after compaction the content a read showed may be gone from context: a full-file write
	-- would rewrite it from memory, so it needs a new read (edit's exact old text still proves
	-- the model has the content). dim write.rs:303-307 (`WriteBinding::Compacted`)
	ctx:on("compact/completed", function(ev)
		if ev.changed then
			for _, obs in pairs(observed) do
				if obs.kind == "present" then
					obs.compacted = true
				end
			end
		end
	end)

	--- version_of(path, data?, max_bytes?, target?, base_cwd?) -> version, data | nil, nil, err, kind
	local function version_of(path, data, max_bytes, target, base_cwd)
		if is_remote(target) then
			local rpath = remote_abs(path, target, base_cwd)
			local st, serr, skind = target.fs.stat(rpath)
			if is_env_code(skind) then
				return nil, nil, serr, skind
			end
			if not st or st.kind ~= "file" then
				return nil
			end
			local err, kind
			if not data then
				data, err, kind = target.fs.read(rpath, max_bytes and { max_bytes = max_bytes } or nil)
			end
			if not data then
				return nil, nil, err, kind
			end
			return {
				kind = "present",
				size = #data,
				mtime = st.mtime,
				nlink = st.nlink,
				hash = mare.crypto.sha256(data),
			},
				data
		end
		local st = mare.fs.stat(path)
		if not st or st.kind ~= "file" then
			return nil
		end
		local err, kind
		if not data then
			data, err, kind = mare.fs.read(path, max_bytes and { max_bytes = max_bytes } or nil)
		end
		if not data then
			return nil, nil, err, kind
		end
		return { kind = "present", size = #data, mtime = st.mtime, hash = mare.crypto.sha256(data) }, data
	end

	local function path_key(path, abs_path)
		local abs = abs_path or mare.fs.resolve(path)
		local ok_rp, rp = pcall(mare.fs.resolve_path, abs)
		local ci = ok_rp and type(rp) == "table" and rp.case_insensitive == true
		local pat = mare.os == "windows" and "^(.*)[/\\]([^/\\]+)$" or "^(.*)/([^/]+)$"
		local dir, name = abs:match(pat)
		if dir == "" then
			dir = "/"
		elseif mare.os == "windows" and dir and dir:match("^%a:$") then
			dir = dir .. "\\"
		end
		local real
		if dir and name then
			local rdir = mare.fs.realpath(dir)
			local last = rdir:sub(-1)
			local sep = (last == "/" or (mare.os == "windows" and last == "\\")) and ""
				or ((mare.os == "windows" and rdir:find("\\", 1, true)) and "\\" or "/")
			real = rdir .. sep .. name
		else
			real = mare.fs.realpath(abs)
		end
		if mare.os == "windows" then
			real = real:gsub("\\", "/")
		end
		return ci and real:lower() or real, ci
	end
	local function remote_obs_key(path, target, base_cwd, realpaths)
		local rabs = remote_abs(path, target, base_cwd)
		if type(realpaths) == "table" and type(realpaths[rabs]) == "string" and realpaths[rabs] ~= "" then
			return target:id() .. ":" .. realpaths[rabs]
		end
		local real, rerr, rkind = target.fs.realpath(rabs)
		if is_env_code(rkind) then
			return nil, rerr, rkind
		end
		if real then
			if type(realpaths) == "table" then
				realpaths[rabs] = real
			end
			return target:id() .. ":" .. real
		end
		if rkind == "not_found" then
			local dir, name = split_posix_parent(rabs)
			if dir and name then
				local rdir, derr, dkind = target.fs.realpath(dir)
				if is_env_code(dkind) then
					return nil, derr, dkind
				end
				if rdir then
					local joined = (rdir == "/" and "" or rdir) .. "/" .. name
					if type(realpaths) == "table" then
						realpaths[rabs] = joined
					end
					return target:id() .. ":" .. joined
				end
			end
		end
		return target:id() .. ":" .. rabs
	end
	-- an observation belongs to the resolved path (the target of a symlink): an atomic replace
	-- keeps the record, and a hard link is a different path that must be read on its own.
	-- Remote observations are prefixed with `<env_id>:` so they never collide with local paths.
	---@param target? mare.Target
	local function obs_key(path, target, base_cwd, realpaths)
		if is_remote(target) then
			return remote_obs_key(path, target, base_cwd, realpaths)
		end
		local abs_p = mare.fs.resolve(path)
		local ok, rp = pcall(mare.fs.resolve_path, abs_p)
		if ok and type(rp) == "table" and type(rp.physical) == "string" then
			local key = rp.physical
			if mare.os == "windows" then
				key = key:gsub("\\", "/")
			end
			if rp.case_insensitive == true then
				key = key:lower()
			end
			return key
		end
		return (path_key(abs_p, abs_p))
	end
	local function record(path, obs, target, base_cwd, realpaths)
		local key, kerr, kkind = obs_key(path, target, base_cwd, realpaths)
		if not key then
			return nil, kerr, kkind
		end
		observed[key] = obs
		return true
	end

	--- observe(path, data?, opts?) — record that the agent has seen `path` now (data = its content
	--- if already read; a missing file is recorded as absent; `data == false` clears the record)
	---@param opts? {target?: mare.Target, cwd?: string, realpaths?: table<string, string>}
	function tools.observe(_, _, path, data, opts)
		local target = type(opts) == "table" and opts.target or nil
		local base_cwd = type(opts) == "table" and opts.cwd or nil
		local realpaths = type(opts) == "table" and opts.realpaths or nil
		if is_remote(target) then
			local rpath = remote_abs(path, target, base_cwd)
			if data == false then
				local key = obs_key(rpath, target, base_cwd, realpaths)
				if key then
					observed[key] = nil
				end
				return
			end
			local ver, _, _, kind = version_of(rpath, data, nil, target, base_cwd)
			if is_env_code(kind) then
				local key = target:id() .. ":" .. rpath
				observed[key] = nil
				return
			end
			record(rpath, ver or { kind = "absent" }, target, base_cwd, realpaths)
			return
		end
		path = mare.fs.resolve(path)
		if data == false then
			observed[obs_key(path)] = nil
			return
		end
		record(path, version_of(path, data) or { kind = "absent" })
	end
	--- observation(path, opts?) -> the recorded version or nil
	---@param opts? {target?: mare.Target, cwd?: string}
	function tools.observation(_, _, path, opts)
		local target = type(opts) == "table" and opts.target or nil
		local base_cwd = type(opts) == "table" and opts.cwd or nil
		local key = obs_key(path, target, base_cwd)
		return key and observed[key] or nil
	end

	local function non_regular_target_error(path, tool, target, base_cwd)
		local st, serr, skind
		if is_remote(target) then
			st, serr, skind = target.fs.stat(path)
			if is_env_code(skind) then
				return env_err_msg(target, serr, skind), skind
			end
		else
			st = mare.fs.stat(path)
		end
		if not st then
			return nil
		end
		if st.kind == "dir" then
			return ("%s %s: target is a directory (directories cannot be overwritten as files)"):format(
				tool,
				short_path_for(path, target, base_cwd)
			)
		end
		if st.kind ~= "file" then
			return ("%s %s: target is not a regular file"):format(tool, short_path_for(path, target, base_cwd))
		end
		return nil
	end

	--- guard(path, verb, tool, opts?) -> current {version, data} | nil, error message, code?. verb =
	--- "edit" (must exist and be observed) | "write" (create, or overwrite an observed file)
	---@param opts? {target?: mare.Target, cwd?: string, preview_hashes?: table<string, string|false>, realpaths?: table<string, string>}
	local function guard(path, verb, tool, opts)
		local target = type(opts) == "table" and opts.target or nil ---@type mare.Target?
		local base_cwd = type(opts) == "table" and opts.cwd or nil
		local preview_hashes = type(opts) == "table" and opts.preview_hashes or nil
		local realpaths = type(opts) == "table" and opts.realpaths or nil
		local remote = is_remote(target)
		local rtarget = target --[[@as mare.Target]]
		local label = short_path_for(path, target, base_cwd)
		-- editing loads the whole file: bounded, and only UTF-8 text (`too_large` / `not_text`); a
		-- write that replaces the file needn't understand its old bytes
		local cur, data, rerr, rkind =
			version_of(path, nil, verb == "edit" and cfg.edit_max_bytes or nil, target, base_cwd)
		if remote and is_env_code(rkind) then
			return nil, env_err_msg(rtarget, rerr, rkind), rkind
		end
		if not cur and rkind == nil then
			local kind_err, kcode = non_regular_target_error(path, tool, target, base_cwd)
			if kind_err then
				return nil, kind_err, kcode
			end
		end
		if rkind == "too_large" then
			return nil, ("%s %s: %s"):format(tool, label, (string.gsub(tostring(rerr), "^cannot read [^:]*: ", "")))
		end
		-- UTF-16 text (by its BOM) reads decoded, but is never rewritten as UTF-8
		local function utf16_kind()
			if remote then
				local sn, snerr, snkind = rtarget.fs.sniff(path)
				if is_env_code(snkind) then
					return nil, snerr, snkind
				end
				return type(sn) == "table" and sn.encoding and sn.kind or nil
			end
			local ok, sn = pcall(mare.fs.sniff, path)
			return ok and type(sn) == "table" and sn.encoding and sn.kind or nil
		end
		if verb == "write" and cur then
			local kind, uerr, ucode = utf16_kind()
			if remote and is_env_code(ucode) then
				return nil, env_err_msg(rtarget, uerr, ucode), ucode
			end
			if kind then
				return nil,
					("%s %s: the file is %s; writing would convert it to UTF-8 — refused (not_text)"):format(
						tool,
						label,
						kind
					)
			end
		end
		if verb == "edit" and data and not mare.text.is_utf8(data) then
			local kind, uerr, ucode = utf16_kind()
			if remote and is_env_code(ucode) then
				return nil, env_err_msg(rtarget, uerr, ucode), ucode
			end
			return nil,
				("%s %s: %s — %s only edits UTF-8 text files (not_text)"):format(
					tool,
					label,
					kind and ("the file is " .. kind) or "invalid UTF-8 text",
					tool
				)
		end
		-- If an approval preview recorded the file hash shown to the user, verify it still matches.
		if type(preview_hashes) == "table" and preview_hashes[path] ~= nil then
			local pinned = preview_hashes[path]
			if pinned == false and cur ~= nil then
				return nil,
					("%s %s: the file changed since you approved the diff — read it again before editing (stale)"):format(
						tool,
						label
					)
			elseif type(pinned) == "string" and (not cur or cur.hash ~= pinned) then
				return nil,
					("%s %s: the file changed since you approved the diff — read it again before editing (stale)"):format(
						tool,
						label
					)
			end
		end
		if cfg.read_before_edit then
			local key, kerr, kkind = obs_key(path, target, base_cwd, realpaths)
			if not key then
				return nil, env_err_msg(rtarget, kerr, kkind), kkind
			end
			local prior = observed[key]
			if verb == "edit" or cur then
				if not prior then
					return nil,
						("%s %s: read it first — %s refuses files not read in this session (not_observed)"):format(
							tool,
							label,
							tool
						)
				end
				if not cur then
					return nil, ("%s %s: file not found"):format(tool, label)
				end
				if prior.kind ~= "present" or prior.hash ~= cur.hash then
					return nil,
						("%s %s: the file changed since you read it — read it again before editing (stale)"):format(
							tool,
							label
						)
				end
				if verb == "write" and prior.compacted then
					return nil,
						("%s %s: what you read of this file was compacted out of context — read it again (a part is enough) or use edit (compacted)"):format(
							tool,
							label
						)
				end
			end
		end
		return { version = cur, data = data }
	end

	--- commit(path, content, cur, tool, opts?) — atomic write; creates new files without clobbering,
	--- then records the new version
	---@param opts? {target?: mare.Target, cwd?: string, mode?: integer, expected_hash?: string, realpaths?: table<string, string>}
	local function commit(path, content, cur, tool, opts)
		local target = type(opts) == "table" and opts.target or nil ---@type mare.Target?
		local base_cwd = type(opts) == "table" and opts.cwd or nil
		local realpaths = type(opts) == "table" and opts.realpaths or nil
		local remote = is_remote(target)
		local rtarget = target --[[@as mare.Target]]
		local label = short_path_for(path, target, base_cwd)
		local write_path = path
		local linked = false
		if remote then
			if cur.version then
				local cached = type(realpaths) == "table" and realpaths[path] or nil
				if type(cached) == "string" and cached ~= "" then
					write_path = cached
				else
					local real, rerr, rkind = rtarget.fs.realpath(path)
					if is_env_code(rkind) then
						return nil, env_err_msg(rtarget, rerr, rkind), rkind
					end
					if real then
						write_path = real
						if type(realpaths) == "table" then
							realpaths[path] = real
						end
					end
				end
				if type(cur.version) == "table" and cur.version.nlink ~= nil then
					linked = (cur.version.nlink or 1) > 1
				else
					local st, serr, skind = rtarget.fs.stat(write_path)
					if is_env_code(skind) then
						return nil, env_err_msg(rtarget, serr, skind), skind
					end
					linked = st and (st.nlink or 1) > 1 or false
				end
			end
		else
			-- write through a symlink to its target: the atomic rename would otherwise replace the
			-- link itself with a regular file and leave the real file unchanged
			write_path = (cur.version and mare.fs.identity(path)) and mare.fs.realpath(path) or path
			-- a file with other hard links is rewritten in place: an atomic rename would give this
			-- name a new file and leave the other links with the old content
			local st = cur.version and mare.fs.stat(write_path)
			linked = st and (st.nlink or 1) > 1 or false
		end
		local expected_hash = (remote and opts and opts.expected_hash)
			or ((tool == "edit" or tool == "write" or (remote and tool == "apply_patch")) and type(cur.version) == "table" and type(
				cur.version.hash
			) == "string" and cur.version.hash)
			or nil
		local fs_write = remote and rtarget.fs.write or mare.fs.write
		local ok, err, kind = fs_write(write_path, content, {
			atomic = not linked,
			create_new = cur.version == nil,
			mode = opts and opts.mode or nil,
			expected_hash = expected_hash,
		})
		if not ok then
			if remote and is_env_code(kind) then
				-- Outcome unknown on ENV_LOST: clear local observation so next edit re-reads.
				if kind == "ENV_LOST" then
					local key = rtarget:id() .. ":" .. path
					observed[key] = nil
				end
				return nil, env_err_msg(rtarget, err, kind), kind
			end
			if not cur.version then
				local kind_err, kcode = non_regular_target_error(path, tool, target, base_cwd)
				if kind_err then
					return nil, kind_err, kcode
				end
				local exists_now
				if remote then
					local ex, _, ekind = target.fs.exists(path)
					exists_now = (not is_env_code(ekind)) and ex == true
				else
					exists_now = mare.fs.exists(path)
				end
				if kind == "already_exists" or exists_now then
					return nil,
						("%s %s: the file was created by someone else meanwhile — read it first"):format(tool, label)
				end
			elseif kind == "stale" then
				return nil,
					("%s %s: the file changed since you read it — read it again before editing (stale)"):format(
						tool,
						label
					)
			end
			return nil, ("%s %s: %s"):format(tool, label, tostring(err))
		end
		local ver, _, _, vkind = version_of(path, content, nil, target, base_cwd)
		if ver then
			record(path, ver, target, base_cwd, realpaths)
		elseif remote and is_env_code(vkind) then
			observed[rtarget:id() .. ":" .. path] = nil
		end
		return true
	end
	--- Waiter-queue per-file lock table (keyed by realpath + identity, sorted to avoid deadlocks).
	--- Used for both `tools:with_file_lock` (shared across runtimes via `mare.lock.key`) and the
	--- outer pipeline lock (`acquire_pipeline_lock`).
	--- Strict lock order is always `pipeline_locks` -> `file_locks`, which works cleanly across
	--- `mare.exec.run` fresh threads and cross-plugin service calls such as `apply_patch`.
	local function make_lock_table(shared)
		local locks = {} -- key -> {locked, waiters}
		---@param paths string[]
		---@param cancel? mare.Token
		---@param opts? {target?: mare.Target, cwd?: string, realpaths?: table<string, string>}
		local function acquire(paths, cancel, opts)
			local target = type(opts) == "table" and opts.target or nil ---@type mare.Target?
			local base_cwd = type(opts) == "table" and opts.cwd or nil
			local realpaths = type(opts) == "table" and opts.realpaths or nil
			local remote = is_remote(target)
			local keys, seen = {}, {}
			for _, p in ipairs(paths) do
				local ks
				if remote then
					local rabs = remote_abs(p, target, base_cwd)
					local env_prefix = "env:" .. target:id() .. ":path:"
					ks = { env_prefix .. rabs }
					local rkey = remote_obs_key(rabs, target, base_cwd, realpaths)
					if rkey then
						local real = rkey:sub(#target:id() + 2)
						if real ~= rabs then
							ks[#ks + 1] = env_prefix .. real
						end
					end
				else
					-- always the resolved path: an atomic write renames a new file over the old one, so
					-- the identity changes under a waiting caller and can't be the only key; plus the
					-- identity when the file exists, so two hard-linked names still share a lock
					-- (the canonical directory plus the name: the same before and after the file exists,
					-- which a canonicalized file path is not)
					local id = mare.fs.identity(p)
					local abs_p = mare.fs.resolve(p)
					local real, ci = path_key(p, abs_p)
					ks = { "path:" .. real }
					if id then
						ks[#ks + 1] = "id:" .. tostring(id)
						local target_real = mare.fs.realpath(abs_p)
						if mare.os == "windows" then
							target_real = target_real:gsub("\\", "/")
						end
						if ci then
							target_real = target_real:lower()
						end
						ks[#ks + 1] = "path:" .. target_real
					end
				end
				for _, k in ipairs(ks) do
					if not seen[k] then
						seen[k] = true
						keys[#keys + 1] = k
					end
				end
			end
			table.sort(keys)
			local acquired = {}
			local released = false
			local function release_acquired()
				if released then
					return
				end
				released = true
				for i = #acquired, 1, -1 do
					local entry = acquired[i]
					if entry.ext then
						pcall(entry.ext.release, entry.ext)
						entry.ext = nil
					end
					local l = entry.lock
					local next_waiter
					while #l.waiters > 0 do
						local w = table.remove(l.waiters, 1)
						if not w.cancelled then
							next_waiter = w
							break
						end
					end
					if next_waiter then
						next_waiter.granted = true
						next_waiter.tx:send(true)
					else
						l.locked = false
						if locks[entry.key] == l then
							locks[entry.key] = nil
						end
					end
				end
			end
			local committed = false
			local pending_waiter, pending_key, pending_lock
			local _abort_guard <close> = setmetatable({}, {
				__close = function()
					if committed then
						return
					end
					if pending_waiter then
						if pending_waiter.granted then
							acquired[#acquired + 1] = { key = pending_key, lock = pending_lock }
						else
							pending_waiter.cancelled = true
						end
						pending_waiter, pending_key, pending_lock = nil, nil, nil
					end
					release_acquired()
				end,
			})
			for _, k in ipairs(keys) do
				if cancel and cancel:is_cancelled() then
					release_acquired()
					return nil, "cancelled"
				end
				local l = locks[k]
				if not l then
					l = { locked = true, waiters = {} }
					locks[k] = l
				else
					local tx, rx = mare.task.channel()
					local waiter = { tx = tx, granted = false, cancelled = false }
					pending_waiter, pending_key, pending_lock = waiter, k, l
					l.waiters[#l.waiters + 1] = waiter
					local ok_wait, wait_err
					if cancel then
						local ok_sel, which = pcall(mare.task.select, function()
							return rx:recv()
						end, function()
							cancel:wait()
						end)
						if not ok_sel then
							ok_wait, wait_err = false, which
						elseif which ~= 1 then
							ok_wait, wait_err = false, "cancelled"
						else
							ok_wait = true
						end
					else
						ok_wait, wait_err = pcall(rx.recv, rx)
					end
					if not ok_wait then
						if waiter.granted then
							-- Ownership was handed off concurrently with cancellation; pass it along.
							acquired[#acquired + 1] = { key = k, lock = l }
						else
							waiter.cancelled = true
						end
						pending_waiter, pending_key, pending_lock = nil, nil, nil
						release_acquired()
						return nil, wait_err
					end
					pending_waiter, pending_key, pending_lock = nil, nil, nil
				end
				local entry = { key = k, lock = l }
				acquired[#acquired + 1] = entry
				if shared then
					local ok_ext, ext_or_err = pcall(mare.lock.key, "fs:" .. k, { cancel = cancel })
					if not ok_ext then
						release_acquired()
						if cancel and cancel:is_cancelled() then
							return nil, "cancelled"
						end
						return nil, ext_or_err
					end
					entry.ext = ext_or_err
				end
			end
			committed = true
			return release_acquired
		end
		return locks, acquire
	end
	local file_locks, acquire_file_lock = make_lock_table(true)
	local _, acquire_pipeline_lock = make_lock_table(false)
	--- with_file_lock(paths, fn, opts?) -> fn() — mutations of the same file run one at a time
	--- (keyed by realpath + identity; locks taken in sorted order, so two calls needing
	--- overlapping sets can't deadlock); different files still run in parallel
	function tools.with_file_lock(_, _, paths, fn, opts)
		local release, err = acquire_file_lock(paths, nil, opts)
		if not release then
			error(err, 0)
		end
		local _guard <close> = setmetatable({}, { __close = release })
		return fn()
	end

	--- fs_guard(path, verb, tool, opts?) -> cur | nil, err, code? — the read-before-edit check other edit
	--- tools (apply_patch, plugins) use; verb = "edit" | "write"
	---@param opts? {target?: mare.Target, cwd?: string, preview_hashes?: table<string, string|false>, realpaths?: table<string, string>}
	function tools.fs_guard(_, _, path, verb, tool, opts)
		local target = type(opts) == "table" and opts.target or nil
		local base_cwd = type(opts) == "table" and opts.cwd or nil
		return guard(abs(path, target, base_cwd), verb, tool, opts)
	end
	--- fs_commit(path, content, cur, tool, opts?) -> true | nil, err, code? — atomic, version-checked
	--- write; opts.mode sets the file mode (a moved file keeps its source's mode)
	---@param opts? {target?: mare.Target, cwd?: string, mode?: integer, expected_hash?: string, realpaths?: table<string, string>}
	function tools.fs_commit(_, _, path, content, cur, tool, opts)
		local target = type(opts) == "table" and opts.target or nil
		local base_cwd = type(opts) == "table" and opts.cwd or nil
		return commit(abs(path, target, base_cwd), content, cur, tool, opts)
	end
	function tools.edit_max_bytes()
		return cfg.edit_max_bytes
	end

	return {
		abs = abs,
		rel = rel,
		short = short,
		record = record,
		version_of = version_of,
		guard = guard,
		commit = commit,
		acquire_pipeline_lock = acquire_pipeline_lock,
		lock_count = function()
			local n = 0
			for _ in pairs(file_locks) do
				n = n + 1
			end
			return n
		end,
	}
end

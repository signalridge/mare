-- Load agent files into the same session-local registry as explicit registrations.
return function(ctx, cfg, types, lib)
	local collected
	local function warn(path, reason)
		mare.log("warn", "subagent type " .. tostring(path) .. ": " .. tostring(reason))
	end
	local function canonical(path)
		local ok, result = pcall(mare.fs.realpath, path)
		return ok and result or nil
	end
	local function inside(path, root)
		if not path or not root then
			return false
		end
		path, root = path:gsub("\\", "/"), root:gsub("\\", "/"):gsub("/+$", "")
		if mare.os == "windows" then
			path, root = path:lower(), root:lower()
		end
		return path == root or path:sub(1, #root + 1) == root .. "/"
	end
	local function scan(directory, project, allow_symlinks)
		if project and not mare.trusted then
			return
		end
		local resolved = project and lib.resolve_project_dir(directory) or mare.fs.resolve(directory)
		if not resolved or not mare.fs.exists(resolved) then
			return
		end
		local root = canonical(resolved)
		local project_root = project and mare.project and canonical(mare.project.root) or nil
		if not root then
			if project then
				warn(resolved, "directory escapes the trusted project root")
			end
			return
		end
		if project and not inside(root, project_root) then
			warn(resolved, "directory escapes the trusted project root")
			return
		end
		local entries = mare.fs.list(root, { no_follow = true }) or {}
		table.sort(entries, function(a, b)
			return a.name < b.name
		end)
		local seen = {}
		for _, entry in ipairs(entries) do
			local basename = entry.name:match("^(.+)%.md$")
			if basename then
				local path = root .. "/" .. entry.name
				if entry.kind ~= "file" and not (allow_symlinks and entry.kind == "other") then
					warn(path, "not a regular file")
				else
					local real = canonical(path)
					if entry.kind == "other" then
						local st = real and mare.fs.stat(real)
						if not st or st.kind ~= "file" then
							warn(path, "not a regular file")
							real = nil
						end
					elseif not real or not inside(real, root) or (project and not inside(real, project_root)) then
						warn(path, "file escapes its trusted directory")
						real = nil
					end
					if real then
						local text, err = mare.fs.read(real, { no_follow = true })
						if not text then
							warn(path, err or "cannot read file")
						else
							local normalized = require("mare_lib").strip_utf8_bom(text):gsub("\r\n", "\n")
							local closed = normalized:find("\n---\n", 4, true) or normalized:match("\n%-%-%-$")
							if not normalized:match("^%-%-%-\n") or not closed then
								warn(path, "missing YAML frontmatter")
							else
								local ok, fm, body, warning = pcall(mare.text.frontmatter, text)
								if not ok or warning or type(fm) ~= "table" then
									warn(path, warning or fm or "invalid YAML frontmatter")
								else
									local valid, bad = pcall(types.validate_frontmatter, fm)
									fm.name, fm.system = fm.name or basename, body
									if not valid then
										warn(path, type(bad) == "table" and bad.message or bad)
									elseif seen[fm.name] then
										warn(path, "duplicate name already loaded from " .. seen[fm.name])
									else
										local added, why = pcall(types.validate, fm)
										if added then
											seen[fm.name] = path
											collected[fm.name] = why
										else
											warn(path, type(why) == "table" and why.message or why)
										end
									end
								end
							end
						end
					end
				end
			end
		end
	end

	local gen = 0
	local discovered = false
	local pending_notify = false
	local in_flight = nil

	local function run_discovery(target_gen, notify)
		local next_collected = {}
		collected = next_collected
		scan(mare.paths.config .. "/agents", false, true)
		for _, directory in ipairs(cfg.extra_agent_dirs or {}) do
			scan(directory, lib.is_project_relative(directory), false)
		end
		scan(".mare/agents", true, false)
		collected = nil
		if target_gen == gen then
			local should_notify = notify or pending_notify
			pending_notify = false
			types.replace_discovered(next_collected, should_notify)
			discovered = true
		end
	end

	local function ensure_discovered(notify)
		if discovered then
			return
		end
		if in_flight then
			if coroutine.isyieldable() then
				local tx, rx = mare.task.channel()
				in_flight.waiters[#in_flight.waiters + 1] = tx
				rx:recv()
			end
			if not discovered and coroutine.isyieldable() then
				return ensure_discovered(notify)
			end
			return
		end
		local state = { gen = gen, waiters = {} }
		in_flight = state
		local ok, err = pcall(run_discovery, state.gen, notify == true)
		if in_flight == state then
			in_flight = nil
		end
		for _, tx in ipairs(state.waiters) do
			pcall(tx.send, tx, true)
		end
		if not ok then
			error(err, 0)
		end
		if state.gen ~= gen and coroutine.isyieldable() then
			return ensure_discovered(notify)
		end
	end

	ctx:on("app/ready", function()
		ctx:spawn(function()
			pcall(ensure_discovered, false)
		end)
	end)
	ctx:on("trust/changed", function()
		gen = gen + 1
		discovered = false
		pending_notify = true
		in_flight = nil
		ctx:spawn(function()
			pcall(ensure_discovered, true)
		end)
	end)

	return {
		ensure_discovered = function()
			if coroutine.isyieldable() then
				ensure_discovered(false)
			end
		end,
	}
end

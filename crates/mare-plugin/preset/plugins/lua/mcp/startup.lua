-- mcp.startup: the server entries, cached direct tools, eager starts, startup approvals
-- and trust/changed;
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply.
return function(D)
	local ctx = D.ctx
	local servers, config_errors, load_cache = D.servers, D.config_errors, D.load_cache
	local approve = D.approvals.approve
	local merged, order, resolve, server_tier, blocked =
		D.config.merged, D.config.order, D.config.resolve, D.config.server_tier, D.config.blocked
	local tool_tier, has_direct_tools, eager, filter_tools =
		D.exposure.tool_tier, D.exposure.has_direct_tools, D.exposure.eager, D.exposure.filter_tools
	local connect, register, fail = D.connection.connect, D.connection.register, D.connection.fail
	local flush_headless_approval = function() end

	local function list_allows_server(list, name)
		if type(list) ~= "table" then
			return false
		end
		local prefix = "mcp__" .. D.sanitize(name) .. "__"
		for _, item in ipairs(list) do
			if type(item) == "string" and item:sub(1, #prefix) == prefix then
				return true
			end
		end
		return false
	end

	-- When `--tools` (`tools_enabled`) is set, skip auto-connecting, caching, and prompting
	-- approval for any MCP server whose tools (`mcp__<server>__*`) are completely excluded.
	local function tools_enabled_allows_server(name)
		local only = mare.config.tools_enabled
		if type(only) ~= "table" then
			return true
		end
		return list_allows_server(only, name)
	end

	-- direct and cached deferred tools of a non-direct server: declared from the first
	-- request on (calling one connects the server; deferred ones stay hidden on non-Anthropic
	-- models until tool_search loads them)
	local function register_cached(e)
		if e.cached and not blocked(e) and tools_enabled_allows_server(e.name) then
			for _, t in ipairs(e.tools) do
				local tt = tool_tier(e, t.name)
				if tt == "direct" then
					register(e, t)
				elseif tt == "deferred" then
					register(e, t, { exposure = "deferred" })
				end
			end
		end
	end

	--- start the servers that connect at startup: `direct` and `required` ones
	local function start(e)
		if blocked(e) or e.client or e.connecting or not tools_enabled_allows_server(e.name) then
			return
		end
		if eager(e) then
			e.connecting = true -- a required server is waited for from the start
			e.state = "connecting"
			ctx:spawn(function()
				connect(e.name, false, true, true)
			end)
		end
	end

	local function after_approval(e)
		e.srv = resolve(e)
		e.state, e.error = "idle", nil
		local st, why = blocked(e)
		if st then
			e.state, e.error = st, why
			return
		end
		D.connection.reconcile_names()
		-- enabled or approved again: its cached tools are found by tool_search as at startup
		register_cached(e)
		start(e)
	end

	local function load_entries()
		D.config.load()
		-- ---- build the entries ------------------------------------------------------------
		local norm_owner = {}
		table.sort(order)
		for _, name in ipairs(order) do
			local m = merged[name]
			local e = {
				name = name,
				raw = m.raw,
				source = m.source,
				file = m.file,
				overlays = m.overlays,
				rejected = m.rejected,
				package = m.package,
				tools = {},
				names = {},
				registered = {},
				registered_defs = {},
				registered_stale = {},
				registered_activate = {},
				prompt_cmds = {},
				prompts = {},
				resources = {},
				templates = {},
				state = "idle",
			}
			e.srv = resolve(e)
			e.tier = server_tier(name, e.srv)
			-- names that differ only in - and _ sanitize alike: the second is rejected
			local key = name:gsub("%-", "_")
			if norm_owner[key] then
				e.rejected = ("server name %s collides with %s after sanitizing; rename one"):format(
					name,
					norm_owner[key]
				)
				config_errors[#config_errors + 1] = e.rejected
			else
				norm_owner[key] = name
			end
			if not e.rejected then
				if type(e.srv.type) == "string" and e.srv.type:lower() == "sse" then
					e.rejected = "the legacy SSE transport isn't supported; use the server's streamable HTTP endpoint "
						.. "(commonly /mcp instead of /sse)"
				elseif not (type(e.srv.command) == "string" or type(e.srv.url) == "string") then
					e.rejected = "needs `command` (stdio) or `url` (streamable HTTP)"
				end
			end
			servers[name] = e
			local st, why = blocked(e)
			if st then
				e.state, e.error = st, (st ~= "disabled") and why or nil
			end
			if e.tier ~= "direct" then
				e.tools = filter_tools(e, load_cache(name) or {})
				e.cached = #e.tools > 0
			end
		end
		local all_names = D.exposure.resolve_all_names()
		for _, name in ipairs(order) do
			local e = servers[name]
			if e.tier ~= "direct" then
				e.names = all_names[name] or {}
			end
		end
		for _, name in ipairs(order) do
			register_cached(servers[name])
		end
		if D.discovery and D.discovery.sync_search_source then
			D.discovery.sync_search_source()
		end
		if D.resources and D.resources.sync_registrations then
			D.resources.sync_registrations()
		end
		for _, err in ipairs(config_errors) do
			mare.mcp.log("config", "error", err)
		end
		for _, name in ipairs(order) do
			start(servers[name])
		end

		-- approvals at startup: `--approve-mcps` approves all; the TUI asks; headless says how
		local waiting = {}
		for _, name in ipairs(order) do
			if servers[name].state == "needs_approval" and tools_enabled_allows_server(name) then
				waiting[#waiting + 1] = servers[name]
			end
		end
		if #waiting > 0 then
			if mare.args and mare.args.approve_mcps then
				for _, e in ipairs(waiting) do
					approve(e)
					after_approval(e)
				end
			else
				for _, e in ipairs(waiting) do
					e.approval_pending = true
				end
				local asked = false
				local notified = false
				local wait_cancel = mare.task.token()
				local function notify_unapproved()
					if notified or asked then
						return
					end
					notified = true
					local names = {}
					for _, e in ipairs(waiting) do
						e.approval_pending = false
						if not e.client and blocked(e) == "needs_approval" then
							names[#names + 1] = e.name
						end
					end
					if #names == 0 then
						return
					end
					local msg = ("MCP servers not approved yet (not started): %s — pass --approve-mcps or run /mcp enable <name>"):format(
						table.concat(names, ", ")
					)
					mare.log("warn", msg)
					if mare.ui.connected() then
						mare.ui.notify(msg, "warning")
					else
						pcall(io.stderr.write, io.stderr, "mare: warning: " .. msg .. "\n")
					end
				end
				local function ask_waiting()
					if asked then
						return
					end
					wait_cancel:cancel()
					if not mare.ui.can_respond() then
						notify_unapproved()
						return
					end
					asked = true
					for _, e in ipairs(waiting) do
						e.approval_pending = not e.client and blocked(e) == "needs_approval"
					end
					for _, e in ipairs(waiting) do
						if not e.client and blocked(e) == "needs_approval" then
							e.approval_pending = true
							local what = e.srv.command
									and mare.mcp.redact(
										e.srv.command
											.. " "
											.. table.concat(type(e.srv.args) == "table" and e.srv.args or {}, " ")
									)
								or mare.mcp.redact(tostring(e.srv.url))
							local body = { what }
							if D.config and D.config.approval_details then
								for _, line in ipairs(D.config.approval_details(e.raw)) do
									body[#body + 1] = line
								end
							end
							body[#body + 1] = "Approval is remembered until its configuration changes."
							local ok, err = pcall(function()
								local i = mare.ui.select({
									title = ("Start the MCP server %s from %s?"):format(e.name, e.file),
									body = body,
									items = { "Approve and start", "Not now" },
									allow_search = false,
									background = true,
								})
								if i == 1 then
									approve(e)
									after_approval(e)
								end
							end)
							e.approval_pending = false
							if not ok then
								fail(e, err, true)
							end
						else
							e.approval_pending = false
						end
					end
				end
				if mare.ui.can_respond() then
					ctx:spawn(ask_waiting)
				elseif mare.mode == "rpc" or mare.mode == "tui" then
					flush_headless_approval = function()
						if not asked and not mare.ui.can_respond() then
							wait_cancel:cancel()
							notify_unapproved()
						end
					end
					ctx:on("ui/ready", function()
						wait_cancel:cancel()
						if not asked and mare.ui.can_respond() then
							ctx:spawn(ask_waiting)
						end
					end)
					ctx:on("agent/start", flush_headless_approval)
					ctx:spawn(function()
						mare.task.sleep(800, wait_cancel)
						if not wait_cancel:is_cancelled() and not asked and not mare.ui.can_respond() then
							notify_unapproved()
						end
					end)
				else
					notify_unapproved()
				end
			end
		end
	end

	local loaded = false
	local in_flight = nil
	local function ensure_loaded()
		if loaded then
			return
		end
		if not coroutine.isyieldable() then
			return
		end
		if in_flight then
			local tx, rx = mare.task.channel()
			in_flight[#in_flight + 1] = tx
			rx:recv()
			return
		end
		local waiters = {}
		in_flight = waiters
		local ok, err = pcall(load_entries)
		in_flight = nil
		if ok then
			loaded = true
		end
		for _, tx in ipairs(waiters) do
			pcall(tx.send, tx, true)
		end
		if not ok then
			error(err, 0)
		end
	end

	ctx:on("app/ready", function()
		pcall(ensure_loaded)
	end)

	-- Project trust changed: start newly allowed servers on grant, or tear down blocked project
	-- stdio clients, registered tools, and prompts immediately on revocation.
	ctx:on("trust/changed", function(ev)
		ensure_loaded()
		if type(ev) == "table" and ev.trusted and mare.trusted then
			for _, name in ipairs(order) do
				local e = servers[name]
				if e.state == "untrusted" or (e.source == "project" and not e.client) then
					e.srv = resolve(e)
					if blocked(e) == "needs_approval" and mare.args and mare.args.approve_mcps then
						approve(e)
					end
					after_approval(e)
				end
			end
		else
			for _, name in ipairs(order) do
				local e = servers[name]
				local st, why = blocked(e)
				if st then
					D.connection.disconnect(e)
					local names = {}
					for tname in pairs(e.registered) do
						names[#names + 1] = tname
					end
					for _, tname in ipairs(names) do
						D.connection.unregister(e, tname)
					end
					D.prompts.apply_prompts(e, {})
					e.tools = {}
					e.resources = {}
					e.templates = {}
					e.state, e.error = st, (st ~= "disabled") and why or nil
				end
			end
		end
	end)

	return {
		ensure_loaded = ensure_loaded,
		is_loaded = function()
			return loaded
		end,
		after_approval = after_approval,
		flush_headless_approval = function()
			flush_headless_approval()
		end,
		list_allows_server = list_allows_server,
		tools_enabled_allows_server = tools_enabled_allows_server,
	}
end

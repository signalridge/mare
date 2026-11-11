-- mcp.actions: state / summary helpers and the actions shared by /mcp, the CLI and doctor;
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx = D.ctx
	local servers, SOURCE_RANK = D.servers, D.SOURCE_RANK
	local approve, set_enabled = D.approvals.approve, D.approvals.set_enabled
	local order, blocked = D.config.order, D.config.blocked
	local eager, tool_tier = D.exposure.eager, D.exposure.tool_tier
	local connect, unregister, fail, disconnect =
		D.connection.connect, D.connection.unregister, D.connection.fail, D.connection.disconnect
	local after_approval = D.startup.after_approval

	-- ---- actions shared by /mcp, the CLI and doctor --------------------------------

	local function transport_of(e)
		if e.srv.command then
			return "stdio",
				table.concat(
					{ e.srv.command, table.concat(type(e.srv.args) == "table" and e.srv.args or {}, " ") },
					" "
				)
		end
		return "http", mare.mcp.redact(tostring(e.srv.url))
	end
	local function state_of(e)
		if e.connecting then
			return "connecting" -- `e.client` exists before the tools are registered
		end
		if e.client then
			local ok, st = pcall(e.client.status, e.client)
			if ok and st ~= "connected" then
				return "disconnected"
			end
			return "connected"
		end
		local st = blocked(e)
		return st or e.state or "idle"
	end
	local function sorted_entries()
		local list = {}
		for _, n in ipairs(order) do
			list[#list + 1] = servers[n]
		end
		table.sort(list, function(a, b)
			local ra, rb = SOURCE_RANK[a.source] or 9, SOURCE_RANK[b.source] or 9
			if ra ~= rb then
				return ra < rb
			end
			return a.name < b.name
		end)
		return list
	end
	local function summary_line(e)
		local st = state_of(e)
		local kind, where = transport_of(e)
		local count = #(e.tools or {})
		local extra = e.error and st ~= "connected" and ("  — " .. e.error) or ""
		if #(e.missing or {}) > 0 then
			extra = extra .. "  (missing variables: " .. table.concat(e.missing, ", ") .. ")"
		end
		return ("%-20s %-15s %-8s %-8s %s  %d tools%s"):format(
			e.name,
			st,
			e.source,
			e.tier,
			kind .. " " .. where,
			count,
			extra
		)
	end

	local function find(name)
		local e = servers[name or ""]
		if not e then
			error("no MCP server named " .. tostring(name))
		end
		return e
	end
	local actions = {}
	function actions.reconnect(name)
		local e = find(name)
		if e.client then
			local ok, err = pcall(e.client.reconnect, e.client)
			if not ok then
				fail(e, err, true)
				disconnect(e)
				return false, e.error
			end
			return true
		end
		e.error = nil
		return connect(name, true), e.error
	end
	function actions.enable(name)
		local e = find(name)
		set_enabled(e, true)
		if e.state == "disabled" then
			e.state, e.error = "idle", nil
		end
		after_approval(e)
		return true
	end
	function actions.disable(name)
		local e = find(name)
		set_enabled(e, false)
		disconnect(e)
		for tname in pairs(e.registered) do
			unregister(e, tname)
		end
		e.state, e.error = "disabled", nil
		return true
	end
	function actions.approve(name)
		local e = find(name)
		approve(e)
		after_approval(e)
		return true
	end
	--- OAuth login; `on_url(url)` shows the address. Only for servers with `oauth`.
	function actions.login(name, on_url)
		local e = servers[name or ""]
		if not e then
			error("no MCP server named " .. tostring(name))
		end
		if not (e.srv.url and e.srv.oauth) then
			error(("MCP server %s has no `oauth` configured — /mcp login only applies to OAuth servers"):format(name))
		end
		local opts = type(e.srv.oauth) == "table" and e.srv.oauth or {}
		local login = mare.mcp.oauth_begin(e.srv.url, name, opts)
		pcall(mare.proc.open, login.url)
		on_url(login.url)
		-- the browser on another machine (SSH): paste the redirected address instead
		local ssh = (mare.env.get("SSH_CONNECTION") or mare.env.get("SSH_TTY") or "") ~= ""
		if ssh and mare.ui.connected() then
			ctx:spawn(function()
				local pasted = mare.ui.input({
					title = "Browser on another machine? Paste the address it was redirected to",
					placeholder = login.redirect .. "?code=…",
				})
				if pasted and pasted ~= "" then
					login:paste(pasted)
				end
			end)
		end
		login:finish()
		-- the old connection is closed before reconnecting with the new tokens
		disconnect(e)
		e.state, e.error, e.told = "idle", nil, nil
		if eager(e) then
			connect(name, true)
		end
		return true
	end
	function actions.logout(name)
		local e = servers[name or ""]
		if not e then
			error("no MCP server named " .. tostring(name))
		end
		local had = mare.mcp.logout(name, e.srv.url)
		disconnect(e)
		if e.srv.oauth then
			e.state = "needs_login"
		end
		return had
	end
	local function tools_lines(e)
		local lines = {}
		for _, t in ipairs(e.tools or {}) do
			lines[#lines + 1] = ("%s  [%s]"):format(e.names[t.name] or t.name, tool_tier(e, t.name))
			for l in tostring(t.description or ""):gmatch("[^\n]+") do
				lines[#lines + 1] = "  " .. l
			end
			lines[#lines + 1] = "  schema: " .. mare.json.encode(t.inputSchema or { type = "object" })
		end
		if #lines == 0 then
			lines[1] = "(no tools known yet)"
		end
		return lines
	end
	local function tools_text(e)
		return table.concat(tools_lines(e), "\n")
	end

	return {
		transport_of = transport_of,
		state_of = state_of,
		sorted_entries = sorted_entries,
		summary_line = summary_line,
		find = find,
		actions = actions,
		tools_lines = tools_lines,
		tools_text = tools_text,
	}
end

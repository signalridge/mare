-- /mcp: the interactive panel and the subcommands, for the command registered by
-- plugins/mcp.lua (the entry layer); loaded on the first /mcp. `D` carries the
-- plugin state the command reads (tables shared with the entry, never copies).
return function(D, args)
	local ctx = D.ctx
	local servers = D.servers
	local actions = D.actions
	local config_errors = D.config_errors
	local state_of = D.state_of
	---@type fun(name?: string): boolean
	local login_pending = D.login_pending or function(_name)
		return false
	end
	local transport_of = D.transport_of
	local sorted_entries = D.sorted_entries
	local summary_line = D.summary_line
	local zero_tools_hint = D.zero_tools_hint
	local tools_lines = D.tools_lines
	local tools_text = D.tools_text

	local lib = require("mare_lib")
	local function details(e)
		local st = state_of(e)
		local kind, where = transport_of(e)
		local count = #(e.tools or {})
		local hint = zero_tools_hint(e, st)
		local err_str = e.error and st ~= "connected" and lib.sanitize_label(mare.mcp.redact(tostring(e.error))) or nil
		local body = {
			("state: %s"):format(lib.sanitize_label(st)),
			("tier: %s, %d tools%s"):format(
				lib.sanitize_label(e.tier),
				count,
				hint and (" — " .. lib.sanitize_label(hint)) or ""
			),
		}
		if err_str and err_str ~= "" then
			body[#body + 1] = "error: " .. err_str
		end
		body[#body + 1] = ("transport: %s %s"):format(lib.sanitize_label(kind), lib.sanitize_label(where))
		body[#body + 1] = ("source: %s (%s)"):format(lib.sanitize_label(e.source), lib.sanitize_label(e.file))
		if e.package then
			body[#body + 1] = "package: " .. lib.sanitize_label(e.package.name)
		end
		if D.approval_details then
			for _, line in ipairs(D.approval_details(e.raw)) do
				body[#body + 1] = lib.sanitize_label(line)
			end
		end
		if login_pending(e.name) then
			body[#body + 1] = "login: in progress"
		end
		if #(e.missing or {}) > 0 then
			local missing = {}
			for i, m in ipairs(e.missing) do
				missing[i] = lib.sanitize_label(m)
			end
			body[#body + 1] = "missing variables: " .. table.concat(missing, ", ")
		end
		local tail = e.client and e.client:stderr() or {}
		if #tail > 0 then
			body[#body + 1] = "stderr:"
			for i = math.max(1, #tail - 5), #tail do
				body[#body + 1] = "  " .. lib.sanitize_label(tail[i])
			end
		end
		return body
	end
	local function run_action(act, e)
		local sname = lib.sanitize_label(e.name)
		if act == "cancel_login" then
			local ok, cancelled = pcall(actions.cancel_login, e.name)
			if not ok then
				mare.ui.notify(("MCP cancel %s: %s"):format(sname, lib.sanitize_label(cancelled)), "error")
			elseif cancelled then
				mare.ui.notify("Cancelled MCP login for " .. sname, "info")
			else
				mare.ui.notify("No MCP login in progress for " .. sname, "info")
			end
			return
		end
		local ok, res, err = pcall(function()
			if act == "login" then
				return actions.login(e.name, function(url)
					mare.ui.notify(
						"Opened the browser to log in to " .. sname .. ": " .. lib.sanitize_label(url),
						"info"
					)
				end)
			end
			return actions[act](e.name)
		end)
		if not ok then
			if act == "login" and tostring(res):find("OAuth login cancelled", 1, true) then
				return
			end
			mare.ui.notify(("MCP %s %s: %s"):format(act, sname, lib.sanitize_label(lib.clean_error(res))), "error")
		elseif act == "logout" then
			mare.ui.notify(res and ("Forgot the MCP tokens for " .. sname) or ("No stored MCP tokens for " .. sname))
		elseif res == false then
			mare.ui.notify(("MCP %s %s failed: %s"):format(act, sname, lib.sanitize_label(err or e.error)), "error")
		else
			mare.ui.notify(("MCP %s: %s done"):format(sname, act), "success")
		end
	end
	local function interactive(filter)
		local list = sorted_entries()
		---@type mare.SelectItem[]
		local items = {}
		for _, e in ipairs(list) do
			local st = state_of(e)
			local kind, where = transport_of(e)
			local count = #(e.tools or {})
			local hint = zero_tools_hint(e, st)
			local logging_in = login_pending(e.name)
			local state_tag = lib.sanitize_label(logging_in and (st .. ", logging in") or st)
			local sname = lib.sanitize_label(e.name)
			local ssource = lib.sanitize_label(e.source)
			local skind = lib.sanitize_label(kind)
			local swhere = lib.sanitize_label(where)
			local shint = hint and lib.sanitize_label(hint) or nil
			items[#items + 1] = {
				label = shint and ("%s  [%s, %d tools]"):format(sname, state_tag, count)
					or ("%s  [%s]"):format(sname, state_tag),
				detail = shint and ("%s · %s · %s %s"):format(shint, ssource, skind, swhere)
					or ("%s · %s %s · %d tools"):format(ssource, skind, swhere, count),
			}
		end
		local body = nil
		if #config_errors > 0 then
			body = {}
			for _, err in ipairs(config_errors) do
				body[#body + 1] = "config error: " .. lib.sanitize_label(err)
			end
		end
		local i = mare.ui.select({ title = "MCP servers", body = body, items = items, filter = filter or "" })
		local e = i and list[i]
		if not e then
			return
		end
		local st = state_of(e)
		local logging_in = login_pending(e.name)
		local acts = {}
		if st == "connected" then
			acts = { "tools", "reconnect", e.srv.oauth and "logout" or nil, "disable" }
		elseif st == "needs_login" and e.srv.oauth then
			acts = { "login", "disable" }
		elseif st == "needs_approval" then
			acts = { "enable", "tools" }
		elseif st == "disabled" then
			acts = { "enable" }
		else
			acts = { "reconnect", e.srv.oauth and "login" or nil, "tools", "disable" }
		end
		local seen_act, keys = {}, {}
		for _, a in pairs(acts) do
			if not seen_act[a] then
				seen_act[a] = true
				keys[#keys + 1] = a
			end
		end
		if logging_in then
			if not seen_act.cancel_login then
				seen_act.cancel_login = true
				keys[#keys + 1] = "cancel_login"
			end
			if e.srv.oauth and not seen_act.login then
				seen_act.login = true
				keys[#keys + 1] = "login"
			end
		end
		---@type string[]
		local labels = {}
		local rank = { login = 1, cancel_login = 2, enable = 1, tools = 3, reconnect = 4, logout = 5, disable = 6 }
		table.sort(keys, function(a, b)
			return rank[a] < rank[b]
		end)
		for _, a in ipairs(keys) do
			if a == "tools" then
				labels[#labels + 1] = "Show tools and schemas"
			elseif a == "cancel_login" then
				labels[#labels + 1] = "Cancel login"
			elseif a == "login" and logging_in then
				labels[#labels + 1] = "Restart login"
			else
				labels[#labels + 1] = a:sub(1, 1):upper() .. a:sub(2)
			end
		end
		local sname = lib.sanitize_label(e.name)
		local j = mare.ui.select({ title = "MCP " .. sname, body = details(e), items = labels })
		local act = j and keys[j]
		if act == "tools" then
			mare.ui.overlay("MCP " .. sname .. " tools", tools_lines(e))
		elseif act == "login" then
			ctx:spawn(function()
				run_action("login", e)
			end)
		elseif act then
			run_action(act, e)
		end
	end

	local sub, name = (args or ""):match("^(%S*)%s*(.-)%s*$")
	if
		(
			sub == "login"
			or sub == "cancel"
			or sub == "logout"
			or sub == "reconnect"
			or sub == "enable"
			or sub == "disable"
			or sub == "tools"
		) and name == ""
	then
		return mare.ui.notify("usage: /mcp " .. sub .. " <server>", "error")
	end
	local e = servers[name]
	if sub == "login" then
		if not e then
			return mare.ui.notify("no MCP server named " .. lib.sanitize_label(name), "error")
		end
		ctx:spawn(function()
			run_action("login", e)
		end)
		return
	elseif sub == "cancel" then
		if not e then
			return mare.ui.notify("no MCP server named " .. lib.sanitize_label(name), "error")
		end
		run_action("cancel_login", e)
		return
	elseif sub == "logout" or sub == "reconnect" or sub == "enable" or sub == "disable" then
		if not e then
			return mare.ui.notify("no MCP server named " .. lib.sanitize_label(name), "error")
		end
		run_action(sub, e)
		return
	elseif sub == "tools" then
		if not e then
			return mare.ui.notify("no MCP server named " .. lib.sanitize_label(name), "error")
		end
		if mare.ui.connected() then
			mare.ui.overlay("MCP " .. lib.sanitize_label(name) .. " tools", tools_lines(e))
		else
			mare.ui.notify(tools_text(e))
		end
		return
	end
	if mare.ui.connected() and next(servers) then
		return interactive(sub ~= "list" and args or nil)
	end
	local lines = {}
	for _, x in ipairs(sorted_entries()) do
		lines[#lines + 1] = summary_line(x)
	end
	for _, err in ipairs(config_errors) do
		lines[#lines + 1] = "config error: " .. lib.sanitize_label(err)
	end
	mare.ui.notify(
		#lines > 0 and table.concat(lines, "\n") or "No MCP servers configured",
		#config_errors > 0 and "warning" or "info"
	)
end

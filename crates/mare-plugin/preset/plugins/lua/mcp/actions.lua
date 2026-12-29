-- mcp.actions: state / summary helpers and the actions shared by /mcp, the CLI and doctor;
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local servers, SOURCE_RANK = D.servers, D.SOURCE_RANK
	local approved, approve, enabled, set_enabled =
		D.approvals.approved, D.approvals.approve, D.approvals.enabled, D.approvals.set_enabled
	local order, blocked, resolve = D.config.order, D.config.blocked, D.config.resolve
	local eager, tool_tier = D.exposure.eager, D.exposure.tool_tier
	local connect, client_of, unregister, fail, handle_request_error, disconnect, clear_backoff =
		D.connection.connect,
		D.connection.client_of,
		D.connection.unregister,
		D.connection.fail,
		D.connection.handle_request_error,
		D.connection.disconnect,
		D.connection.clear_backoff
	local after_approval = D.startup.after_approval
	local clean_meta = D.clean_meta or function(s)
		return s
	end
	local clean_schema = D.clean_schema_descriptions or function(s)
		return s
	end

	-- ---- actions shared by /mcp, the CLI and doctor --------------------------------

	local function transport_of(e)
		if e.srv.command then
			return "stdio",
				mare.mcp.redact(
					table.concat(
						{ e.srv.command, table.concat(type(e.srv.args) == "table" and e.srv.args or {}, " ") },
						" "
					)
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
	local function zero_tools_hint(e, st)
		if st ~= "connected" or #(e.tools or {}) > 0 then
			return nil
		end
		local caps = type(e.info) == "table" and type(e.info.capabilities) == "table" and e.info.capabilities or nil
		if caps and caps.tools == nil then
			return "no tools exposed — server omitted tools capability"
		end
		return "no tools exposed — check server config or logs"
	end
	local _lib
	local function lib()
		if not _lib then
			_lib = require("mare_lib")
		end
		return _lib
	end
	local function summary_line(e)
		local L = lib()
		local st = state_of(e)
		local kind, where = transport_of(e)
		local count = #(e.tools or {})
		local extra = e.error
				and st ~= "connected"
				and ("  — " .. L.sanitize_label(mare.mcp.redact(tostring(e.error))))
			or ""
		if #(e.missing or {}) > 0 then
			local missing = {}
			for i, m in ipairs(e.missing) do
				missing[i] = L.sanitize_label(m)
			end
			extra = extra .. "  (missing variables: " .. table.concat(missing, ", ") .. ")"
		end
		local hint = zero_tools_hint(e, st)
		if hint then
			extra = extra .. "  (" .. L.sanitize_label(hint) .. ")"
		end
		return ("%-20s %-15s %-8s %-8s %s  %d tools%s"):format(
			L.sanitize_label(e.name),
			L.sanitize_label(st),
			L.sanitize_label(e.source),
			L.sanitize_label(e.tier),
			L.sanitize_label(kind) .. " " .. L.sanitize_label(where),
			count,
			extra
		)
	end

	local function find(name)
		local e = servers[name or ""]
		if not e then
			require("mare_lib").fail("mcp.unknown_server", "no MCP server named " .. tostring(name))
		end
		return e
	end
	local actions = {}
	local active_logins = {}
	local disabling = {}
	local settling_saves = {}
	local function login_pending(name)
		return active_logins[name or ""] ~= nil
	end
	local function wake_waiters(waiters)
		local list = {}
		for i, tx in ipairs(waiters) do
			list[i] = tx
			waiters[i] = nil
		end
		for _, tx in ipairs(list) do
			if type(tx.try_send) == "function" then
				pcall(tx.try_send, tx, true)
			elseif type(tx.send) == "function" then
				pcall(tx.send, tx, true)
			end
		end
	end
	local function wait_entry(target)
		if target and not target.done then
			local tx, rx = mare.task.channel(1)
			target.waiters[#target.waiters + 1] = tx
			rx:recv()
		end
	end
	local function await_pending_save(name)
		local key = name or ""
		while settling_saves[key] do
			local s = settling_saves[key]
			if s.in_progress then
				wait_entry(s)
			else
				s.in_progress = true
				local completed = false
				local _done <close> = setmetatable({}, {
					__close = function()
						if completed then
							if settling_saves[key] == s then
								settling_saves[key] = nil
							end
							s.done = true
						else
							s.in_progress = false
						end
						wake_waiters(s.waiters)
					end,
				})
				if s.login and type(s.login.wait_save_idle) == "function" then
					local ok, err = pcall(s.login.wait_save_idle, s.login)
					if not ok then
						error(err, 0)
					end
				end
				completed = true
			end
		end
	end
	local function cancel_active_login(name)
		local key = name or ""
		local active = active_logins[key]
		if not active then
			return false
		end
		active.cancelled = true
		if active.token and type(active.token.cancel) == "function" then
			pcall(active.token.cancel, active.token)
		end
		if active.login and type(active.login.cancel) == "function" then
			pcall(active.login.cancel, active.login)
		end
		if active.paste_task and type(active.paste_task.abort) == "function" then
			pcall(active.paste_task.abort, active.paste_task)
		end
		wait_entry(active)
		await_pending_save(key)
		return true
	end
	function actions.reconnect(name)
		local e = find(name)
		await_pending_save(e.name)
		clear_backoff(e)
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
		-- re-resolve the spec so a fixed environment (a created `cwd`, an added env file or
		-- variable) is picked up without a /reload
		e.srv = resolve(e)
		return connect(name, true), e.error
	end
	function actions.enable(name)
		local e = find(name)
		while disabling[e.name] do
			wait_entry(disabling[e.name])
		end
		local is_approved, approved_err = approved(e)
		if approved_err then
			error(approved_err, 0)
		end
		local is_enabled, enabled_err = enabled(e)
		if enabled_err then
			error(enabled_err, 0)
		end
		if not is_approved then
			approve(e)
		end
		if not is_enabled then
			set_enabled(e, true)
		end
		if e.state == "disabled" or e.state == "needs_approval" then
			e.state, e.error = "idle", nil
		end
		after_approval(e)
		return true
	end
	function actions.disable(name)
		local e = find(name)
		local key = e.name
		while disabling[key] do
			wait_entry(disabling[key])
		end
		local d_entry = { done = false, waiters = {} }
		disabling[key] = d_entry
		local _d_cleanup <close> = setmetatable({}, {
			__close = function()
				if disabling[key] == d_entry then
					disabling[key] = nil
				end
				d_entry.done = true
				wake_waiters(d_entry.waiters)
			end,
		})
		while active_logins[key] or settling_saves[key] do
			if active_logins[key] then
				cancel_active_login(key)
			end
			await_pending_save(key)
		end
		set_enabled(e, false)
		disconnect(e)
		for tname in pairs(e.registered) do
			unregister(e, tname)
		end
		if not e.cached then
			e.tools = {}
		end
		e.names = {}
		D.prompts.apply_prompts(e, {})
		e.state, e.error = "disabled", nil
		if D.connection.reconcile_names then
			D.connection.reconcile_names()
		end
		return true
	end
	--- Cancel an in-progress OAuth login for `name`, releasing its callback listener immediately.
	function actions.cancel_login(name)
		local e = find(name)
		local cancelled = false
		while active_logins[e.name] or settling_saves[e.name] do
			if active_logins[e.name] then
				if cancel_active_login(e.name) then
					cancelled = true
				end
			end
			await_pending_save(e.name)
		end
		return cancelled
	end
	local function ensure_login_unblocked(e, name)
		local st, reason = blocked(e)
		if st then
			error(("MCP server %s cannot log in: %s"):format(name, tostring(reason or st)), 0)
		end
	end
	--- OAuth login; `on_url(url)` shows the address, optional `ask(title, opts)` reads a pasted
	--- redirect URL on a headless tty. Only for servers with `oauth`.
	function actions.login(name, on_url, ask)
		local e = servers[name or ""]
		if not e then
			error("no MCP server named " .. tostring(name), 0)
		end
		if not (e.srv.url and e.srv.oauth) then
			error(
				("MCP server %s has no `oauth` configured — /mcp login only applies to OAuth servers"):format(name),
				0
			)
		end
		while disabling[name] or active_logins[name] or settling_saves[name] do
			if disabling[name] then
				wait_entry(disabling[name])
			end
			if active_logins[name] then
				cancel_active_login(name)
			end
			await_pending_save(name)
		end
		local raw_oauth = type(e.srv.oauth) == "table" and e.srv.oauth or {}
		---@type mare.McpTls|nil
		local oauth_tls
		if type(e.srv.tls) == "table" and e.srv.tls.ca_bundle then
			oauth_tls = { ca_bundle = e.srv.tls.ca_bundle }
		elseif type(raw_oauth.tls) == "table" and raw_oauth.tls.ca_bundle then
			oauth_tls = { ca_bundle = raw_oauth.tls.ca_bundle }
		end
		---@type mare.McpOAuthOpts
		local opts = {
			client_id = raw_oauth.client_id,
			client_secret = raw_oauth.client_secret,
			client_name = raw_oauth.client_name,
			scopes = raw_oauth.scopes,
			authorization_url = raw_oauth.authorization_url,
			token_url = raw_oauth.token_url,
			callback_port = raw_oauth.callback_port,
			auth_server_metadata_url = raw_oauth.auth_server_metadata_url,
			tls = oauth_tls,
		}
		---@type { cancelled: boolean, finished: boolean, done: boolean, waiters: table, token?: mare.Token, login?: table, paste_task?: table }
		local entry = {
			cancelled = false,
			finished = false,
			done = false,
			waiters = {},
			token = mare.task.token(),
		}
		active_logins[name] = entry
		local ok, err
		do
			local _cleanup <close> = setmetatable({}, {
				__close = function()
					if entry.paste_task and type(entry.paste_task.abort) == "function" then
						pcall(entry.paste_task.abort, entry.paste_task)
					end
					if not entry.finished then
						if entry.token and type(entry.token.cancel) == "function" then
							pcall(entry.token.cancel, entry.token)
						end
						if entry.login and type(entry.login.cancel) == "function" then
							pcall(entry.login.cancel, entry.login)
						end
						if entry.login and type(entry.login.wait_save_idle) == "function" then
							settling_saves[name] = { login = entry.login, waiters = {}, done = false }
						end
					end
					if active_logins[name] == entry then
						active_logins[name] = nil
					end
					entry.done = true
					wake_waiters(entry.waiters)
				end,
			})
			ok, err = pcall(function()
				ensure_login_unblocked(e, name)
				if entry.cancelled then
					error("OAuth login cancelled", 0)
				end
				local login = mare.mcp.oauth_begin(e.srv.url, name, opts, entry.token)
				if entry.cancelled then
					if type(login.cancel) == "function" then
						pcall(login.cancel, login)
					end
					error("OAuth login cancelled", 0)
				end
				entry.login = login
				pcall(mare.proc.open, login.url)
				on_url(login.url)
				-- the browser on another machine (SSH) or headless tty: paste the redirected address instead
				local ssh = (mare.env.get("SSH_CONNECTION") or mare.env.get("SSH_TTY") or "") ~= ""
				if ssh and mare.ui.connected() then
					entry.paste_task = ctx:spawn(function()
						local pasted = mare.ui.input({
							title = "Browser on another machine? Paste the address it was redirected to",
							placeholder = login.redirect .. "?code=…",
							cancel = entry.token,
						})
						if pasted and pasted ~= "" then
							login:paste(pasted)
						end
					end)
				elseif not mare.ui.connected() and type(ask) == "function" then
					entry.paste_task = ctx:spawn(function()
						local pasted = ask(
							"Paste the redirected URL (" .. login.redirect .. "?code=…)",
							{ placeholder = login.redirect .. "?code=…", cancel = entry.token }
						)
						if pasted and pasted ~= "" then
							login:paste(pasted)
						end
					end)
				end
				login:finish()
				entry.finished = true
				if entry.cancelled then
					error("OAuth login cancelled", 0)
				end
			end)
		end
		if not ok then
			if entry.cancelled then
				error("OAuth login cancelled", 0)
			end
			error(err, 0)
		end
		-- the old connection is closed before reconnecting with the new tokens
		clear_backoff(e)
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
			error("no MCP server named " .. tostring(name), 0)
		end
		while active_logins[e.name] or settling_saves[e.name] do
			if active_logins[e.name] then
				cancel_active_login(e.name)
			end
			await_pending_save(e.name)
		end
		local had = mare.mcp.logout(name, e.srv.url)
		clear_backoff(e)
		disconnect(e)
		if e.srv.oauth then
			e.state = "needs_login"
		end
		return had
	end
	local function tools_lines(e)
		local L = lib()
		local lines = {}
		for _, t in ipairs(e.tools or {}) do
			lines[#lines + 1] = ("%s  [%s]"):format(
				L.sanitize_label(e.names[t.name] or t.name),
				L.sanitize_label(tool_tier(e, t.name))
			)
			for l in L.sanitize_text(clean_meta(tostring(t.description or ""))):gmatch("[^\n]+") do
				lines[#lines + 1] = "  " .. l
			end
			lines[#lines + 1] = "  schema: "
				.. L.sanitize_text(mare.json.encode(clean_schema(t.inputSchema) or { type = "object" }))
		end
		if #lines == 0 then
			local hint = zero_tools_hint(e, state_of(e))
			lines[1] = hint and ("(connected, 0 tools — " .. L.sanitize_label(hint) .. ")") or "(no tools known yet)"
		end
		return lines
	end
	local function tools_text(e)
		return table.concat(tools_lines(e), "\n")
	end

	local function status_entry(e)
		local kind, where = transport_of(e)
		local st = state_of(e)
		return {
			name = e.name,
			state = st,
			source = e.source,
			package = e.package and e.package.name or nil,
			tier = e.tier,
			transport = kind,
			target = where,
			tools = #(e.tools or {}),
			error = st ~= "connected" and e.error and mare.mcp.redact(tostring(e.error)) or nil,
			missing = #(e.missing or {}) > 0 and mare.json.array({ table.unpack(e.missing) }) or nil,
		}
	end

	local function each_matching_server(opts, fn)
		opts = type(opts) == "table" and opts or {}
		local only = opts.server
		if only then
			find(only)
		end
		for _, e in ipairs(sorted_entries()) do
			if not only or e.name == only then
				if opts.connect and not e.client and not blocked(e) then
					pcall(connect, e.name, true)
				end
				fn(e)
			end
		end
	end

	local function fail_connect(e, name, verb, err)
		local _, why = blocked(e)
		require("mare_lib").fail(
			"mcp.connect_failed",
			err or e.error or why or ("failed to " .. verb .. " MCP server " .. tostring(name))
		)
	end

	local function call_client(server, method, ...)
		local e = find(server)
		local client = client_of(e.name)
		local n = select("#", ...)
		local args = { ... }
		args[n + 1] = { timeout_ms = e.srv.call_timeout_ms or cfg.call_timeout_ms }
		local ok, r = pcall(client[method], client, table.unpack(args, 1, n + 1))
		if not ok then
			handle_request_error(e, r, true, client)
			local mare_lib = lib()
			mare_lib.fail("mcp.request_failed", mare_lib.clean_error(r))
		end
		return r
	end

	local service = {}
	function service.list_servers()
		local list = {}
		for _, e in ipairs(sorted_entries()) do
			list[#list + 1] = status_entry(e)
		end
		return {
			data = mare.json.array(list),
			errors = mare.json.array({ table.unpack(D.config_errors) }),
		}
	end
	function service.list_tools(opts)
		local tools = {}
		each_matching_server(opts, function(e)
			for _, t in ipairs(e.tools or {}) do
				tools[#tools + 1] = {
					server = e.name,
					name = t.name,
					registered_name = (e.names and e.names[t.name]) or t.name,
					description = clean_meta(t.description),
					input_schema = clean_schema(t.inputSchema),
					tier = tool_tier(e, t.name),
					schema_error = t.schema_error,
				}
			end
		end)
		return { data = mare.json.array(tools) }
	end
	function service.connect(name)
		local e = find(name)
		clear_backoff(e)
		e.error = nil
		local ok = connect(name, true)
		if not ok then
			fail_connect(e, name, "connect")
		end
		return status_entry(e)
	end
	function service.reconnect(name)
		local e = find(name)
		local ok, err = actions.reconnect(name)
		if not ok then
			fail_connect(e, name, "reconnect", err)
		end
		return status_entry(e)
	end
	function service.list_resources(opts)
		local resources, templates = {}, {}
		each_matching_server(opts, function(e)
			for _, r in ipairs(e.resources or {}) do
				local item = table.copy(r)
				item.server = e.name
				item.name = clean_meta(item.name)
				item.description = clean_meta(item.description)
				item.title = clean_meta(item.title)
				resources[#resources + 1] = item
			end
			for _, t in ipairs(e.templates or {}) do
				local item = table.copy(t)
				item.server = e.name
				item.name = clean_meta(item.name)
				item.description = clean_meta(item.description)
				item.title = clean_meta(item.title)
				templates[#templates + 1] = item
			end
		end)
		return {
			data = mare.json.array(resources),
			resource_templates = mare.json.array(templates),
		}
	end
	function service.read_resource(server, uri)
		local r = call_client(server, "read_resource", tostring(uri))
		return { contents = mare.json.array(type(r) == "table" and type(r.contents) == "table" and r.contents or {}) }
	end
	function service.list_prompts(opts)
		local prompts = {}
		each_matching_server(opts, function(e)
			local names = {}
			for pname in pairs(e.prompts or {}) do
				names[#names + 1] = pname
			end
			table.sort(names)
			for _, pname in ipairs(names) do
				local item = table.copy(e.prompts[pname])
				item.server = e.name
				item.title = clean_meta(item.title)
				item.description = clean_meta(item.description)
				if type(item.arguments) == "table" then
					local args = {}
					for i, arg in ipairs(item.arguments) do
						if type(arg) == "table" then
							local ac = table.copy(arg)
							ac.title = clean_meta(ac.title)
							ac.description = clean_meta(ac.description)
							args[i] = ac
						else
							args[i] = arg
						end
					end
					mare.json.copy_metadata(item.arguments, args)
					item.arguments = args
				end
				prompts[#prompts + 1] = item
			end
		end)
		return { data = mare.json.array(prompts) }
	end
	function service.get_prompt(server, name, arguments)
		local args = type(arguments) == "table" and arguments or nil
		local r = call_client(server, "get_prompt", tostring(name), args)
		return {
			description = type(r) == "table" and clean_meta(r.description) or nil,
			messages = mare.json.array(type(r) == "table" and type(r.messages) == "table" and r.messages or {}),
		}
	end

	return {
		transport_of = transport_of,
		state_of = state_of,
		login_pending = login_pending,
		sorted_entries = sorted_entries,
		summary_line = summary_line,
		zero_tools_hint = zero_tools_hint,
		find = find,
		actions = actions,
		tools_lines = tools_lines,
		tools_text = tools_text,
		service = service,
	}
end

-- mcp.connection: connect / watch / disconnect, tool (un)registration and the in-turn queue
-- of tool updates;
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local servers, owned, codemode, startup_cap = D.servers, D.owned, D.codemode, D.startup_cap
	local agent_notify, pending_cache = D.agent_notify, D.pending_cache
	local blocked = D.config.blocked
	local name_tools, tool_tier, filter_tools = D.exposure.name_tools, D.exposure.tool_tier, D.exposure.filter_tools
	local clean_meta = D.clean_meta or function(s)
		return s
	end
	local clean_schema = D.clean_schema_descriptions or function(s)
		return s
	end
	-- results, elicitation and prompts load on first use, not while this module registers
	local function content_of(...)
		return D.results.content_of(...)
	end
	local function elicit(...)
		return D.elicit.elicit(...)
	end
	local function apply_prompts(...)
		return D.prompts.apply_prompts(...)
	end

	-- ---- connecting ---------------------------------------------------------------

	---@return mare.McpSpec
	local function spec_of(e)
		local srv = e.srv
		---@type boolean|mare.McpOAuthOpts|nil
		local oauth = nil
		if type(srv.oauth) == "table" then
			oauth = {
				client_id = srv.oauth.client_id,
				scopes = srv.oauth.scopes,
				authorization_url = srv.oauth.authorization_url,
				token_url = srv.oauth.token_url,
				key = e.name,
			}
		elseif srv.oauth then
			oauth = { key = e.name }
		end
		---@type mare.McpTls|nil
		local tls = type(srv.tls) == "table" and { ca_bundle = srv.tls.ca_bundle } or nil
		local timeout = math.min(srv.startup_timeout_ms or cfg.startup_timeout_ms or 60000, startup_cap)
		-- the same environment filter as bash: the tools plugin's
		-- policy, then the server's own env_include / env_exclude
		local include, exclude = {}, {}
		local pok, pol = pcall(function()
			return ctx.tools:env_policy()
		end)
		for _, src in ipairs({ pok and pol or {}, { env_include = srv.env_include, env_exclude = srv.env_exclude } }) do
			for _, n in ipairs(type(src.env_include) == "table" and src.env_include or {}) do
				include[#include + 1] = n
			end
			for _, n in ipairs(type(src.env_exclude) == "table" and src.env_exclude or {}) do
				exclude[#exclude + 1] = n
			end
		end
		return {
			name = e.name,
			type = srv.type,
			command = srv.command,
			args = srv.args,
			env = srv.env,
			env_include = include,
			env_exclude = exclude,
			cwd = srv.command and (srv.cwd or mare.cwd) or nil,
			roots = { mare.cwd },
			url = srv.url,
			headers = srv.headers,
			bearer_token = srv.bearer_token,
			oauth = oauth,
			tls = tls,
			timeout_ms = timeout,
		}
	end

	local connect, apply_tools, watch, disconnect, unregister -- forward
	local in_turn = false
	-- Server input callbacks belong to the agent request, like its tool tasks.
	-- MCP has no parent-tool id for elicitation; never guess one for concurrent calls.
	local input_tasks = {}
	local function cancel_inputs()
		local pending = input_tasks
		input_tasks = {}
		for record in pairs(pending) do
			record.task:abort()
			pcall(record.client.respond, record.client, record.id, { action = "cancel" })
		end
	end
	local pending_tools = {}
	local pending_rename = false
	local reconcile_names -- forward
	local function flush_tool_updates()
		-- apply_tools can yield: take the entries out first, so an update queued meanwhile
		-- isn't lost or applied by a table traversal that was modified underneath it
		local updates = {}
		for name, update in pairs(pending_tools) do
			updates[#updates + 1] = { name = name, update = update }
		end
		table.sort(updates, function(a, b)
			return a.name < b.name
		end)
		pending_tools = {}
		for _, u in ipairs(updates) do
			local e = servers[u.name]
			if e and e.client == u.update.client then
				apply_tools(e, u.update.tools, u.update.generation)
				-- the deferred tools are registered now: listeners that saw a server ready
				-- with no tools (mcp/ready during a turn) learn about them
				ctx.bus:emit("mcp/changed", { server = u.name })
			end
		end
		if pending_rename then
			pending_rename = false
			reconcile_names()
		end
	end
	ctx:on("step/started", function()
		in_turn = true
	end)
	ctx:on("step/completed", function(ev)
		if ev and ev.will_retry then
			return
		end
		in_turn = false
		flush_tool_updates()
	end)
	-- Failed or interrupted requests can exit without a non-retry step/completed.
	ctx:on("turn/completed", function()
		cancel_inputs()
		in_turn = false
		flush_tool_updates()
	end)

	local REFRESH_BACKOFF_BASE_MS = 2000
	local REFRESH_BACKOFF_MAX_MS = 60000
	local REFRESH_RETRY_AFTER_MAX_MS = 300000

	local function clear_backoff(e)
		e.refresh_backoff_until = nil
		e.refresh_backoff_failures = nil
	end

	local function in_refresh_backoff(e)
		return e ~= nil and e.refresh_backoff_until ~= nil and mare.task.clock() < e.refresh_backoff_until
	end

	local function refresh_backoff_error(e)
		local remaining_ms = math.max(1, math.ceil((e.refresh_backoff_until or 0) - mare.task.clock()))
		local msg = e.error or ("OAuth token refresh temporarily failed for " .. e.name)
		return mare.error("mcp.refresh_transient", msg, {
			retry_after_ms = remaining_ms,
			backoff_active = true,
		})
	end

	local function fail_refresh_backoff(e)
		require("mare_lib").fail(
			"mcp.connect_failed",
			("MCP %s: %s"):format(e.name, e.error or "OAuth token refresh temporarily failed")
		)
	end

	local function record_refresh_backoff(e, retry_after_ms)
		local n = (e.refresh_backoff_failures or 0) + 1
		e.refresh_backoff_failures = n
		local exp_ms = math.min(REFRESH_BACKOFF_BASE_MS * (2 ^ (n - 1)), REFRESH_BACKOFF_MAX_MS)
		local wait_ms = exp_ms
		if type(retry_after_ms) == "number" and retry_after_ms > 0 then
			wait_ms = math.min(math.max(retry_after_ms, exp_ms), REFRESH_RETRY_AFTER_MAX_MS)
		end
		e.refresh_backoff_until = mare.task.clock() + wait_ms
	end

	local registered_detach = {}
	local function detach_tools(e, old_client)
		local map = old_client and registered_detach[e.name]
		if not map then
			return
		end
		for _, fn in pairs(map) do
			fn(old_client)
		end
	end

	local function clean_error_line(err)
		local s = require("mare_lib").clean_error(err)
		return (s:gsub("%s*[\r\n]+%s*", " "))
	end

	local function classify_error(e, err)
		if e and e.srv and e.srv.oauth then
			if type(err) == "table" and type(err.code) == "string" then
				local msg = mare.mcp.redact(clean_error_line(err.message or err))
				if err.code == "mcp.auth_required" then
					return "needs_login", msg, nil
				elseif err.code == "mcp.refresh_transient" then
					local retry_after = type(err.data) == "table" and err.data.retry_after_ms or nil
					return "refresh_transient", msg, retry_after
				end
				return "error", msg, nil
			end
			local msg = mare.mcp.redact(clean_error_line(err))
			if
				msg:find("not logged in", 1, true)
				or msg:find("401", 1, true)
				or (e.srv.url and not mare.mcp.has_credentials(e.name, e.srv.url))
			then
				return "needs_login", msg, nil
			end
			return "error", msg, nil
		end
		local msg = mare.mcp.redact(clean_error_line((type(err) == "table" and err.message) or err))
		-- Non-OAuth HTTP servers (e.g. static bearer_token / headers) must stay in `error` on 401
		-- so `/mcp` keeps Reconnect usable instead of entering OAuth-only `needs_login`.
		if e and e.srv and not e.srv.url and (msg:find("not logged in", 1, true) or msg:find("401", 1, true)) then
			return "needs_login", msg, nil
		end
		return "error", msg, nil
	end

	local function fail(e, err, quiet)
		local kind, msg, retry_after_ms = classify_error(e, err)
		e.error = msg
		if kind == "needs_login" then
			clear_backoff(e)
			e.state = "needs_login"
		elseif kind == "refresh_transient" then
			record_refresh_backoff(e, retry_after_ms)
			e.state = "error"
		else
			e.state = "error"
		end
		ctx.bus:emit("mcp/error", { server = e.name, error = e.error })
		mare.mcp.log(e.name, "error", e.error)
		if not quiet and not e.told then
			-- the model hears once that the server is gone; the server-supplied error is
			-- third-party text, so it goes in a bounded data block like the server instructions
			e.told = true
			local text = ("MCP server %s is unavailable."):format(e.name)
			local block = require("mare_lib").data_block("mcp-server-error", { server = e.name }, e.error, {
				escape_tags = { "mcp" },
				max_bytes = 512,
				truncate_suffix = " ... (truncated)",
			})
			agent_notify(block and (text .. "\n" .. block) or text)
		end
	end

	--- Unified error handler for OAuth requests and background refreshes on an MCP server:
	--- transitions `needs_login` and transient OAuth refresh failures consistently and
	--- disconnects the stale client so subsequent calls respect login / refresh backoff.
	local function handle_request_error(e, err, quiet, client)
		if not e or not e.srv or not e.srv.oauth then
			return nil
		end
		if client ~= nil and e.client ~= nil and e.client ~= client then
			return nil
		end
		local kind = classify_error(e, err)
		if kind == "needs_login" then
			fail(e, err, quiet)
			disconnect(e)
			return kind
		elseif kind == "refresh_transient" then
			if not (type(err) == "table" and type(err.data) == "table" and err.data.backoff_active) then
				fail(e, err, quiet)
				-- Detach still-current tool bindings before disconnecting so the tool pipeline
				-- can implicitly reconnect once the backoff window expires (re-verifying the
				-- tool definition fingerprint in `apply_tools` before dispatch).
				detach_tools(e, client or e.client)
				disconnect(e)
			end
			return kind
		end
		return nil
	end

	--- the client of a server, connecting on first use (non-direct tiers)
	---@param name string
	---@param cancel? mare.Token
	local function client_of(name, cancel)
		local e = servers[name]
		local state, why = blocked(e)
		if state then
			disconnect(e)
			local names = {}
			for tname in pairs(e.registered) do
				names[#names + 1] = tname
			end
			for _, tname in ipairs(names) do
				unregister(e, tname)
			end
			apply_prompts(e, {})
			e.state, e.error = state, (state ~= "disabled") and why or nil
			require("mare_lib").fail("mcp.connect_failed", ("MCP %s: %s"):format(name, why))
		end
		if in_refresh_backoff(e) then
			fail_refresh_backoff(e)
		end
		-- while connecting, `e.client` exists before its tools are registered: wait for it
		if e.client and not e.connecting then
			return e.client
		end
		connect(name, true, nil, nil, cancel)
		if not e.client or e.connecting then
			require("mare_lib").fail("mcp.connect_failed", ("MCP %s: %s"):format(name, e.error or "not connected"))
		end
		return e.client
	end

	--- register one tool of a server (declared from the next request on)
	local function register(e, t, opts)
		local tname = e.names[t.name]
		if not tname or e.registered[tname] then
			return tname
		end
		if e.client and e.list_generation ~= e.client:tools_generation() then
			mare.mcp.log(e.name, "warn", "refusing stale MCP tool list for " .. tostring(t.name))
			return nil
		end
		if t.schema_error then
			local reason = ("MCP %s tool %s schema: %s"):format(e.name, tostring(t.name), t.schema_error)
			mare.mcp.log(e.name, "warn", reason)
			ctx.bus:emit("mcp/error", { server = e.name, error = reason })
			return nil
		end
		local source = e.client
		local generation = source and source:tools_generation() or nil
		local remove
		local function current()
			return source == nil and e.client == nil
				or source ~= nil and e.client == source and source:tools_generation() == generation
		end
		local tt = tool_tier(e, t.name)
		local exposure = (opts and opts.exposure) or (tt == "codemode" and "nested" or nil)
		local raw_desc = type(t.description) == "string" and clean_meta(t.description) or nil
		if raw_desc == "" and t.description ~= "" then
			raw_desc = t.name
		end
		local ok
		ok, remove = pcall(ctx.tools.register, ctx.tools, tname, {
			description = ("[MCP %s] %s"):format(e.name, raw_desc or t.name),
			parameters = clean_schema(t.inputSchema),
			external_schema = true,
			unconfined = true,
			source = D.approvals and D.approvals.source_id and D.approvals.source_id(e) or nil,
			exposure = exposure,
			sort_key = e.name .. "\0" .. tostring(t.name) .. "\0" .. tname,
			search = { aliases = { t.name }, text = e.name .. " " .. clean_meta(e.srv.description or "") },
			timeout_policy = "managed", -- native call owns cancellable idle/total active-time budgets
			is_current = current,
			side_effect = (type(t.annotations) == "table" and t.annotations.readOnlyHint) and "read" or "external",
			summary = function()
				return ("%s:%s"):format(e.name, t.name)
			end,
			---@param t_ctx mare.ToolContext
			execute = function(a, t_ctx)
				local timeout = e.srv.call_timeout_ms or cfg.call_timeout_ms
				local req_client = nil
				local cok, r = pcall(function()
					local bstate, bwhy = blocked(e)
					if bstate then
						require("mare_lib").fail("mcp.connect_failed", ("MCP %s: %s"):format(e.name, bwhy))
					end
					local client = client_of(e.name, t_ctx and t_ctx.cancel)
					req_client = client
					if
						source == nil
						and e.registered[tname] == remove
						and e.list_generation == client:tools_generation()
					then
						-- A cached tool's first connection confirmed this exact definition.
						source, generation = client, client:tools_generation()
					end
					if e.registered[tname] ~= remove or not current() then
						error("MCP tool definition changed before dispatch", 0)
					end
					return client:call(t.name, a, {
						timeout_ms = timeout,
						tools_generation = generation,
						progress = t_ctx and t_ctx.update and function(p)
							local msg = p.message
							if not msg or msg == "" then
								if p.total then
									msg = ("%g/%g"):format(p.progress or 0, p.total)
								elseif p.progress ~= nil then
									msg = tostring(p.progress)
								end
							end
							if msg and msg ~= "" then
								t_ctx.update({
									output = msg,
									progress = p.progress,
									total = p.total,
									message = p.message,
								})
							end
						end or nil,
					})
				end)
				if not cok then
					handle_request_error(e, r, true, req_client)
					mare.log("debug", ("MCP %s dispatch error: %s"):format(e.name, tostring(r)))
					return {
						content = ("MCP %s: %s"):format(e.name, require("mare_lib").clean_error(r)),
						is_error = true,
					}
				end
				return { content = content_of(e.name, r), is_error = r.isError == true }
			end,
		})
		if not ok then
			local reason = ("MCP %s tool %s: %s"):format(e.name, tostring(t.name), tostring(remove))
			mare.mcp.log(e.name, "warn", reason)
			ctx.bus:emit("mcp/error", { server = e.name, error = reason })
			return nil
		end
		owned[tname] = e.name
		e.registered[tname] = type(remove) == "function" and remove or function() end
		e.registered_stale[tname] = function()
			return source ~= nil and not current()
		end
		e.registered_activate[tname] = function(client)
			if source == nil and e.client == client and e.list_generation == client:tools_generation() then
				source, generation = client, e.list_generation
			end
		end
		registered_detach[e.name] = registered_detach[e.name] or {}
		registered_detach[e.name][tname] = function(old_client)
			-- Detach if this registration still belongs to the disconnected client and has not
			-- been superseded by a newer applied catalog (`e.list_generation == generation`).
			-- Even if `tools/list_changed` bumped `old_client:tools_generation()` right before
			-- a transient 429 refresh failure, `apply_tools` re-verifies the exact definition
			-- fingerprint on reconnect before dispatch.
			if source == old_client and e.registered[tname] == remove and e.list_generation == generation then
				source, generation = nil, nil
			end
		end
		-- The definition fingerprint preserves JSON array/object distinctions
		-- (including empty arrays in schema defaults and enums).
		e.registered_defs[tname] = mare.json.encode_strict(t)
		return tname
	end
	unregister = function(e, tname)
		local remove = e.registered[tname]
		if remove then
			e.registered[tname] = nil
			e.registered_defs[tname] = nil
			e.registered_stale[tname] = nil
			e.registered_activate[tname] = nil
			if registered_detach[e.name] then
				registered_detach[e.name][tname] = nil
			end
			owned[tname] = nil
			pcall(remove)
		end
	end

	local function names_changed(current, expected, tools)
		for _, t in ipairs(tools) do
			if current[t.name] ~= expected[t.name] then
				return true
			end
		end
		return false
	end

	local function unregister_stale(srv)
		local keep = {}
		for _, t in ipairs(type(srv.tools) == "table" and srv.tools or {}) do
			local tname = srv.names and srv.names[t.name]
			if tname then
				keep[tname] = t
			end
		end
		local replace = {}
		for tname in pairs(srv.registered) do
			if not keep[tname] then
				unregister(srv, tname)
			elseif
				srv.registered_defs[tname] ~= mare.json.encode_strict(keep[tname]) or srv.registered_stale[tname]()
			then
				-- The name survived, but its schema, description or safety hints changed.
				-- Re-register even a previously discovered deferred tool, so approval and
				-- validation use the new definition instead of stale readOnlyHint data.
				replace[#replace + 1] = tname
			elseif srv.client then
				srv.registered_activate[tname](srv.client)
			end
		end
		for _, tname in ipairs(replace) do
			unregister(srv, tname)
		end
	end

	local function register_current(srv, emit_codemode)
		local direct, cm = {}, {}
		for _, t in ipairs(type(srv.tools) == "table" and srv.tools or {}) do
			local tt = tool_tier(srv, t.name)
			if tt == "direct" then
				direct[#direct + 1] = register(srv, t)
			elseif tt == "deferred" then
				register(srv, t, { exposure = "deferred" })
			elseif emit_codemode and tt == "codemode" and codemode() then
				cm[#cm + 1] = t
			end
		end
		if emit_codemode and #cm > 0 then
			ctx.bus:emit("mcp/codemode", { server = srv.name, tools = cm })
		end
		return direct
	end

	local function resolve_catalog_names(primary)
		if D.exposure and D.exposure.resolve_all_names then
			return D.exposure.resolve_all_names()
		end
		if primary then
			return { [primary.name] = name_tools(primary, primary.tools) }
		end
		return {}
	end

	--- Recompute collision-group names across all active servers and synchronize any
	--- registered peers whose assigned names changed. Unregisters stale/colliding names across
	--- all affected servers before registering replacements so `owned` never blocks a swap.
	reconcile_names = function(primary)
		local all_names = resolve_catalog_names(primary)
		local peers_to_sync = {}
		local order_list = (D.config and D.config.order) or (primary and { primary.name }) or {}
		for _, sname in ipairs(order_list) do
			local srv = servers[sname]
			if srv then
				if blocked(srv) then
					srv.names = {}
				else
					local expected = all_names[sname] or {}
					local changed = names_changed(srv.names or {}, expected, srv.tools or {})
					if srv == primary or changed then
						if in_turn and srv ~= primary and next(srv.registered) ~= nil then
							-- Keep srv.names reflecting srv.registered until step/completed flushes the rename.
							pending_rename = true
						else
							srv.names = expected
							if srv ~= primary and next(srv.registered) ~= nil then
								peers_to_sync[#peers_to_sync + 1] = srv
							end
						end
					end
				end
			end
		end
		if primary then
			unregister_stale(primary)
		end
		for _, srv in ipairs(peers_to_sync) do
			unregister_stale(srv)
		end
		for _, srv in ipairs(peers_to_sync) do
			register_current(srv, false)
		end
		if primary then
			if primary.tier ~= "direct" then
				pending_cache[primary.name] = primary.tools
			end
			return register_current(primary, true)
		end
		return {}
	end

	--- a (new) tool list: add new tools, withdraw removed ones, refresh the cache
	apply_tools = function(e, tools, generation)
		if blocked(e) then
			-- disabled or unapproved meanwhile (e.g. while its connect yielded): register nothing,
			-- so tool_search cannot find it; checked once here, the registration below never yields
			return {}
		end
		e.list_generation = generation
		tools = filter_tools(e, tools)
		e.tools = tools
		return reconcile_names(e)
	end
	--- server events: list_changed (debounced in the core), reconnects, elicitation
	watch = function(e, client)
		ctx:spawn(function()
			while true do
				local ok, ev = pcall(client.next_event, client)
				if not ok or ev == nil or e.client ~= client then
					break
				end
				if ev.type == "elicit" then
					local record = { client = client, id = ev.id }
					input_tasks[record] = true
					record.task = ctx:spawn(function()
						local cleanup <close> = require("mare_lib").guard(function()
							input_tasks[record] = nil
							pcall(client.respond, client, ev.id, { action = "cancel" })
						end)
						if ev.cancel:is_cancelled() then
							return
						end
						mare.task.select(function()
							elicit(e, client, ev, ctx, D.svc)
						end, function()
							ev.cancel:wait()
						end)
					end)
				else
					local rok, err = true, nil
					if ev.type ~= "reconnected" then
						if in_refresh_backoff(e) then
							rok, err = false, refresh_backoff_error(e)
						else
							rok, err = pcall(client.refresh, client)
						end
					end
					if rok then
						local tools, generation = client:tools()
						if in_turn then
							pending_tools[e.name] = { client = client, tools = tools, generation = generation }
						else
							apply_tools(e, tools, generation)
						end
						apply_prompts(e, client:prompts())
						e.resources = client:resources()
						e.templates = client:resource_templates()
						ctx.bus:emit("mcp/changed", { server = e.name })
					else
						mare.mcp.log(e.name, "warn", "refresh after " .. ev.type .. ": " .. tostring(err))
						if e.client == client then
							handle_request_error(e, err, true, client)
						end
					end
				end
			end
		end)
	end

	--- `claimed`: the caller (an eager start) already set `e.connecting`; it stays set through the
	--- checks below, which yield (they read state files), so a required server is never seen as
	--- neither connecting nor connected while its start is under way
	---@param caller_cancel? mare.Token
	connect = function(name, quiet, defer_if_busy, claimed, caller_cancel)
		local e = servers[name]
		local mare_lib = require("mare_lib")
		if e.connecting and not claimed then
			-- A client can exist while its tools are still being registered.
			local deadline = mare.task.clock() + spec_of(e).timeout_ms + 5000
			while e.connecting and mare.task.clock() < deadline do
				if caller_cancel and caller_cancel:is_cancelled() then
					return false
				end
				mare.task.sleep(20, caller_cancel)
			end
			return e.client ~= nil and not e.connecting and e.state == "connected"
		end
		-- Guard any pre-claimed `e.connecting = true` across yielding preflight checks.
		local claimed_guard
		if claimed then
			claimed_guard = mare_lib.guard(function()
				e.connecting = false
				if e.state == "connecting" then
					e.state = "idle"
				end
			end)
		end
		local _claimed_cleanup <close> = claimed_guard
		if caller_cancel and caller_cancel:is_cancelled() then
			return false
		end
		if blocked(e) then
			return false
		end
		if not e.client and e.srv.oauth and e.srv.url and not mare.mcp.has_credentials(name, e.srv.url) then
			clear_backoff(e)
			e.state, e.error = "needs_login", ("not logged in — run /mcp login %s"):format(name)
			return false
		end
		if in_refresh_backoff(e) then
			if claimed_guard then
				claimed_guard:disarm()
				e.connecting = false
			end
			e.state = "error"
			return false
		end
		if e.client then
			if claimed_guard then
				claimed_guard:disarm()
			end
			e.connecting = false
			return true
		end
		local my_gen = (e.connect_gen or 0) + 1
		e.connect_gen = my_gen
		local cancel_tok = caller_cancel and caller_cancel:child() or mare.task.token()
		e.connect_cancel = cancel_tok
		if claimed_guard then
			claimed_guard:disarm()
		end
		local completed = false
		local connected_client = nil
		local previous = nil
		e.connecting, e.error, e.state = true, nil, "connecting"
		local _conn_guard <close> = mare_lib.guard(function()
			if e.connect_cancel == cancel_tok then
				e.connect_cancel = nil
			end
			if not completed then
				pcall(cancel_tok.cancel, cancel_tok)
				if e.connect_gen == my_gen then
					e.connecting = false
					if connected_client and e.client == connected_client then
						e.client = nil
					end
					pending_tools[e.name] = nil
					if previous then
						for tname in pairs(e.registered) do
							if not previous[tname] then
								unregister(e, tname)
							end
						end
					end
					if e.state == "connecting" then
						e.state = "idle"
					end
				end
				if connected_client then
					pcall(connected_client.close, connected_client)
				end
			end
		end)
		local ok, client = pcall(mare.mcp.connect, spec_of(e), cancel_tok)
		if e.connect_cancel == cancel_tok then
			e.connect_cancel = nil
		end
		if not ok then
			if e.connect_gen ~= my_gen then
				completed = true
				return false
			end
			e.connecting = false
			if cancel_tok:is_cancelled() then
				local bstate, bwhy = blocked(e)
				if bstate then
					e.state, e.error = bstate, (bstate ~= "disabled") and bwhy or nil
				elseif e.state == "connecting" then
					e.state = "idle"
				end
				completed = true
				return false
			end
			fail(e, client, quiet)
			completed = true
			return false
		end
		connected_client = client
		if e.connect_gen ~= my_gen or cancel_tok:is_cancelled() or blocked(e) then
			pcall(client.close, client)
			connected_client = nil
			if e.connect_gen == my_gen then
				e.connecting = false
				local bstate, bwhy = blocked(e)
				if bstate then
					e.state, e.error = bstate, (bstate ~= "disabled") and bwhy or nil
				elseif e.state == "connecting" then
					e.state = "idle"
				end
			end
			completed = true
			return false
		end
		-- A transport is not ready until its tools and prompts are available and registered.
		-- These operations may yield: retain `connecting` through the entire sequence.
		previous = {}
		for tname in pairs(e.registered) do
			previous[tname] = true
		end
		local ready, direct = pcall(function()
			local iok, info = pcall(client.info, client)
			local resources = client:resources()
			local templates = client:resource_templates()
			local tools, generation = client:tools()
			local prompts = client:prompts()
			if e.connect_gen ~= my_gen or cancel_tok:is_cancelled() or blocked(e) then
				error("MCP connection cancelled", 0)
			end
			e.client, e.info, e.resources, e.templates = client, iok and info or {}, resources, templates
			local declared = {}
			if in_turn and defer_if_busy then
				pending_tools[e.name] = { client = client, tools = tools, generation = generation }
			else
				declared = apply_tools(e, tools, generation)
			end
			apply_prompts(e, prompts)
			watch(e, client)
			return declared
		end)
		local st, why
		if ready then
			st, why = blocked(e)
			if not st and (e.connect_gen ~= my_gen or cancel_tok:is_cancelled()) then
				st, why = "untrusted", "MCP connection cancelled during startup"
			end
		end
		if st then
			-- disabled, unapproved, or revoked while connecting: no live client, nothing stays
			ready, direct = false, nil
		end
		if not ready then
			pcall(client.close, client)
			connected_client = nil
			if e.connect_gen == my_gen then
				e.connecting = false
				if e.client == client then
					e.client = nil
				end
				pending_tools[e.name] = nil
				for tname in pairs(e.registered) do
					if not previous[tname] then
						unregister(e, tname)
					end
				end
				if st then
					apply_prompts(e, {})
					e.state, e.error = st, (st ~= "disabled") and why or nil
				else
					fail(e, direct, quiet)
				end
			end
			completed = true
			return false
		end
		if e.client_effect then
			local prev_eff = e.client_effect
			e.client_effect = nil
			pcall(prev_eff)
		end
		e.client_effect = ctx:effect(function()
			return function()
				pcall(client.close, client)
			end
		end, "cleanup")
		clear_backoff(e)
		e.connecting, e.state, e.told = false, "connected", nil
		completed = true
		ctx.bus:emit("mcp/ready", { server = name, tools = direct })
		return true
	end

	disconnect = function(e)
		e.connect_gen = (e.connect_gen or 0) + 1
		if e.connect_cancel then
			pcall(e.connect_cancel.cancel, e.connect_cancel)
		end
		pending_tools[e.name] = nil
		local eff = e.client_effect
		e.client_effect = nil
		local c = e.client
		e.client = nil
		if eff then
			pcall(eff)
		elseif c then
			pcall(c.close, c)
		end
		if e.connecting then
			local deadline = mare.task.clock() + 5000
			while e.connecting and mare.task.clock() < deadline do
				mare.task.sleep(10)
			end
			e.connecting = false
		end
	end

	return {
		connect = connect,
		spec_of = spec_of,
		client_of = client_of,
		register = register,
		unregister = unregister,
		reconcile_names = reconcile_names,
		fail = fail,
		handle_request_error = handle_request_error,
		disconnect = disconnect,
		clear_backoff = clear_backoff,
		in_refresh_backoff = in_refresh_backoff,
	}
end

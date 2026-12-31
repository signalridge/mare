-- Generic web capabilities. Backends own retrieval; this service owns selection and tools.
return {
	name = "web",
	provide = { "web" },
	inject = { "tools", "bus" },
	config_schema = {
		web_search = {
			type = "enum",
			choices = { "disabled", "cached", "indexed", "live" },
			default = "cached",
			desc = "Search mode passed to the search backend (OpenAI hosted search is provider-openai web_search / web_search_config).",
		},
		search = {
			type = "boolean",
			default = true,
			desc = "Offer the web search tool; it appears only when a search backend is registered.",
		},
		fetch = { type = "boolean", default = true, desc = "Offer the web fetch tool." },
		search_max_queries = { type = "integer", default = 10, desc = "Most queries in one search call." },
		search_max_results = { type = "integer", default = 10, desc = "Most results per query." },
		search_summary_max_chars = { type = "integer", default = 800, desc = "Characters kept of a result summary." },
		search_timeout_ms = { type = "integer", default = 30000, desc = "Search timeout." },
		fetch_timeout_ms = { type = "integer", default = 30000, desc = "Fetch timeout." },
		fetch_max_output_chars = {
			type = "integer",
			default = 50000,
			desc = "Most characters one web_fetch call returns.",
		},
		native_max_uses = {
			type = "integer",
			default = 5,
			desc = "Most native-search uses per request, passed to the search backend (no built-in backend reads it).",
		},
		search_provider = {
			type = "string",
			desc = "Search provider name (overridden by MARE_WEB_SEARCH_PROVIDER).",
		},
		fetch_provider = { type = "string", desc = "Fetch provider name (overridden by MARE_WEB_FETCH_PROVIDER)." },
		allowed_domains = {
			type = "list",
			items = { type = "string" },
			desc = "Search backend: only these domains (exclusive with blocked_domains; no built-in backend reads it).",
		},
		blocked_domains = {
			type = "list",
			items = { type = "string" },
			desc = "Search backend: never these domains (exclusive with allowed_domains; no built-in backend reads it).",
		},
		context_size = {
			type = "enum",
			choices = { "low", "medium", "high" },
			desc = "Search context size passed to the search backend (no built-in backend reads it).",
		},
		location = {
			type = "map",
			desc = "Approximate user location passed to the search backend (no built-in backend reads it).",
		},
		native_version = {
			type = "string",
			desc = "Native search tool version passed to the search backend (no built-in backend reads it).",
		},
	},
	apply = function(ctx, cfg)
		cfg.search_provider = mare.env("MARE_WEB_SEARCH_PROVIDER") or cfg.search_provider
		cfg.fetch_provider = mare.env("MARE_WEB_FETCH_PROVIDER") or cfg.fetch_provider
		assert(
			cfg.web_search == "disabled"
				or cfg.web_search == "cached"
				or cfg.web_search == "indexed"
				or cfg.web_search == "live",
			"web_search must be disabled, cached, indexed or live"
		)
		for _, key in ipairs({
			"search_max_queries",
			"search_max_results",
			"search_summary_max_chars",
			"search_timeout_ms",
			"fetch_timeout_ms",
			"fetch_max_output_chars",
			"native_max_uses",
		}) do
			assert(
				type(cfg[key]) == "number" and cfg[key] > 0 and cfg[key] % 1 == 0 and cfg[key] < 2147483648,
				key .. " must be a positive bounded integer"
			)
		end
		assert(type(cfg.search) == "boolean" and type(cfg.fetch) == "boolean", "search/fetch must be booleans")
		assert(
			not (cfg.allowed_domains and cfg.blocked_domains),
			"allowed_domains and blocked_domains are mutually exclusive"
		)
		if cfg.context_size then
			assert(
				cfg.context_size == "low" or cfg.context_size == "medium" or cfg.context_size == "high",
				"invalid context_size"
			)
		end
		-- the optional llm and context services, read on each call
		local svc = require("mare_lib").followers(ctx, { "llm", "context" })
		local service, has_selected = require("web.registry")(ctx, cfg, svc)
		local web = require("mare_lib").service(ctx, "web", service)
		require("web.tools")(ctx, cfg, web, has_selected)
		local function valid_mode(mode)
			return mode == "disabled" or mode == "cached" or mode == "indexed" or mode == "live"
		end
		local function invalidate_web()
			ctx.tools:invalidate()
			if svc.context then
				svc.context:invalidate()
			end
		end
		local function selected_id(res)
			for _, p in ipairs(res.data) do
				if p.selected then
					return p.provider_id
				end
			end
			return nil
		end
		ctx:on("kernel/doctor", function(checks)
			for _, kind in ipairs({ "search", "fetch" }) do
				local rows = web:list_providers(kind).data or {}
				local detail
				if #rows == 0 then
					detail = "none"
				else
					local parts = {}
					for _, p in ipairs(rows) do
						local flags = { p.available and "available" or "unavailable" }
						if p.selected then
							flags[#flags + 1] = "selected"
						end
						if p.unconfined then
							flags[#flags + 1] = "unconfined"
						end
						parts[#parts + 1] = ("%s (%s)"):format(tostring(p.provider_id), table.concat(flags, ", "))
					end
					detail = table.concat(parts, ", ")
				end
				checks[#checks + 1] = { name = "web " .. kind .. " backends", ok = true, detail = detail }
			end
		end)
		ctx:on("option/changed", function(ev)
			if ev.name == "web_search" then
				if valid_mode(ev.value) then
					cfg.web_search = ev.value
					invalidate_web()
				else
					mare.log("warn", "mare.o.web_search: must be disabled, cached, indexed or live")
				end
			elseif ev.name == "web_search_provider" or ev.name == "search_provider" then
				if ev.value == nil or (type(ev.value) == "string" and ev.value ~= "") then
					cfg.search_provider = ev.value
					invalidate_web()
				else
					mare.log("warn", "mare.o." .. ev.name .. ": must be a non-empty string or nil")
				end
			elseif ev.name == "web_fetch_provider" or ev.name == "fetch_provider" then
				if ev.value == nil or (type(ev.value) == "string" and ev.value ~= "") then
					cfg.fetch_provider = ev.value
					invalidate_web()
				else
					mare.log("warn", "mare.o." .. ev.name .. ": must be a non-empty string or nil")
				end
			end
		end)
		-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
		ctx:inject({ "commands" }, function(ctx)
			ctx.commands:register("web", {
				args = mare.mode == "tui" and "[on|off|status|mode|search|fetch <value>]"
					or "[mode|search|fetch <value>]",
				auto_execute = true,
				description = "Control the view-only browser listener or list/switch search and fetch backends",
				complete = function(prefix)
					local out = {}
					local subs = mare.mode == "tui" and { "on", "off", "status", "mode", "search", "fetch" }
						or { "mode", "search", "fetch" }
					for _, s in ipairs(subs) do
						if string.find(s, prefix, 1, true) == 1 then
							out[#out + 1] = { label = s, insert = s }
						end
					end
					return out
				end,
				run = function(args)
					local sub, val = (args or ""):match("^%s*(%S+)%s*(.-)%s*$")
					local function viewer_control(action, emit_notify)
						local T = mare.i18n.bind("core")
						local res = mare.ui.web(action)
						if res.error then
							local msg = T("Web viewer failed to start: {err}", { err = res.error })
							if emit_notify then
								mare.ui.notify(msg, "warning")
							end
							return false, msg
						end
						local msg
						if action == "off" then
							msg = res.message == "stopped" and T("Web viewer stopped.")
								or T("Web viewer is already off.")
						elseif action == "on" and res.message == "already running" then
							msg = T(
								"Web viewer is already listening on {url} (view-only; run `mare web url` for login link)",
								{ url = res.url or "" }
							)
						elseif not res.running then
							msg = T("Web viewer is off. Run `/web on` to start it.")
						elseif (res.viewers or 0) > 0 then
							msg = T(
								"Web viewer listening on {url} ({count} viewing, view-only; run `mare web url` for login link)",
								{ url = res.url or "", count = tostring(res.viewers) }
							)
						else
							msg = T(
								"Web viewer listening on {url} (view-only; run `mare web url` for login link)",
								{ url = res.url or "" }
							)
						end
						if res.running and res.ui_installed == false then
							msg = msg
								.. " "
								.. T("Web UI is not installed; restart with `--web` or install the web UI package.")
						end
						if emit_notify then
							mare.ui.notify(msg, "info")
						end
						return msg
					end
					if sub == "on" or sub == "off" or sub == "status" then
						local T = mare.i18n.bind("core")
						if val ~= "" then
							error(T("usage: /web {sub}", { sub = sub }), 0)
						end
						if mare.mode ~= "tui" then
							error(T("web viewer control is only available in the terminal UI"), 0)
						end
						return viewer_control(sub, true)
					elseif sub == "mode" then
						if not valid_mode(val) then
							error("usage: /web mode disabled|cached|indexed|live", 0)
						end
						cfg.web_search = val
						invalidate_web()
						return "web_search mode: " .. val
					elseif sub == "search" or sub == "fetch" then
						if val == "" then
							error("usage: /web " .. sub .. " <id|auto>", 0)
						end
						if val ~= "auto" then
							local known = {}
							for _, p in ipairs(web:list_providers(sub).data or {}) do
								if p.provider_id == val then
									known = nil
									break
								end
								known[#known + 1] = p.provider_id
							end
							if known ~= nil then
								local suffix = #known > 0 and (" (available: " .. table.concat(known, ", ") .. ")")
									or " (none registered)"
								error("unknown " .. sub .. " backend: " .. val .. suffix, 0)
							end
						end
						cfg[sub .. "_provider"] = val ~= "auto" and val or nil
						invalidate_web()
						local res = web:list_providers(sub)
						local id = selected_id(res)
						return sub .. " selection: " .. (id or ("unavailable (" .. tostring(res.reason) .. ")"))
					elseif sub and sub ~= "" then
						error(
							"usage: /web [on|off|status | mode <disabled|cached|indexed|live> | search <id|auto> | fetch <id|auto>]",
							0
						)
					end
					local lines = {}
					if mare.mode == "tui" and mare.ui and mare.ui.web then
						local msg, err_msg = viewer_control("status", false)
						if msg == false then
							lines[#lines + 1] = err_msg
						elseif msg then
							lines[#lines + 1] = msg
						end
					end
					lines[#lines + 1] = "mode: " .. cfg.web_search
					for _, kind in ipairs({ "search", "fetch" }) do
						local res = web:list_providers(kind)
						local id = selected_id(res)
						lines[#lines + 1] = kind .. " active: " .. (id or tostring(res.reason or "unavailable"))
						for _, p in ipairs(res.data) do
							lines[#lines + 1] = kind
								.. ": "
								.. p.provider_id
								.. (p.available and " (available)" or " (unavailable)")
						end
					end
					return table.concat(lines, "\n")
				end,
			})
		end)
	end,
}

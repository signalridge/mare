-- First run: whenever no
-- provider has a usable credential — whether or not init.lua exists — an interactive session
-- walks through picking a provider, logging in (subscription OAuth or a masked API key) and
-- choosing a default model, and says that a key can also come from an environment variable or
-- a command. The result goes to state.json (the model) and auth.json (credentials); init.lua is
-- only written by `mare init`. `/login` and `/model` do the same later.

return {
	name = "onboarding",
	-- `task` gives ctx:spawn. The guided login is offered on ui/ready, once per launch: a reload
	-- does not offer it again (/login does it later)
	inject = { "llm", "task" },
	config_schema = {
		enabled = {
			type = "boolean",
			default = true,
			desc = "Offer the guided first-run login when no credentials exist.",
		},
		plugins = { type = "boolean", default = true, desc = "Offer optional plugins on first open (TUI)." },
	},
	apply = function(ctx, cfg)
		local T = mare.i18n.bind("onboarding")
		--- A frontend that can show the guide: the TUI, or an RPC host with a UI (mare-web).
		local function interactive()
			return (mare.mode == "tui" or mare.mode == "rpc") and mare.ui.connected()
		end

		local function needed()
			if not cfg.enabled or not interactive() then
				return false
			end
			-- an init.lua is no reason to skip it: a user without any key would only see an error
			return not ctx.llm:has_credentials()
		end

		--- run() -> model ref | nil: the guided first-run flow (also callable from a command)
		local function run()
			local list = {}
			for _, p in ipairs(ctx.llm:providers()) do
				if p.login then
					list[#list + 1] = p
				end
			end
			if #list == 0 then
				return nil
			end
			---@type mare.SelectItem[]
			local items = {}
			for i, p in ipairs(list) do
				items[i] = { label = p.name, detail = p.login_label }
			end
			items[#items + 1] = { label = T("Use an environment variable or a command"), detail = T("no login stored") }
			local i = mare.ui.select({ title = T("Welcome to mare — pick a provider to log in"), items = items })
			if i == #items then
				local envs = {}
				for _, l in ipairs(ctx.llm:status_lines()) do
					if not l.logged_in and not l.warning and not l.unavailable then
						envs[#envs + 1] = "  " .. l.text
					end
				end
				local U = mare.ui
				local lines = {
					U.Line({ U.Span(T("Provide a key without logging in:")):hl("MareTitle") }),
					U.Line({
						U.Span(T("  • set the provider's variable (OPENAI_API_KEY, ANTHROPIC_API_KEY, …), or")),
					}),
					U.Line({
						U.Span(
							T(
								'  • in init.lua: mare.provider("openai", { api_key = { cmd = { "pass", "show", "openai" } } })'
							)
						),
					}),
					U.Line({ U.Span(T("Then restart mare. Status per provider:")):hl("MareMuted") }),
				}
				for _, e in ipairs(envs) do
					lines[#lines + 1] = U.Line({ U.Span(e):hl("MareMuted") })
				end
				U.print(U.Lines(lines))
				return nil
			end
			local p = i and list[i]
			if not p then
				return nil
			end
			local ok, err = pcall(ctx.llm.login, ctx.llm, p.name)
			if not ok then
				-- Esc at the key prompt is a skip, not a failure: /login does it later
				local cancelled = type(err) == "table"
					and (err.code == "cancelled" or (type(err.data) == "table" and err.data.cancelled == true))
				if not cancelled then
					mare.ui.notify(
						T("Login failed: {err} — try /login later", {
							err = require("mare_lib").error_message(err) or "",
						}),
						"error"
					)
				end
				return nil
			end
			-- Fetch live GET /models before opening the default-model picker so providers that
			-- expose a model list show current models; falls back to offline seeds on failure/timeout.
			pcall(ctx.llm.refresh_catalog, ctx.llm, { name = p.name, force = true, timeout_ms = 5000 })
			local models = {}
			for _, m in ipairs(ctx.llm:models()) do
				if m.provider == p.name then
					models[#models + 1] = m
				end
			end
			local ref
			if #models == 1 then
				ref = models[1].ref
			elseif #models > 1 then
				---@type mare.SelectItem[]
				local mi = {}
				for k, m in ipairs(models) do
					mi[k] = { label = m.id, detail = m.name }
				end
				local j = mare.ui.select({ title = T("Default model"), items = mi })
				ref = j and models[j].ref
			end
			if ref then
				ctx.llm:set_model(ref)
				mare.ui.notify(T("Ready: {ref} — /model and /login change it later", { ref = ref }), "success")
			end
			return ref
		end

		ctx:on("ui/ready", function()
			if not interactive() then
				return
			end
			ctx:spawn(function()
				if needed() then
					run()
				end
				-- The plugin chooser is TUI-only: its last step is a full reload.
				if mare.mode ~= "tui" then
					return
				end
				local args = mare.args or {}
				if cfg.plugins == false or args.continue or args.resume ~= nil then
					return
				end
				local plugins = ctx:get("plugins")
				if not plugins or not plugins.choose_plugins then
					return
				end
				-- The plugin chooser checks the saved answer before showing Discover.
				local result = plugins:choose_plugins()
				if result and #result.enabled > 0 then
					if result.synced then
						-- the last step, the same entry as a bare `/reload` (commands/reload.lua): the
						-- full reload loads the newly installed packages (a kernel reload does not
						-- rescan them) and restarts this plugin too; the state key is written already
						local ok, err = pcall(mare.reload)
						if not ok then
							mare.ui.notify(
								T("New plugins not loaded yet ({err}) — run /reload when ready", {
									err = require("mare_lib").error_message(err) or T("reload failed"),
								}),
								"warning"
							)
						end
					else
						mare.ui.notify(
							T(
								"Plugins selection saved — new plugins not loaded yet; run /plugins sync or /reload later"
							),
							"warning"
						)
					end
				end
			end)
		end)
	end,
}

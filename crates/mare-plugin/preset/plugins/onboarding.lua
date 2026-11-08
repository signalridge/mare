-- First run (SPEC §3.3.1, after Codex's first-run login and pi's /login): when there is no
-- init.lua and no provider is configured, an interactive session walks through picking a
-- provider, logging in (subscription OAuth or a masked API key) and choosing a default model.
-- The result goes to state.json (the model) and auth.json (credentials); init.lua is only
-- written by `mare init`. Shown once; `/login` and `/model` do the same later.

return {
	name = "onboarding",
	inject = { "llm" },
	config = { enabled = true },
	apply = function(ctx, cfg)
		local state_path = mare.paths.state .. "/state.json"
		local function load_state()
			return mare.json.decode(mare.fs.read(state_path) or "") or {}
		end
		local function mark_done()
			local cur = load_state()
			cur.onboarded = true
			pcall(mare.fs.write, state_path, mare.json.encode(cur, { pretty = true }))
		end
		local function needed()
			if not cfg.enabled or mare.mode ~= "tui" or not mare.ui.connected() then
				return false
			end
			if load_state().onboarded then
				return false
			end
			if mare.fs.exists(mare.paths.config .. "/init.lua") then
				return false
			end
			return ctx.llm:current() == nil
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
			local items = {}
			for i, p in ipairs(list) do
				items[i] = { label = p.name, detail = p.login_label }
			end
			local i = mare.ui.select({ title = "Welcome to mare — pick a provider to log in", items = items })
			local p = i and list[i]
			if not p then
				return nil
			end
			local ok, err = pcall(p.login)
			if not ok then
				mare.ui.notify("Login failed: " .. tostring(err) .. " — try /login later", "error")
				return nil
			end
			ctx:emit("llm/providers-changed")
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
				local mi = {}
				for k, m in ipairs(models) do
					mi[k] = { label = m.id, detail = m.name }
				end
				local j = mare.ui.select({ title = "Default model", items = mi })
				ref = j and models[j].ref
			end
			if ref then
				ctx.llm:set_model(ref)
				mare.ui.notify("Ready: " .. ref .. " — /model and /login change it later", "success")
			end
			return ref
		end

		ctx:on("ui/ready", function()
			if not needed() then
				return
			end
			ctx:spawn(function()
				-- shown once, whether or not the user finishes it
				mark_done()
				run()
			end)
		end)
	end,
}

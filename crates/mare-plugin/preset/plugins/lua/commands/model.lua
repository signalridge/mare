-- /model: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /model (SPEC §3.2.1). Runs in the commands plugin's env.
return function(ctx, args)
	local models = ctx:get("llm"):models()
	local filter = nil
	if args ~= "" then
		-- an exact ref or an alias switches directly; anything else opens the picker filtered
		for _, m in ipairs(models) do
			if m.ref == args or m.id == args then
				ctx:get("llm"):set_model(m.ref)
				ui.notify("Model: " .. m.ref)
				return
			end
		end
		local target = ctx:get("llm").alias_target and ctx:get("llm"):alias_target(args)
		if target and ctx:get("llm"):resolve(target) then
			local m = ctx:get("llm"):set_model(target)
			ui.notify(("Model: %s (alias %s)"):format(m.ref, args))
			return
		end
		filter = args
	end
	-- opening /model refreshes stale lists of the providers with credentials, in the
	-- background (SPEC §3.3.2); the picker shows what is known now
	if ctx:get("llm").refresh_catalog then
		ctx:spawn(function()
			ctx:get("llm"):refresh_catalog({ configured = true, on_open = true })
		end)
	end
	-- only providers with credentials are offered; the rest are one group marked
	-- "needs login" (SPEC §3.3.2)
	local usable = {}
	local function can_use(prov)
		if usable[prov] == nil then
			local p = ctx:get("llm"):provider(prov)
			usable[prov] = not p or p.no_key == true or not p.is_configured or p.is_configured() == true
		end
		return usable[prov]
	end
	-- decided before sorting: the check may yield (a comparator can't)
	for _, m in ipairs(models) do
		can_use(m.provider)
	end
	table.sort(models, function(a, b)
		local ua, ub = usable[a.provider], usable[b.provider]
		if ua ~= ub then
			return ua
		end
		if a.provider ~= b.provider then
			return a.provider < b.provider
		end
		return a.id < b.id
	end)
	local cur = ctx:get("llm"):current()
	local items, sel = {}, 1
	for i, m in ipairs(models) do
		local parts = { m.name or m.id }
		if m.context_window then
			parts[#parts + 1] = ("%dk context"):format(m.context_window // 1000)
		end
		if m.reasoning and m.efforts then
			parts[#parts + 1] = table.concat(m.efforts, "/")
		end
		local is_cur = cur and m.ref == cur.ref
		-- preview pane (multi-pane overlay, SPEC §6.3.1)
		local function meta(k, v)
			return ui.Line({ ui.Span(("%-10s"):format(k)):hl("MareDim"), ui.Span(tostring(v)) })
		end
		local pv = {
			ui.Line({ ui.Span(m.name or m.id):hl("MareTitle") }),
			ui.Gap(1),
			meta("provider", m.provider or "?"),
			meta("id", m.id or "?"),
		}
		if m.context_window then
			pv[#pv + 1] = meta("context", ("%dk tokens"):format(m.context_window // 1000))
		end
		if m.max_output then
			pv[#pv + 1] = meta("output", ("%dk tokens"):format(m.max_output // 1000))
		end
		pv[#pv + 1] = meta("reasoning", m.reasoning and table.concat(m.efforts or { "yes" }, "/") or "no")
		if m.input then
			pv[#pv + 1] = meta("input", type(m.input) == "table" and table.concat(m.input, ", ") or m.input)
		end
		-- the current model's effective parameters: value ← source layer, the exact wire fields
		-- and the options (* increases cost) — llm:explain_params
		if is_cur and ctx:get("llm").explain_lines then
			local ok, lines = pcall(ctx:get("llm").explain_lines, ctx:get("llm"), m)
			if ok and #lines > 0 then
				pv[#pv + 1] = ui.Gap(1)
				pv[#pv + 1] = ui.Line({ ui.Span("parameters"):hl("MareDim") })
				for _, l in ipairs(lines) do
					pv[#pv + 1] = ui.Line({ ui.Span(l):hl("MareMuted") })
				end
			end
		end
		if not can_use(m.provider) then
			local p = ctx:get("llm"):provider(m.provider)
			parts = { p and p.login and ("needs login — /login " .. m.provider) or "not configured" }
		end
		items[i] = {
			label = (is_cur and "✓ " or "  ") .. m.ref,
			detail = table.concat(parts, " · "),
			preview = ui.Lines(pv),
		}
		if is_cur then
			sel = i
		end
	end
	local i, _, key = ui.select({
		title = "Select model (current: " .. (cur and cur.ref or "none") .. ")",
		items = items,
		selected = sel,
		filter = filter,
		-- Tab: this model's parameters (reasoning effort), then switch to it (SPEC §6.8);
		-- Ctrl+S: switch for this session only (state.json's default stays)
		keys = { { key = "tab", label = "parameters" }, { key = "ctrl+s", label = "this session only" } },
	})
	local E = require("commands.effort")
	if i and key == "tab" then
		local m = models[i]
		local levels = E.levels(m, ctx:get("llm"))
		if not levels then
			ui.notify(m.ref .. " has no parameters to adjust (no reasoning effort)", "info")
			return
		end
		-- the level this model would run at: the one remembered for it, else the current one
		local now = ctx:get("llm"):clamp_effort(m)
		local opts, at = {}, 1
		for k, e in ipairs(levels) do
			opts[k] = { label = e, detail = e == now and "current" or nil }
			if e == now then
				at = k
			end
		end
		local j, _, k2 = ui.select({
			title = "Reasoning effort · " .. m.ref,
			items = opts,
			selected = at,
			keys = { { key = "ctrl+s", label = "this session only" } },
		})
		if not j then
			return
		end
		local session = k2 == "ctrl+s"
		if not (m.ref == (cur and cur.ref)) then
			ctx:get("llm"):set_model(m.ref, { save = not session })
		end
		E.set(ctx, levels[j], { session = session, quiet = true })
		ui.notify(("Model: %s · effort %s%s"):format(m.ref, levels[j], session and " (this session)" or ""))
		return
	end
	if i then
		local m = models[i]
		local mp = ctx:get("llm"):provider(m.provider)
		if not can_use(m.provider) and mp and mp.login then
			-- picking a model of a provider without credentials logs in first
			local ok, err = pcall(ctx:get("llm").login, ctx:get("llm"), m.provider)
			if not ok then
				ui.notify(("%s needs login: %s"):format(m.provider, tostring(err)), "error")
				return
			end
		end
		local session = key == "ctrl+s"
		ctx:get("llm"):set_model(m.ref, { save = not session })
		if session then
			ui.notify(("Model: %s (this session only)"):format(m.ref))
		end
	end
end

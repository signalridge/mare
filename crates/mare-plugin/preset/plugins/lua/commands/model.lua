-- /model: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /model. Runs in the commands plugin's env.
local T = mare.i18n.bind("commands")
return function(ctx, args)
	local fmt = require("commands.fmt")
	local llm = ctx:get("llm")
	local connected = ui.connected and ui.connected()
	local headless_client = (mare.mode == "rpc" or mare.mode == "acp") and not connected
	local T = fmt.translator(connected)
	local filter = nil
	if args ~= "" then
		-- Resolve through the single shared llm setter: exact ref, alias, or unambiguous bare id
		-- switches directly; ambiguous bare ids, explicit `provider/id` typos, and refusals fail
		-- immediately; other partial strings open the picker pre-filtered.
		local target = llm.alias_target and llm:alias_target(args)
		local ok, res = pcall(llm.set_model, llm, args)
		if ok and res then
			local msg = (target and target ~= args)
					and T("Model: {model} (alias {alias})", { model = res.ref, alias = args })
				or T("Model: {model}", { model = res.ref })
			ui.notify(msg)
			return msg
		end
		local err = type(res) == "table" and res.message or tostring(res)
		if
			headless_client
			or err:find("ambiguous model", 1, true)
			or args:find("/", 1, true)
			or not err:find("unknown model", 1, true)
		then
			local translated = connected and mare.i18n and mare.i18n.locale and mare.i18n.locale() ~= "en"
			local shown = (not headless_client and translated) and T("Model selection failed: {err}", { err = err })
				or err
			ui.notify(shown, "error")
			return false, err
		end
		filter = args
	end
	-- opening /model refreshes stale lists of the providers with credentials, in the
	-- background; the picker shows what is known now and updates in place on refresh
	if llm.refresh_catalog then
		ctx:spawn(function()
			llm:refresh_catalog({ configured = true, on_open = true })
		end)
	end
	-- only providers with credentials are offered; the rest are one group marked
	-- "needs login"
	---@return mare.Model[], fun(prov: string): boolean
	local function sorted_models()
		local list = llm:models()
		local usable = {}
		local function can_use(prov)
			if usable[prov] == nil then
				local p = llm:provider(prov)
				usable[prov] = not p or p.no_key == true or not p.is_configured or p.is_configured() == true
			end
			return usable[prov]
		end
		-- decided before sorting: the check may yield (a comparator can't)
		for _, m in ipairs(list) do
			can_use(m.provider)
		end
		table.sort(list, function(a, b)
			local ua, ub = usable[a.provider], usable[b.provider]
			if ua ~= ub then
				return ua
			end
			if a.provider ~= b.provider then
				return a.provider < b.provider
			end
			return a.id < b.id
		end)
		return list, can_use
	end
	if headless_client then
		local cur = llm:current()
		local list, can_use = sorted_models()
		local out = { "Current model: " .. (cur and cur.ref or "none") }
		local shown = {}
		for _, m in ipairs(list) do
			if can_use(m.provider) then
				local mark = (cur and m.ref == cur.ref) and "* " or "  "
				shown[#shown + 1] = mark .. m.ref
			end
		end
		if #shown > 0 then
			out[#out + 1] = "Available models:"
			for _, line in ipairs(shown) do
				out[#out + 1] = line
			end
		end
		return table.concat(out, "\n")
	end
	---@return mare.Model[], mare.SelectItem[], integer, fun(prov: string): boolean
	local function build_picker_items(cur)
		local list, can_use = sorted_models()
		---@type mare.SelectItem[]
		local items = {}
		local sel = 1
		for i, m in ipairs(list) do
			local parts = { m.name or m.id }
			if m.context_window then
				parts[#parts + 1] = T("{n}k context", { n = m.context_window // 1000 })
			end
			if m.reasoning and m.efforts then
				parts[#parts + 1] = table.concat(m.efforts, "/")
			end
			local is_cur = cur and m.ref == cur.ref
			-- preview pane
			local function meta(k, v)
				return ui.Line({ ui.Span(fmt.pad_col(k, 10, 1)):hl("MareDim"), ui.Span(tostring(v)) })
			end
			local pv = {
				ui.Line({ ui.Span(m.name or m.id):hl("MareTitle") }),
				ui.Gap(1),
				meta(T("provider"), m.provider or "?"),
				meta(T("id"), m.id or "?"),
			}
			if m.context_window then
				pv[#pv + 1] = meta(T("context"), T("{n}k tokens", { n = m.context_window // 1000 }))
			end
			if m.max_output then
				pv[#pv + 1] = meta(T("output"), T("{n}k tokens", { n = m.max_output // 1000 }))
			end
			pv[#pv + 1] = meta(T("reasoning"), m.reasoning and table.concat(m.efforts or { T("yes") }, "/") or T("no"))
			if m.input then
				pv[#pv + 1] = meta(T("input"), type(m.input) == "table" and table.concat(m.input, ", ") or m.input)
			end
			-- the current model's effective parameters: value ← source layer, the exact wire fields
			-- and the options (* increases cost) — llm:explain_params
			if is_cur and llm.explain_lines then
				---@cast m mare.Model
				local ok, lines = pcall(llm.explain_lines, llm, m)
				if ok and #lines > 0 then
					pv[#pv + 1] = ui.Gap(1)
					pv[#pv + 1] = ui.Line({ ui.Span(T("parameters")):hl("MareDim") })
					for _, l in ipairs(lines) do
						pv[#pv + 1] = ui.Line({ ui.Span(l):hl("MareMuted") })
					end
				end
			end
			if not can_use(m.provider) then
				local p = llm:provider(m.provider)
				parts = {
					p and p.login and T("needs login — /login {provider}", { provider = m.provider })
						or T("not configured"),
				}
			end
			items[i] = {
				item_id = m.ref,
				label = (is_cur and "✓ " or "  ") .. m.ref,
				detail = table.concat(parts, " · "),
				preview = ui.Lines(pv),
			}
			if is_cur then
				sel = i
			end
		end
		return list, items, sel, can_use
	end
	local E = require("commands.effort")
	local selected_ref, preserve_sel = nil, false
	while true do
		local cur = llm:current()
		local models, items, sel, can_use = build_picker_items(cur)
		if selected_ref then
			for idx, entry in ipairs(models) do
				if entry.ref == selected_ref then
					sel = idx
					break
				end
			end
		end
		local list_updated = false
		local function items_differ(a, b)
			if #a ~= #b then
				return true
			end
			for idx = 1, #a do
				if
					a[idx].item_id ~= b[idx].item_id
					or a[idx].label ~= b[idx].label
					or a[idx].detail ~= b[idx].detail
				then
					return true
				end
			end
			return false
		end
		local i, key, ret_filter, chosen_id
		do
			local unsub
			local _guard <close> = require("mare_lib").guard(function()
				if unsub then
					pcall(unsub)
					unsub = nil
				end
			end)
			local reopen_preserve = preserve_sel
			preserve_sel = false
			i, _, key, ret_filter, chosen_id = ui.select({
				title = T("Select model (current: {model})", { model = cur and cur.ref or T("none") }),
				items = items,
				selected = sel,
				filter = filter,
				preserve_selection = reopen_preserve or nil,
				-- Tab: this model's parameters (reasoning effort), then switch to it;
				-- Ctrl+S: switch for this session only (state.json's default stays)
				keys = {
					{ key = "tab", label = T("parameters") },
					{ key = "ctrl+s", label = T("this session only") },
				},
				on_open = function(sel_handle)
					local sync_gen = 0
					local function sync_picker()
						sync_gen = sync_gen + 1
						local gen = sync_gen
						if not sel_handle:is_open() then
							return
						end
						local next_models, next_items, _, next_can_use = build_picker_items(cur)
						if gen ~= sync_gen or not sel_handle:is_open() then
							return
						end
						if items_differ(items, next_items) and sel_handle:update(next_items) then
							models, items, can_use = next_models, next_items, next_can_use
							list_updated = true
						end
					end
					unsub = ctx:on("llm/providers-changed", sync_picker)
					-- Reconcile once right after subscribing so a background refresh that completed
					-- between the initial snapshot and `on_open` is never missed.
					sync_picker()
				end,
			})
		end
		if not i then
			return
		end
		filter = (type(ret_filter) == "string" and ret_filter ~= "") and ret_filter or nil
		---@return mare.Model|nil
		local function resolve_selected()
			if type(chosen_id) == "string" and chosen_id ~= "" then
				for _, entry in ipairs(models) do
					if entry.ref == chosen_id then
						return entry
					end
				end
				ui.notify(T("Model {model} is no longer available", { model = chosen_id }), "warning")
				return nil
			end
			if list_updated then
				ui.notify(T("Model list updated while selecting — please choose again"), "warning")
				return nil
			end
			return models[i]
		end
		local m = resolve_selected()
		if not m then
			return
		end
		---@cast m mare.Model
		selected_ref = m.ref
		if key == "tab" then
			local levels = E.levels(m, ctx:get("llm"))
			if not levels then
				ui.notify(T("{model} has no parameters to adjust (no reasoning effort)", { model = m.ref }), "info")
				return
			end
			-- the level this model would run at: the one remembered for it, else the current one
			local now = ctx:get("llm"):clamp_effort(m)
			---@type mare.SelectItem[]
			local opts = {}
			local at = 1
			for k, e in ipairs(levels) do
				opts[k] = { label = e, detail = e == now and T("current") or nil }
				if e == now then
					at = k
				end
			end
			local j, reason, k2 = ui.select({
				title = T("Reasoning effort · {model}", { model = m.ref }),
				items = opts,
				selected = at,
				allow_search = false,
				keys = { { key = "ctrl+s", label = T("this session only") } },
			})
			if j then
				local session = k2 == "ctrl+s"
				if not (m.ref == (cur and cur.ref)) then
					ctx:get("llm"):set_model(m.ref, { save = not session })
				end
				E.set(ctx, levels[j], { session = session, quiet = true })
				ui.notify(T("Model: {model} · effort {effort}{scope}", {
					model = m.ref,
					effort = levels[j],
					scope = session and T(" (this session)") or "",
				}))
				return
			elseif reason == "interrupted" or reason == "unavailable" then
				return
			end
			preserve_sel = true
		else
			local mp = ctx:get("llm"):provider(m.provider)
			if not can_use(m.provider) and mp and mp.login then
				-- picking a model of a provider without credentials logs in first
				local ok, err = pcall(ctx:get("llm").login, ctx:get("llm"), m.provider)
				if not ok then
					ui.notify(
						T("{provider} needs login: {err}", { provider = m.provider, err = tostring(err) }),
						"error"
					)
					return
				end
			end
			local session = key == "ctrl+s"
			ctx:get("llm"):set_model(m.ref, { save = not session })
			if session then
				ui.notify(T("Model: {model} (this session only)", { model = m.ref }))
			end
			return
		end
	end
end

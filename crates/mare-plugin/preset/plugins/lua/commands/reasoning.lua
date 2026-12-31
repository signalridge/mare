-- /effort [level]: implementation of the command registered by
-- plugins/commands.lua; loaded on first use. Runs in the commands plugin's env.
-- The picker lists only the levels the current model supports; `/effort <level>` adjusts an
-- unsupported level to the nearest one and says so (commands.effort).
local T = mare.i18n.bind("commands")
return function(ctx, args)
	local connected = ui.connected and ui.connected()
	local T = require("commands.fmt").translator(connected)
	local E = require("commands.effort")
	if not ctx:get("llm") then
		ui.notify(T("No model service"), "warning")
		return false, T("No model service")
	end
	local session = false
	local parts = {}
	for tok in string.gmatch(args or "", "%S+") do
		if tok == "--session" then
			session = true
		else
			parts[#parts + 1] = tok
		end
	end
	local a = table.concat(parts, " ")
	if a ~= "" then
		local used, err, msg = E.set(ctx, a, { session = session })
		if err then
			ui.notify(err, "warning")
			return false, err
		end
		return msg or T("Effort: {effort}", { effort = tostring(used) })
	end
	local m = ctx:get("llm"):current()
	local levels = E.levels(m, ctx:get("llm"))
	if not levels then
		local others = {}
		for _, d in ipairs(m and ctx:get("llm").param_list and ctx:get("llm"):param_list(m) or {}) do
			others[#others + 1] = d.id
		end
		if #others > 0 then
			local msg = T("{model} has no effort parameter; its parameters: {params}", {
				model = m.ref,
				params = table.concat(others, ", "),
			})
			ui.notify(msg, "info")
			return msg
		end
		local msg = T("{model}: no reasoning effort to set", { model = m and m.ref or T("No model selected") })
		ui.notify(msg, "info")
		return msg
	end
	local cur = ctx:get("llm"):effort()
	if (mare.mode == "rpc" or mare.mode == "acp") and not connected then
		return ("Effort: %s (%s)\nAvailable: %s"):format(cur or "default", m.ref, table.concat(levels, ", "))
	end
	---@type mare.SelectItem[]
	local items = {}
	local sel = 1
	for i, e in ipairs(levels) do
		items[i] = { label = e, detail = e == cur and T("current") or nil }
		if e == cur then
			sel = i
		end
	end
	local i, _, key = ui.select({
		title = T("Reasoning effort · {model}", { model = m.ref }),
		items = items,
		selected = sel,
		keys = { { key = "ctrl+s", label = T("this session only") } },
	})
	if i then
		E.set(ctx, levels[i], { session = session or key == "ctrl+s" })
	end
end

-- /effort [level]: implementation of the command registered by
-- plugins/commands.lua; loaded on first use. Runs in the commands plugin's env.
-- The picker lists only the levels the current model supports; `/effort <level>` adjusts an
-- unsupported level to the nearest one and says so (commands.effort).
return function(ctx, args)
	local E = require("commands.effort")
	if not ctx:get("llm") then
		ui.notify("No model service", "warning")
		return false, "No model service"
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
		return msg or ("Effort: " .. tostring(used))
	end
	local m = ctx:get("llm"):current()
	local levels = E.levels(m, ctx:get("llm"))
	if not levels then
		local others = {}
		for _, d in ipairs(m and ctx:get("llm").param_list and ctx:get("llm"):param_list(m) or {}) do
			others[#others + 1] = d.id
		end
		if #others > 0 then
			local msg = ("%s has no effort parameter; its parameters: %s"):format(m.ref, table.concat(others, ", "))
			ui.notify(msg, "info")
			return msg
		end
		local msg = (m and m.ref or "No model selected") .. ": no reasoning effort to set"
		ui.notify(msg, "info")
		return msg
	end
	local cur = ctx:get("llm"):effort()
	if (mare.mode == "rpc" or mare.mode == "acp") and not (ui.connected and ui.connected()) then
		return ("Effort: %s (%s)\nAvailable: %s"):format(cur or "default", m.ref, table.concat(levels, ", "))
	end
	---@type mare.SelectItem[]
	local items = {}
	local sel = 1
	for i, e in ipairs(levels) do
		items[i] = { label = e, detail = e == cur and "current" or nil }
		if e == cur then
			sel = i
		end
	end
	local i, _, key = ui.select({
		title = "Reasoning effort · " .. m.ref,
		items = items,
		selected = sel,
		keys = { { key = "ctrl+s", label = "this session only" } },
	})
	if i then
		E.set(ctx, levels[i], { session = session or key == "ctrl+s" })
	end
end

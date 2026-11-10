-- /thinking [level] (alias /effort): implementation of the command registered by
-- plugins/commands.lua; loaded on first use (SPEC §3.2.1). Runs in the commands plugin's env.
-- The picker lists only the levels the current model supports; `/thinking <level>` adjusts an
-- unsupported level to the nearest one and says so (commands.effort).
return function(ctx, args)
	local E = require("commands.effort")
	if not ctx.llm then
		ui.notify("No model service", "warning")
		return
	end
	local session = false
	local a = args
	if a == "--session" or string.find(a, "^%-%-session%s") then
		session = true
		a = string.match(a, "^%-%-session%s*(.*)$")
	end
	if a ~= "" then
		local _, err = E.set(ctx, a, { session = session })
		if err then
			ui.notify(err, "warning")
		end
		return
	end
	local m = ctx.llm:current()
	local levels = E.levels(m)
	if not levels then
		ui.notify((m and m.ref or "No model selected") .. ": no reasoning effort to set", "info")
		return
	end
	local cur = ctx.llm:effort()
	local items, sel = {}, 1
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

-- /logout: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /logout. Runs in the commands plugin's env.
local T = mare.i18n.bind("commands")
return function(ctx, args)
	local name = args ~= "" and args or nil
	if not name then
		local list = ctx:get("llm"):logged_in()
		if #list == 0 then
			ui.notify(T("Not logged in to any provider (nothing stored in auth.json)"), "info")
			return
		end
		---@type mare.SelectItem[]
		local items = {}
		for i, n in ipairs(list) do
			local p = ctx:get("llm"):provider(n)
			items[i] = { label = n, detail = p and p.label or nil }
		end
		local i = ui.select({ title = T("Log out of"), items = items })
		name = i and list[i]
		if not name then
			return
		end
	end
	ctx:spawn(function()
		local ok, res = pcall(ctx:get("llm").logout, ctx:get("llm"), name)
		if not ok then
			ui.notify(T("Logout failed: {err}", { err = tostring(res) }), "error")
			return
		end
		for _, w in ipairs(res.warnings) do
			ui.notify(w, "warning")
		end
		if #res.removed == 0 then
			ui.notify(T("{provider}: nothing stored to remove", { provider = name }), "info")
		else
			ui.notify(
				T("Logged out of {provider} ({removed})", {
					provider = name,
					removed = table.concat(res.removed, ", "),
				}),
				"success"
			)
		end
		if #res.kept > 0 then
			ui.notify(
				T("{provider} is still configured by {sources} — remove it there", {
					provider = name,
					sources = table.concat(res.kept, ", "),
				}),
				"warning"
			)
		end
	end)
end

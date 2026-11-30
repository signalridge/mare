-- live preview/cancel/commit, backed by the public theme service.
return function(ctx, args)
	local theme = ctx:get("theme")
	if not theme then
		local msg = "Theme service unavailable"
		ui.notify(msg, "warning")
		return msg
	end
	if args ~= "" then
		local ok, err = pcall(theme.select, theme, args, { save = true })
		local msg = ok and ("Theme: " .. args) or tostring(err)
		ui.notify(msg, ok and "info" or "warning")
		return msg
	end
	local before = theme:get()
	local names, items = { "auto" }, { { label = "auto", detail = "follow the terminal background" } }
	local selected = before.preference == "auto" and 1 or nil
	for _, d in ipairs(theme:list().data) do
		names[#names + 1] = d.name
		items[#items + 1] = { label = d.label, detail = d.name .. " · " .. d.origin }
		if d.name == before.preference then
			selected = #names
		end
	end
	if (mare.mode == "rpc" or mare.mode == "acp") and not (ui.connected and ui.connected()) then
		local active = before.active and (" (active: " .. tostring(before.active) .. ")") or ""
		return ("Theme: %s%s\nAvailable: %s"):format(
			tostring(before.preference or "auto"),
			active,
			table.concat(names, ", ")
		)
	end
	local ok, i = pcall(ui.select, {
		title = "Theme",
		items = items,
		selected = selected or 1,
		on_highlight = function(idx)
			local snapshot = theme:preview(names[idx])
			return snapshot.component
		end,
	})
	theme:cancel_preview()
	if not ok then
		local msg = "Theme preview failed: " .. tostring(i)
		ui.notify(msg, "warning")
		return msg
	end
	if i then
		local saved, err = pcall(theme.select, theme, names[i], { save = true })
		local msg = saved and ("Theme: " .. names[i]) or tostring(err)
		ui.notify(msg, saved and "info" or "warning")
		return msg
	end
end

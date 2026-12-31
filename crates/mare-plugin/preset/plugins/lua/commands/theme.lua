-- live preview/cancel/commit, backed by the public theme service.
local T = mare.i18n.bind("commands")
return function(ctx, args)
	local connected = ui.connected and ui.connected()
	local T = require("commands.fmt").translator(connected)
	local theme = ctx:get("theme")
	if not theme then
		local msg = T("Theme service unavailable")
		ui.notify(msg, "warning")
		return false, msg
	end
	if args ~= "" then
		local ok, err = pcall(theme.select, theme, args, { save = true })
		if not ok then
			local msg = type(err) == "table" and err.message or tostring(err)
			ui.notify(msg, "warning")
			return false, msg
		end
		local msg = T("Theme: {theme}", { theme = args })
		ui.notify(msg, "info")
		return msg
	end
	local before = theme:get()
	local names = { "auto" }
	---@type mare.SelectItem[]
	local items = { { label = "auto", detail = T("follow the terminal background") } }
	local selected = before.preference == "auto" and 1 or nil
	local function origin_label(origin)
		if origin == "builtin" then
			return T("builtin")
		elseif origin == "plugin" then
			return T("plugin")
		elseif origin == "user" then
			return T("user")
		elseif origin == "project" then
			return T("project")
		elseif origin == "config" then
			return T("config")
		end
		return origin
	end
	for _, d in ipairs(theme:list().data) do
		names[#names + 1] = d.name
		items[#items + 1] = { label = d.label, detail = d.name .. " · " .. origin_label(d.origin) }
		if d.name == before.preference then
			selected = #names
		end
	end
	if (mare.mode == "rpc" or mare.mode == "acp") and not connected then
		local active = before.active and (" (active: " .. tostring(before.active) .. ")") or ""
		return ("Theme: %s%s\nAvailable: %s"):format(
			tostring(before.preference or "auto"),
			active,
			table.concat(names, ", ")
		)
	end
	local ok, i = pcall(ui.select, {
		title = T("Theme"),
		items = items,
		selected = selected or 1,
		on_highlight = function(idx)
			local snapshot = theme:preview(names[idx])
			return snapshot.component
		end,
	})
	theme:cancel_preview()
	if not ok then
		local msg = T("Theme preview failed: {err}", { err = tostring(i) })
		ui.notify(msg, "warning")
		return false, msg
	end
	if i then
		local saved, err = pcall(theme.select, theme, names[i], { save = true })
		if not saved then
			local msg = type(err) == "table" and err.message or tostring(err)
			ui.notify(msg, "warning")
			return false, msg
		end
		local msg = T("Theme: {theme}", { theme = names[i] })
		ui.notify(msg, "info")
		return msg
	end
end

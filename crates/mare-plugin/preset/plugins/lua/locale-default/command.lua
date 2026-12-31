-- locale-default.command: /language, a picker with live preview over the `locale` service.
local T = mare.i18n.bind("locale-default")

--- `preview` and `system` come from locale-default.service.
return function(ctx, preview, system, args)
	local function save(locale, code)
		local ok, res = pcall(locale.select, locale, code, { save = true })
		if not ok then
			local msg = type(res) == "table" and res.message or tostring(res)
			ui.notify(msg, "warning")
			return false, msg
		end
		local name = code
		for _, language in ipairs(locale:list().data) do
			if code ~= "auto" and language.code == res.locale then
				name = language.label
			end
		end
		local msg = T("Language: {language}", { language = name })
		ui.notify(msg, "info")
		return msg
	end

	local locale = ctx:get("locale")
	if args ~= "" then
		return save(locale, args)
	end
	local before = locale:get()
	local codes = { "auto" }
	---@type mare.SelectItem[]
	local items = { { label = "auto", detail = T("system: {language}", { language = system().label }) } }
	local selected = 1
	local function origin_label(origin)
		if origin == "builtin" then
			return T("builtin")
		elseif origin == "config" then
			return T("config")
		end
		return origin
	end
	for _, language in ipairs(locale:list().data) do
		codes[#codes + 1] = language.code
		items[#items + 1] =
			{ label = language.label, detail = language.code .. " · " .. origin_label(language.origin) }
		if before.source == "option" and language.code == before.locale then
			selected = #codes
		end
	end
	if (mare.mode == "rpc" or mare.mode == "acp") and not (ui.connected and ui.connected()) then
		return T("Language: {preference} (active: {active})\nAvailable: {codes}", {
			preference = before.preference,
			active = before.locale,
			codes = table.concat(codes, ", "),
		})
	end
	local ok, i = pcall(ui.select, {
		title = T("Language"),
		items = items,
		selected = selected,
		on_highlight = function(index)
			preview(codes[index])
		end,
	})
	preview(nil)
	if not ok then
		error(i, 0)
	end
	if i then
		return save(locale, codes[i])
	end
end

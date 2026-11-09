-- /config: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /config (SPEC §3.2.1). Runs in the commands plugin's env.
return function(ctx, args)
	local C = mare.config or {}
	local sources = mare.config_sources()
	local function show(v)
		if v == nil then
			return "nil"
		end
		if type(v) == "table" then
			return mare.text.trunc_width(mare.json.encode(v), 48)
		end
		return tostring(v)
	end
	local function src(key)
		local s = sources[key]
		if not s then
			return "default"
		end
		return s.where and (s.layer .. "  " .. s.where) or s.layer
	end
	local lines = {
		ui.Line({ ui.Span(("%-24s %-30s %s"):format("option", "value", "source")):hl("MareDim") }),
	}
	local names = {}
	for k in pairs(mare.options or {}) do
		names[#names + 1] = k
	end
	table.sort(names)
	local filter = args ~= "" and args or nil
	for _, k in ipairs(names) do
		if not filter or string.find(k, filter, 1, true) then
			local v = C[k]
			if v == nil then
				v = mare.options[k].default
			end
			lines[#lines + 1] = ui.Line({
				ui.Span(("%-24s "):format(k)):hl("MareAccent"),
				ui.Span(("%-30s "):format(show(v))),
				ui.Span(src(k)):hl("MareMuted"),
			})
		end
	end
	-- plugin opts set by the user (plugins.<name>.<key>)
	local pkeys = {}
	for k in pairs(sources) do
		if string.find(k, "^plugins%.") then
			pkeys[#pkeys + 1] = k
		end
	end
	table.sort(pkeys)
	if #pkeys > 0 then
		lines[#lines + 1] = ui.Gap()
		lines[#lines + 1] = ui.Line({ ui.Span("plugin opts"):hl("MareDim") })
		for _, k in ipairs(pkeys) do
			if not filter or string.find(k, filter, 1, true) then
				local _, name, opt = string.match(k, "^(plugins)%.([^%.]+)%.(.+)$")
				local v = C.plugins and C.plugins[name] and C.plugins[name][opt]
				lines[#lines + 1] = ui.Line({
					ui.Span(("%-24s "):format(k)):hl("MareAccent"),
					ui.Span(("%-30s "):format(show(v))),
					ui.Span(src(k)):hl("MareMuted"),
				})
			end
		end
	end
	local warns = mare.config_warnings()
	if #warns > 0 then
		lines[#lines + 1] = ui.Gap()
		for _, w in ipairs(warns) do
			lines[#lines + 1] = ui.Line({ ui.Span("! " .. w):hl("MareWarning") })
		end
	end
	lines[#lines + 1] = ui.Gap()
	lines[#lines + 1] = ui.Line({
		ui.Span("layers: default < state.json < user init.lua < project < env MARE_* < cli"):hl("MareHint"),
	})
	if filter or not (ui.connected and ui.connected()) then
		ui.overlay("Configuration", ui.Lines(lines))
		return
	end
	-- multi-pane overlay (SPEC §6.3.1): Options │ Plugin opts │ Warnings, preview on the
	-- right; Enter edits a string / number / boolean option for this session
	local function preview(k, v, def, extra)
		local meta = function(key, val)
			return ui.Paragraph(ui.Line({ ui.Span(("%-8s"):format(key)):hl("MareDim"), ui.Span(val) }))
		end
		local pv = {
			ui.Line({ ui.Span(k):hl("MareTitle") }),
			ui.Gap(1),
			meta("value", type(v) == "table" and mare.json.encode(v) or tostring(v)),
			meta("source", src(k)),
		}
		if def and def.default ~= nil then
			pv[#pv + 1] = meta("default", tostring(def.default))
		end
		if def and def.type then
			pv[#pv + 1] = meta("type", def.type)
		end
		if def and def.desc then
			pv[#pv + 1] = ui.Gap(1)
			pv[#pv + 1] = ui.Paragraph(ui.Line({ ui.Span(def.desc):hl("MareMuted") }))
		end
		if extra then
			pv[#pv + 1] = ui.Gap(1)
			pv[#pv + 1] = ui.Line({ ui.Span(extra):hl("MareHint") })
		end
		return ui.Lines(pv)
	end
	local opt_items = {}
	for _, k in ipairs(names) do
		local v = C[k]
		local def = mare.options[k]
		if v == nil then
			v = def.default
		end
		local editable = def.type == "string" or def.type == "number" or def.type == "boolean"
		opt_items[#opt_items + 1] = {
			label = ("%-14s"):format(k),
			detail = show(v),
			preview = preview(k, v, def, editable and "Enter: change for this session" or nil),
		}
	end
	local plug_items = {}
	for _, k in ipairs(pkeys) do
		local _, name, opt = string.match(k, "^(plugins)%.([^%.]+)%.(.+)$")
		local v = C.plugins and C.plugins[name] and C.plugins[name][opt]
		plug_items[#plug_items + 1] = { label = k, detail = show(v), preview = preview(k, v) }
	end
	local warn_items = {}
	for _, w in ipairs(warns) do
		warn_items[#warn_items + 1] = { label = w }
	end
	local tabs = { { name = "Options", items = opt_items } }
	if #plug_items > 0 then
		tabs[#tabs + 1] = { name = "Plugin opts", items = plug_items }
	end
	if #warn_items > 0 then
		tabs[#tabs + 1] = { name = "Warnings (" .. #warn_items .. ")", items = warn_items }
	end
	local i, tab = ui.select({ title = "Configuration", tabs = tabs })
	if not i or tab ~= 1 then
		return
	end
	local k = names[i]
	local def = mare.options[k] or {}
	if def.type ~= "string" and def.type ~= "number" and def.type ~= "boolean" then
		return
	end
	local cur = C[k]
	if cur == nil then
		cur = def.default
	end
	local text = ui.input({ title = k .. " (now: " .. tostring(cur) .. ")", placeholder = def.desc or "" })
	if text == nil or text == "" then
		return
	end
	local val = text
	if def.type == "number" then
		val = tonumber(text)
	elseif def.type == "boolean" then
		val = text == "true" or text == "yes" or text == "1"
	end
	if val ~= nil then
		mare.o[k] = val
		ui.notify(("%s = %s"):format(k, tostring(val)), "info")
	end
end

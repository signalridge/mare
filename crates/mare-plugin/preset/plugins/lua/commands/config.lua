-- /config: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /config (SPEC §3.2.1). Runs in the commands plugin's env.
return function(ctx, args)
	local C = mare.config or {}
	local sources = mare.config_sources()
	-- Redact before encoding, truncating, filtering, or building a preview. Generic
	-- headers and query parameters can contain credentials under arbitrary names.
	local sensitive = mare.config_sensitive_paths()
	local function hidden_key(key)
		local k = tostring(key):lower():gsub("[^%w]", "")
		return k:find("apikey", 1, true)
			or (k:find("token", 1, true) and not k:find("tokens", 1, true))
			or k:find("secret", 1, true)
			or k:find("password", 1, true)
			or k:find("credential", 1, true)
			or k:find("privatekey", 1, true)
			or k == "authorization"
			or k == "cookie"
			or k == "headers"
			or k == "envhttpheaders"
			or k == "queryparams"
			or k == "queryparameters"
			or k == "env"
	end
	local function marked(path)
		for prefix in pairs(sensitive) do
			if path == prefix or path:sub(1, #prefix + 1) == prefix .. "." then
				return true
			end
		end
		return false
	end
	local function clean(path, v, force, seen)
		if force or marked(path) or hidden_key(path:match("[^.]+$") or path) then
			return "[REDACTED]"
		end
		if type(v) == "string" then
			-- URLs may carry credentials in arbitrary query keys or userinfo.
			if
				v:match("%a[%w+%.%-]*://")
				and (v:find("?", 1, true) or v:find("#", 1, true) or v:match("%a[%w+%.%-]*://[^/%s]*@"))
			then
				return "[REDACTED]"
			end
			return mare.text.redact(v)
		end
		if type(v) ~= "table" then
			return v
		end
		seen = seen or {}
		if seen[v] then
			return "[recursive]"
		end
		seen[v] = true
		local out = {}
		for key, value in pairs(v) do
			out[key] = clean(path .. "." .. tostring(key), value, hidden_key(key), seen)
		end
		seen[v] = nil
		return out
	end
	local function show(path, v, def, truncate)
		local ok, safe = pcall(clean, path, v, def and def.sensitive)
		if not ok then
			return "[REDACTED]"
		end
		if type(safe) == "table" then
			ok, safe = pcall(mare.json.encode, safe)
			if not ok then
				return "[unavailable]"
			end
		else
			safe = tostring(safe)
		end
		return truncate and mare.text.trunc_width(safe, 48) or safe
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
				ui.Span(("%-30s "):format(show(k, v, mare.options[k], true))),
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
					ui.Span(("%-30s "):format(show(k, v, nil, true))),
					ui.Span(src(k)):hl("MareMuted"),
				})
			end
		end
	end
	local warns = mare.config_warnings()
	if #warns > 0 then
		lines[#lines + 1] = ui.Gap()
		for _, w in ipairs(warns) do
			lines[#lines + 1] = ui.Line({ ui.Span("! " .. mare.text.redact(w)):hl("MareWarning") })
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
			meta("value", show(k, v, def, false)),
			meta("source", src(k)),
		}
		if def and def.default ~= nil then
			pv[#pv + 1] = meta("default", show(k, def.default, def, false))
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
		local editable = not (def.sensitive or marked(k) or hidden_key(k))
			and (def.type == "string" or def.type == "number" or def.type == "boolean")
		opt_items[#opt_items + 1] = {
			label = ("%-14s"):format(k),
			detail = show(k, v, def, true),
			preview = preview(k, v, def, editable and "Enter: change for this session" or nil),
		}
	end
	local plug_items = {}
	for _, k in ipairs(pkeys) do
		local _, name, opt = string.match(k, "^(plugins)%.([^%.]+)%.(.+)$")
		local v = C.plugins and C.plugins[name] and C.plugins[name][opt]
		plug_items[#plug_items + 1] = { label = k, detail = show(k, v, nil, true), preview = preview(k, v) }
	end
	local warn_items = {}
	for _, w in ipairs(warns) do
		warn_items[#warn_items + 1] = { label = mare.text.redact(w) }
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
	if
		def.sensitive
		or marked(k)
		or hidden_key(k)
		or (def.type ~= "string" and def.type ~= "number" and def.type ~= "boolean")
	then
		return
	end
	local cur = C[k]
	if cur == nil then
		cur = def.default
	end
	local text = ui.input({ title = k .. " (now: " .. show(k, cur, def, false) .. ")", placeholder = def.desc or "" })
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
		ui.notify(("%s = %s"):format(k, show(k, val, def, false)), "info")
	end
end

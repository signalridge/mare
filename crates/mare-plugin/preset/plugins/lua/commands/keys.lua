-- The key list shared by /hotkeys and /help: the keymap's bindings (mare.keymap.list, each with
-- its description), any unbound essential actions, and the input-line prefixes.
local T = mare.i18n.bind("commands")
local M = {}

M.PREFIXES = {
	{ "/", "command (/help lists them)" },
	{ "!", "on an empty line: shell mode (!! keeps the output out of the context)" },
	{ "@", "mention a file" },
}

local function prefixes_ui()
	return {
		{ "/", T("command (/help lists them)") },
		{ "!", T("on an empty line: shell mode (!! keeps the output out of the context)") },
		{ "@", T("mention a file") },
	}
end

local NAMES = {
	cr = "Enter",
	enter = "Enter",
	["return"] = "Enter",
	esc = "Esc",
	escape = "Esc",
	tab = "Tab",
	bs = "Backspace",
	backspace = "Backspace",
	del = "Delete",
	delete = "Delete",
	home = "Home",
	["end"] = "End",
	space = "Space",
	up = "↑",
	down = "↓",
	left = "←",
	right = "→",
	pageup = "PageUp",
	pagedown = "PageDown",
}
local MODS = { c = "Ctrl", ctrl = "Ctrl", m = "Alt", a = "Alt", alt = "Alt", s = "Shift", shift = "Shift" }

--- `<C-o>` / `ctrl+o` / `<M-CR>` / `alt+enter` → `Ctrl+O` / `Alt+Enter`
function M.pretty(key)
	local parts = {}
	local inner = string.match(key, "^<(.+)>$")
	if inner then
		local base = inner
		while true do
			local m, rest = string.match(base, "^([CMSAcmsa])%-(.+)$")
			if not m then
				break
			end
			parts[#parts + 1] = MODS[string.lower(m)]
			base = rest
		end
		parts[#parts + 1] = base
	else
		for p in string.gmatch(key, "[^+]+") do
			parts[#parts + 1] = p
		end
		if string.sub(key, -1) == "+" then
			parts[#parts + 1] = "+"
		end
		for i = 1, #parts - 1 do
			parts[i] = MODS[string.lower(parts[i])] or parts[i]
		end
	end
	local base = parts[#parts]
	parts[#parts] = NAMES[string.lower(base)] or (#base == 1 and string.upper(base) or base)
	return table.concat(parts, "+")
end

local ESSENTIAL = {
	{ "select", "select.accept" },
	{ "select", "select.back" },
	{ "confirm", "confirm.accept" },
	{ "confirm", "confirm.cancel" },
	{ "help", "help.accept" },
	{ "help", "help.cancel" },
}

--- essential accept/cancel modal actions that currently have no key bound
function M.unbound_essential()
	local out = {}
	for _, pair in ipairs(ESSENTIAL) do
		local keys = mare.keymap.hint(pair[2], pair[1])
		if #keys == 0 then
			out[#out + 1] = { context = pair[1], action = pair[2] }
		end
	end
	return out
end

--- groups: { {title, entries = { {key, desc} }} }
function M.groups()
	local function owner_ns(owner)
		if type(owner) == "string" and owner:sub(1, 7) == "plugin:" then
			return owner:sub(8)
		end
		return nil
	end
	local action_ns = {}
	local action_raw = {}
	local missing = {}
	for _, a in ipairs(mare.keymap.actions()) do
		local ns = a.core and "core" or owner_ns(a.owner)
		action_ns[a.name] = ns
		action_raw[a.name] = a.desc
		local desc = (ns and a.desc and mare.i18n.t(ns, a.desc)) or a.desc or ""
		if a.essential then
			for _, ctx_name in ipairs(a.contexts or { "editor" }) do
				if #mare.keymap.hint(a.name, ctx_name) == 0 then
					missing[#missing + 1] = { a.name, desc .. " (" .. ctx_name .. ")" }
				end
			end
		end
	end
	local function tr_binding_desc(k)
		local desc = k.desc or k.action
		if type(desc) ~= "string" then
			return desc
		end
		local ns
		if action_raw[k.action] ~= nil and desc == action_raw[k.action] then
			ns = action_ns[k.action]
		else
			ns = owner_ns(k.owner)
		end
		return ns and mare.i18n.t(ns, desc) or desc
	end
	local bound = { { "Ctrl+C", T("interrupt / clear input · twice to exit (reserved)") } }
	local hinted_editor = {}
	local function capability_suffix(when)
		local items = type(when) == "string" and { when } or (type(when) == "table" and when or {})
		for _, w in ipairs(items) do
			if w == "kitty_keyboard" then
				return T(" [needs kitty]")
			end
			if w == "!kitty_keyboard" then
				return T(" [no kitty]")
			end
		end
		return ""
	end
	local function is_hinted_in_editor(action, key)
		if type(action) ~= "string" or action:match("^fn:") then
			return true
		end
		local set_keys = hinted_editor[action]
		if not set_keys then
			set_keys = {}
			for _, hk in ipairs(mare.keymap.hint(action, "editor")) do
				set_keys[hk] = true
			end
			hinted_editor[action] = set_keys
		end
		return set_keys[key] == true
	end
	local function has_when(when, target)
		if type(when) == "string" then
			return when == target
		elseif type(when) == "table" then
			for _, w in ipairs(when) do
				if w == target then
					return true
				end
			end
		end
		return false
	end
	-- Predicate masks, declining actions and printable fallbacks are resolved by the core keymap;
	-- this module only formats the reachable bindings.
	local reachable = mare.keymap.reachable("editor")
	local not_history_keys = {}
	for _, k in ipairs(reachable) do
		if (k.context == "editor" or k.context == "global") and has_when(k.when, "!history_browsing") then
			not_history_keys[k.key] = true
		end
	end
	local history_entries = {}
	for _, ctx_name in ipairs({ "editor", "text", "global" }) do
		for _, k in ipairs(reachable) do
			if k.context == ctx_name then
				local ok_global = ctx_name ~= "global" or is_hinted_in_editor(k.action, k.key)
				if ok_global and ctx_name ~= "text" and k.action ~= "editor.submit" then
					local history_only = has_when(k.when, "history_browsing")
						or (not_history_keys[k.key] == true and not has_when(k.when, "!history_browsing"))
					if history_only then
						history_entries[#history_entries + 1] = {
							key = k.key,
							action = k.action,
							entry = {
								T("{key} (after ↑)", { key = M.pretty(k.key) }),
								tr_binding_desc(k) .. capability_suffix(k.when),
							},
						}
					else
						bound[#bound + 1] = { M.pretty(k.key), tr_binding_desc(k) .. capability_suffix(k.when) }
					end
				end
			end
		end
	end
	local by_action, order = {}, {}
	for _, k in ipairs(reachable) do
		if k.context == "text" or k.action == "editor.submit" then
			local g = by_action[k.action]
			if not g then
				g = { keys = {}, desc = tr_binding_desc(k) }
				by_action[k.action] = g
				order[#order + 1] = k.action
			end
			g.keys[#g.keys + 1] = M.pretty(k.key)
		end
	end
	table.sort(order, function(a, b)
		if a == "editor.submit" then
			return true
		end
		if b == "editor.submit" then
			return false
		end
		return a < b
	end)
	local editor = {}
	for _, act in ipairs(order) do
		local g = by_action[act]
		editor[#editor + 1] = { table.concat(g.keys, " / "), g.desc }
	end
	local seen_editor = {}
	for _, k in ipairs(reachable) do
		if k.context == "editor" or k.context == "text" or k.context == "global" then
			seen_editor[k.key .. "\0" .. k.action] = true
		end
	end
	for _, h in ipairs(history_entries) do
		editor[#editor + 1] = h.entry
	end
	for _, k in ipairs(mare.keymap.list({ context = "editor.history" })) do
		if not seen_editor[k.key .. "\0" .. k.action] then
			editor[#editor + 1] = {
				T("{key} (after ↑)", { key = M.pretty(k.key) }),
				tr_binding_desc(k) .. capability_suffix(k.when),
			}
		end
	end
	local out = {}
	if #missing > 0 then
		out[#out + 1] = { title = T("No key"), entries = missing }
	end
	out[#out + 1] = { title = T("Shortcuts"), entries = bound }
	out[#out + 1] = { title = T("Input editor"), entries = editor }
	out[#out + 1] = { title = T("Input prefixes"), entries = prefixes_ui() }
	local unbound = M.unbound_essential()
	if #unbound > 0 then
		local missing_modal = {}
		for _, u in ipairs(unbound) do
			missing_modal[#missing_modal + 1] = {
				u.context .. ": " .. u.action,
				T("no key bound (Ctrl+C still cancels modals)"),
			}
		end
		out[#out + 1] = { title = T("Unbound accept/cancel"), entries = missing_modal }
	end
	return out
end

--- the groups as overlay lines (key column `width` cells minimum, widening per group with ≥2 spaces gap)
function M.lines(width)
	local groups = M.groups()
	local base_w = tonumber(width) or 18
	local lines = {}
	for gi, g in ipairs(groups) do
		if gi > 1 then
			lines[#lines + 1] = ui.Gap()
		end
		local col_w = base_w
		for _, e in ipairs(g.entries) do
			col_w = math.max(col_w, mare.text.width(e[1]) + 2)
		end
		lines[#lines + 1] = ui.Line({ ui.Span(g.title):hl("MareHeading") })
		for _, e in ipairs(g.entries) do
			local kw = mare.text.width(e[1])
			local key_col = e[1] .. string.rep(" ", math.max(2, col_w - kw))
			lines[#lines + 1] = ui.Line({ ui.Span(key_col):hl("MareAccent"), ui.Span(e[2]):hl("MareMuted") })
		end
	end
	return lines
end

return M

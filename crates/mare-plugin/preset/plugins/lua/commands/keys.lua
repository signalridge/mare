-- The key list shared by /hotkeys and /help: the keymap's bindings (mare.keymap.list, each with
-- its description) plus the keys the input editor handles itself (crates/mare-tui editor.rs) and
-- the input-line prefixes. Those editor keys are fixed in the editor, so they're listed here
-- rather than in the keymap; a keymap binding on the same key wins and hides the entry.
local M = {}

-- crates/mare-tui/src/editor.rs `handle_key` (readline-style, like pi and Codex)
M.EDITOR = {
	{ "Enter", "send the input" },
	{ "Shift+Enter", "new line (also Ctrl+J, Alt+Enter where the terminal sends it, \\ then Enter)" },
	{ "Ctrl+A / Home", "start of line" },
	{ "Ctrl+E / End", "end of line" },
	{ "Ctrl+B / Ctrl+F", "one character left / right" },
	{ "Alt+B / Alt+F", "one word left / right (also Ctrl+← / Ctrl+→)" },
	{ "Ctrl+P / Ctrl+N", "line up / down (↑ / ↓ browse the input history at the edges)" },
	{ "Ctrl+W", "delete the word before the cursor (also Alt+Backspace)" },
	{ "Alt+D", "delete the word after the cursor (also Ctrl+Delete)" },
	{ "Ctrl+H", "delete the character before the cursor" },
	{ "Ctrl+U", "delete to the start of the line" },
	{ "Ctrl+K", "delete to the end of the line" },
	{ "Ctrl+Y / Alt+Y", "paste the last deletion / cycle older ones" },
	{ "Ctrl+Z / Ctrl+_", "undo the last edit" },
}

M.PREFIXES = {
	{ "/", "command (/help lists them)" },
	{ "!", "on an empty line: shell mode (!! keeps the output out of the context)" },
	{ "@", "mention a file" },
}

local NAMES = {
	cr = "Enter",
	enter = "Enter",
	["return"] = "Enter",
	esc = "Esc",
	escape = "Esc",
	tab = "Tab",
	bs = "Backspace",
	backspace = "Backspace",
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

--- groups: { {title, entries = { {key, desc} }} }
function M.groups()
	local bound = { { "Ctrl+C", "interrupt / clear input · twice to exit (reserved)" } }
	local active = ui.keymap()
	local list = mare.keymap.list()
	for _, ctx_name in ipairs({ "editor", "text", "global" }) do
		for _, k in ipairs(list) do
			if k.context == ctx_name and active[k.key] == k.action then
				bound[#bound + 1] = { M.pretty(k.key), k.desc or "" }
				active[k.key] = nil
			end
		end
	end
	local taken = {}
	for _, b in ipairs(bound) do
		taken[b[1]] = true
	end
	local editor = {}
	for _, e in ipairs(M.EDITOR) do
		-- "Ctrl+A / Home": hidden only when every key of the entry is rebound
		local all = true
		for k in string.gmatch(e[1], "[^/]+") do
			if not taken[(string.gsub(k, "^%s*(.-)%s*$", "%1"))] then
				all = false
			end
		end
		if not all then
			editor[#editor + 1] = e
		end
	end
	return {
		{ title = "Shortcuts", entries = bound },
		{ title = "Input editor", entries = editor },
		{ title = "Input prefixes", entries = M.PREFIXES },
	}
end

--- the groups as overlay lines (key column `width` cells)
function M.lines(width)
	local fmt = "%-" .. tostring(width or 18) .. "s"
	local lines = {}
	for gi, g in ipairs(M.groups()) do
		if gi > 1 then
			lines[#lines + 1] = ui.Gap()
		end
		lines[#lines + 1] = ui.Line({ ui.Span(g.title):hl("MareHeading") })
		for _, e in ipairs(g.entries) do
			lines[#lines + 1] = ui.Line({ ui.Span(fmt:format(e[1])):hl("MareAccent"), ui.Span(e[2]):hl("MareMuted") })
		end
	end
	return lines
end

return M

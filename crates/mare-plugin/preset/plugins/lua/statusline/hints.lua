-- statusline.hints: Codex's instructional / contextual hint row (codex-rs tui/src/bottom_pane/
-- footer.rs:1-45; dim hints joined by " · ", :306-343), in priority order so the narrowest
-- terminal keeps the most useful one (the collapse rules at footer.rs:21-37). Key names come
-- from the live keymap (`mare.keymap.keys_for`), so a rebind changes the text; a hint whose action
-- isn't bound is left out (or shows the look's fallback key).
local M = {}

local PRETTY = { esc = "esc", left = "←", right = "→", up = "↑", down = "↓", enter = "enter", tab = "tab" }

--- the shortest key bound to `action` in the input ("ctrl+s"), as shown in a hint
local function key_for(action)
	local best
	for _, k in ipairs(mare.keymap.keys_for(action, "editor")) do
		if not best or #k < #best or (#k == #best and k < best) then
			best = k
		end
	end
	return best and (PRETTY[best] or best) or nil
end
M.key_for = key_for

--- hints for the current state, most important first: { text, … }
--- st: { running = bool, queued = n, agents = n }; opts: the look (agents_key fallback)
function M.list(st, opts)
	local out = {}
	local function add(action, what, fallback)
		local k = key_for(action) or fallback
		if k then
			out[#out + 1] = k .. " " .. what
		end
	end
	if st.running then
		add("interrupt", "to interrupt")
		if (st.queued or 0) > 0 then
			add("steer", "to steer now")
			out[#out + 1] = "↑ to edit queued"
		end
	end
	-- subagents or peer sessions: the agents screen (bound by the agents plugin; until it exists,
	-- `agents_key` names the key the hint should show)
	if (st.agents or 0) > 0 then
		add("agents", "for agents", opts.agents_key)
	end
	if not st.running then
		add("keymap-help", "for shortcuts", opts.shortcuts_key or "/hotkeys")
	end
	return out
end

return M

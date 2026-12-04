-- statusline.hints: instructional / contextual hint row (dim hints joined by " · "), in
-- priority order so the narrowest terminal keeps the most useful one. Key names come from the
-- live keymap (`mare.keymap.hint`), so a rebind changes the text; a hint whose action isn't
-- bound is left out (or shows the look's fallback key).
local M = {}

--- the shortest key bound to `action` in the input ("ctrl+s"), as shown in a hint. When
--- `editor_empty` is passed, only bindings reachable in that editor state are returned.
local function key_for(action, labels, editor_empty)
	local resolve = mare and mare.keymap and mare.keymap.resolve
	local best
	for _, k in ipairs(mare.keymap.hint(action, "editor")) do
		local active = true
		if editor_empty ~= nil then
			if type(resolve) == "function" then
				local res = resolve("editor", k, { editor_empty = editor_empty })
				local cand = type(res) == "table" and type(res.candidates) == "table" and res.candidates[1]
				active = cand ~= nil and cand.action == action
			elseif editor_empty == false then
				active = false
			end
		end
		if active and (not best or #k < #best or (#k == #best and k < best)) then
			best = k
		end
	end
	return best and ((labels or {})[best] or best) or nil
end
--- hints for the current state, most important first: { text, … }
--- st: { running = bool, queued = n, agents = n, editor_empty? = bool }; opts: the look
function M.list(st, opts, labels)
	local out = {}
	local function add(action, what, fallback, editor_empty)
		local k = key_for(action, labels, editor_empty) or fallback
		if k then
			out[#out + 1] = k .. " " .. what
		end
	end
	if st.running then
		add("interrupt", "to interrupt")
		if (st.queued or 0) > 0 then
			add("steer", "to steer now")
		end
	end
	-- sub-agents: the agents screen, only while a bound key actually reaches `agents`
	-- (default ← is gated on `editor_empty`, whereas a non-gated custom binding stays shown)
	if (st.agents or 0) > 0 then
		add("agents", "for agents", nil, st.editor_empty ~= false)
	end
	if not st.running then
		if st.editor_empty ~= false then
			add("keymap-help", "shortcuts", opts.shortcuts_key or "/hotkeys")
		end
		add("permissions.cycle", "mode")
	end
	return out
end

return M

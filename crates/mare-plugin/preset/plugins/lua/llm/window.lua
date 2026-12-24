-- llm.window: a model's context window — the listed window, the most the listing says the model
-- takes (`max_context_window`), the user's override and the clamp; part of the `llm` plugin.
local valid_window = require("mare_lib").valid_window

local M = {}

--- Merge a listing `l` into `m`, a copy of the static seed `base`: the listed window replaces a
--- seed window that was not measured, and a measured listing replaces a measured seed (the seed
--- is only the offline fallback); the listing is the only source of `max_context_window`.
function M.merge_listed(m, base, l, src)
	local listed = valid_window(l.context_window)
	local seed_measured = base.context_window_measured == true and base.context_window ~= nil
	if listed and (not seed_measured or l.context_window_measured == true) then
		m.context_window = listed
		src.context_window = "server"
		if l.context_window_measured == true then
			m.context_window_measured = true
		end
	end
	m.max_context_window = valid_window(l.max_context_window)
end

--- After the user's override `o` (nil = none) is applied to `m`: with no user window, a model
--- whose provider declares `full_context_window` for it (`model_defaults`) uses its maximum; and
--- no window exceeds the maximum (Codex `model_info.rs` with_config_overrides clamps a configured
--- window the same way).
function M.resolve(m, o, src, llm)
	local most = valid_window(m.max_context_window)
	if not most then
		return
	end
	if (o == nil or o.context_window == nil) and llm.model_default(llm, nil, m, "full_context_window") == true then
		m.context_window = most
		src.context_window = "server"
	elseif (tonumber(m.context_window) or 0) > most then
		m.context_window = most
	end
end

return M

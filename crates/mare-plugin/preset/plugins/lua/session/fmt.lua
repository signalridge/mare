-- session.fmt: display-width alignment and English passthrough for non-interactive calls
-- in the `session` plugin.
local T = mare.i18n.bind("session")

local M = {}

function M.en_t(text, vars)
	if not vars then
		return text
	end
	return (
		string.gsub(text, "{(%w+)}", function(name)
			local v = vars[name]
			return v ~= nil and tostring(v) or ("{" .. name .. "}")
		end)
	)
end

function M.translator(connected)
	return connected and T or M.en_t
end

--- Pad `s` on the right with spaces to display width `col_w`, keeping at least `min_gap` spaces.
function M.pad_col(s, col_w, min_gap)
	local text = tostring(s or "")
	local w = mare.text.width(text)
	return text .. string.rep(" ", math.max(min_gap or 1, col_w - w))
end

return M

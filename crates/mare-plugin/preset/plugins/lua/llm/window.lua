local MIN_CONTEXT_WINDOW = 2048
local M = { MIN_CONTEXT_WINDOW = MIN_CONTEXT_WINDOW }

function M.valid_window(n)
	n = tonumber(n)
	return (n and n >= MIN_CONTEXT_WINDOW) and n or nil
end

function M.window_of_limit(lim)
	if type(lim) ~= "table" then
		return nil
	end
	local lim_ctx = M.valid_window(lim.context)
	local lim_in = M.valid_window(lim.input)
	if lim_in and (not lim_ctx or lim_in <= lim_ctx) then
		return lim_in
	end
	return lim_ctx
end

return M

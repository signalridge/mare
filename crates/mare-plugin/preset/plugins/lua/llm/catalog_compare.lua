-- llm.catalog_compare: structural equality for model entries (used by llm.catalog).
local M = {}

function M.deep_equal(a, b, seen)
	if a == b then
		return true
	end
	if type(a) ~= "table" or type(b) ~= "table" then
		return false
	end
	seen = seen or {}
	if seen[a] and seen[a][b] then
		return true
	end
	seen[a] = seen[a] or {}
	seen[a][b] = true
	for k, v in pairs(a) do
		if not M.deep_equal(v, b[k], seen) then
			return false
		end
	end
	for k in pairs(b) do
		if a[k] == nil then
			return false
		end
	end
	return true
end

function M.model_changed(prev, next_m)
	return not M.deep_equal(prev, next_m)
end

return M

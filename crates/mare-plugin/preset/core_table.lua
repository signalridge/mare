function table.copy(t)
	local o = {}
	for k, v in pairs(t) do
		o[k] = v
	end
	return o
end
function table.find(t, x)
	for i, v in ipairs(t) do
		if v == x then
			return i
		end
	end
	return nil
end

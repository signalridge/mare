-- tools.command_equal: deep equality for normalized command declarations.
return function(a, b)
	if a == b then
		return true
	end
	if type(a) ~= "table" or type(b) ~= "table" then
		return false
	end
	if a.shell ~= b.shell or a.arg ~= b.arg then
		return false
	end
	local aa, ba = a.argv, b.argv
	if (aa == nil) ~= (ba == nil) then
		return false
	end
	if aa then
		if #aa ~= #ba then
			return false
		end
		for i = 1, #aa do
			if aa[i] ~= ba[i] then
				return false
			end
		end
	end
	local ad, bd = a.defaults, b.defaults
	if (ad == nil) ~= (bd == nil) then
		return false
	end
	if ad then
		for k, v in pairs(ad) do
			if bd[k] ~= v then
				return false
			end
		end
		for k in pairs(bd) do
			if ad[k] == nil then
				return false
			end
		end
	end
	return true
end

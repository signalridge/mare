return function(code, message, phase)
	return setmetatable({ code = code, message = tostring(message), phase = phase }, {
		__tostring = function(t)
			return t.message
		end,
	})
end

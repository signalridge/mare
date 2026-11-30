return function(obj, wire)
	return type(obj) == "table"
			and type(obj.native) == "table"
			and type(obj.native[wire]) == "table"
			and obj.native[wire]
		or nil
end

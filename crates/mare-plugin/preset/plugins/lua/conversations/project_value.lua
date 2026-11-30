return function(value)
	if mare.projection and type(mare.projection.project) == "function" then
		return mare.projection.project(value, { preserve_invalid = true })
	end
	return value
end

-- llm.login_spec: normalize a provider's `login` declaration into (run, methods).
local M = {}

function M.spec(p)
	if not p or not p.login then
		return nil, nil
	end
	if type(p.login) == "table" then
		return p.login.run, p.login.methods
	end
	if type(p.login) == "function" then
		if p.oauth_key then
			return p.login, { "oauth", "device", "api_key" }
		end
		return p.login, { "api_key" }
	end
	return nil, nil
end

function M.has_method(methods, target)
	if type(methods) ~= "table" then
		return false
	end
	return table.find(methods, target) ~= nil
end

return M

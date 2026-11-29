local M = {}

function M.host_of(url)
	if type(url) ~= "string" then
		return ""
	end
	local h = url:match("^https?://([^/:?#]+)") or ""
	return h:lower()
end

function M.host_matches(host, domain)
	if type(host) ~= "string" or host == "" then
		return false
	end
	if host == domain then
		return true
	end
	return #host > #domain and host:sub(-(#domain + 1)) == "." .. domain
end

return M

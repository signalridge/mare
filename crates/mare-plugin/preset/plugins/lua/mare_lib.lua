-- mare_lib: small helpers shared by built-in and user plugins, so each doesn't keep its own copy.
-- Owned by `core` (one shared instance per VM in `package.loaded`, loaded once in the core
-- isolated env), so it must stay pure: locals only, nothing beyond what every plugin already has
-- through `mare`. Any plugin may `require` it (typed in types/mare_lib.lua); it adds no `mare.*`
-- API and gives a user plugin nothing it couldn't write itself.
-- The helpers live in its internal parts, mare_lib/internal/*.lua (not public API), each of which
-- installs its share into this one table.

local M = {}

-- Built-ins can reuse these from the shared core module without another apply-time require.
M.host_match = {}

function M.host_match.host_of(url)
	if type(url) ~= "string" then
		return ""
	end
	local h = url:match("^https?://([^/:?#]+)") or ""
	return h:lower()
end

function M.host_match.host_matches(host, domain)
	if type(host) ~= "string" or host == "" then
		return false
	end
	if host == domain then
		return true
	end
	return #host > #domain and host:sub(-(#domain + 1)) == "." .. domain
end

local function copy_plain(value)
	if type(value) ~= "table" then
		return value
	end
	local t = {}
	for k, x in pairs(value) do
		t[k] = copy_plain(x)
	end
	return t
end

M.copy_plain = copy_plain

require("mare_lib.internal.text")(M)
require("mare_lib.internal.usage")(M)
require("mare_lib.internal.provider")(M)
require("mare_lib.internal.errors")(M)
require("mare_lib.internal.session")(M)
require("mare_lib.internal.values")(M)
require("mare_lib.internal.paths")(M)
require("mare_lib.internal.runtime")(M)

return M

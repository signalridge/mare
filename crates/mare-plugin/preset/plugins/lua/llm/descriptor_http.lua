-- llm.descriptor_http: send the HTTP request a provider descriptor describes (the shape of the
-- `catalog` hook's result: url, method, headers, auth + key, check_origin, validate_url,
-- timeout_ms, label). It adds the auth header, runs the `provider/request` waterfall, checks
-- that listeners kept the origin, and sends with same-origin redirects. Decoding the body is
-- the caller's job. Runs in the llm plugin's env.
local M = {}

-- scheme://host[:port], lowercased, default ports dropped; nil for anything else
function M.origin_of(url)
	if type(url) ~= "string" then
		return nil
	end
	local scheme, rest = url:match("^([%a][%w+.-]*)://([^/?#]+)")
	if not scheme or not rest then
		return nil
	end
	local host, port = rest:match("^([^:]+):?(.*)$")
	if not host or host == "" then
		return nil
	end
	scheme = scheme:lower()
	host = host:lower()
	if (scheme == "http" and port == "80") or (scheme == "https" and port == "443") then
		port = ""
	end
	return port ~= "" and (scheme .. "://" .. host .. ":" .. port) or (scheme .. "://" .. host)
end

-- Sends `desc` for provider `name` through `bus`. opts: label (default for desc.label, used in
-- errors), timeout_ms (beats wire and desc timeouts; default 15 s). Returns nil when the
-- descriptor has no url, or needs a key it lacks; else resp, wire (after the waterfall), the
-- auto-added bearer value or nil, and the label. Raises when a listener changed the origin.
function M.request(bus, name, desc, opts)
	if type(desc) ~= "table" or type(desc.url) ~= "string" or desc.url == "" then
		return nil
	end
	if desc.auth ~= nil and not desc.key and not desc.no_key then
		return nil
	end
	opts = opts or {}
	local headers = { accept = "application/json" }
	for k, v in pairs(desc.headers or {}) do
		headers[k] = v
	end
	local auto_auth
	if desc.key and desc.key ~= "" and desc.auth then
		local auth_name = desc.auth == "bearer" and "authorization" or tostring(desc.auth)
		local auth_val = desc.auth == "bearer" and ("Bearer " .. desc.key) or desc.key
		auto_auth = desc.auth == "bearer" and auth_val or nil
		for existing in pairs(headers) do
			if string.lower(tostring(existing)) == string.lower(auth_name) then
				headers[existing] = nil
			end
		end
		headers[auth_name] = auth_val
	end
	local wire = {
		provider = name,
		method = desc.method or "GET",
		url = desc.url,
		headers = headers,
	}
	wire = bus:waterfall("provider/request", wire) or wire
	if auto_auth and type(wire) == "table" and type(wire.headers) == "table" then
		for k, v in pairs(wire.headers) do
			if k ~= "authorization" and v ~= nil and string.lower(tostring(k)) == "authorization" then
				if wire.headers["authorization"] == auto_auth then
					wire.headers["authorization"] = nil
				end
				break
			end
		end
	end
	local label = desc.label or opts.label
	if desc.check_origin then
		local expected = M.origin_of(desc.url)
		local actual = M.origin_of(wire.url)
		if desc.validate_url then
			local ok_url, uerr = desc.validate_url(wire.url)
			if not ok_url then
				error(uerr or (label .. ": invalid url"), 0)
			end
		end
		if not expected or not actual or expected ~= actual then
			error(label .. ": provider/request changed origin", 0)
		end
	end
	local req_timeout = opts.timeout_ms or wire.timeout_ms or desc.timeout_ms or 15000
	local resp = mare.http.request({
		method = wire.method or "GET",
		url = wire.url,
		headers = wire.headers,
		proxy = wire.proxy,
		connect_timeout_ms = wire.connect_timeout_ms,
		timeout_ms = req_timeout,
		redirect = "same-origin",
	})
	return resp, wire, auto_auth, label
end

return M

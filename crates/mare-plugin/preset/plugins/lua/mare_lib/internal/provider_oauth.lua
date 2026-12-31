-- mare_lib.internal.provider_oauth: attaches RFC 8628 device-code OAuth auth fields and hooks to
-- `mare_lib.provider_auth`'s result when a data-tier provider declares `oauth = { ... }`.
-- Not public API; required only by mare_lib.internal.provider.
local lib = require("mare_lib")
local oauth_device = require("mare_lib.internal.oauth_device")

local EARLY_REFRESH_MS = 5 * 60 * 1000

local function has_refresh(t)
	return type(t) == "table" and type(t.refresh) == "string" and t.refresh ~= ""
end

local function early_refresh_ms(t)
	local life_ms = type(t) == "table" and tonumber(t.expires_in_ms) or nil
	if life_ms and life_ms > 0 then
		return math.min(EARLY_REFRESH_MS, math.floor(life_ms / 2))
	end
	return EARLY_REFRESH_MS
end

local function extract_sent_token(headers)
	if type(headers) ~= "table" then
		return nil
	end
	for k, v in pairs(headers) do
		if type(k) == "string" and type(v) == "string" then
			local lk = k:lower()
			if lk == "authorization" then
				return v:match("^[Bb][Ee][Aa][Rr][Ee][Rr]%s+(.+)$")
			elseif lk == "x-api-key" or lk == "x-goog-api-key" then
				return v
			end
		end
	end
	return nil
end

return function(auth, llm, name, entry)
	local oauth = entry.oauth
	if type(oauth) ~= "table" then
		return
	end
	local oauth_key = name .. "-oauth"
	local oauth_label = oauth.label or "OAuth"
	local envs = auth.envs
	local live_entry = auth.live_entry
	local base_api_key = auth.api_key
	local base_is_configured = auth.is_configured
	local base_catalog_scope = auth.catalog_scope

	local function http_opts()
		local eff = live_entry()
		return {
			proxy = eff.proxy,
			connect_timeout_ms = eff.connect_timeout_ms,
		}
	end

	local function use_oauth()
		local cred = llm:active_credential(name, envs)
		return cred ~= nil and cred.kind == "oauth" and cred.key == oauth_key
	end

	---@param force? boolean
	---@param cancel? mare.Token
	local function fresh_oauth(force, cancel)
		local cred, err = llm:refresh_credential(name, oauth_key, function(current)
			return oauth_device.refresh(oauth, current, {
				http_opts = http_opts(),
				cancel = cancel,
			})
		end, {
			force = force,
			cancel = cancel,
			valid = function(t)
				if type(t) ~= "table" then
					return false
				end
				if not has_refresh(t) or type(t.expires) ~= "number" then
					return true
				end
				return t.expires - early_refresh_ms(t) > mare.task.now()
			end,
			refreshed = function(a, b)
				return type(a) == "table" and type(b) == "table" and a.access ~= b.access
			end,
		})
		if err ~= nil then
			error(err, 0)
		end
		return cred
	end

	---@param lio? { method?: string, key?: string, cancel?: mare.Token, say?: fun(msg: string), ask?: (fun(title: string, opts?: table): string?), choose?: (fun(title: string, items: table[]): integer?) }
	local function login_run(lio)
		---@type mare.Token|nil
		local cancel = type(lio) == "table" and lio.cancel or nil
		lio = llm:login_io(lio)
		local method = lio.method or (lio.key and "api_key")
		if not method then
			local items = {
				{ label = oauth_label .. " (device code)", detail = "sign in on any device", method = "device" },
				{ label = "API key", detail = entry.api_key_env or "enter an API key", method = "api_key" },
			}
			local idx = lio.choose((entry.label or name) .. " login", items)
			method = idx and items[idx] and items[idx].method
			if not method then
				lib.fail("llm.login_failed", "login cancelled", { cancelled = true })
			end
		end
		if method == "device" then
			local tok = oauth_device.login(oauth, lio, {
				label = oauth_label,
				http_opts = http_opts(),
				cancel = cancel,
			})
			llm:auth_set(oauth_key, tok, { cancel = cancel })
		elseif method == "api_key" then
			llm:login_api_key(name, oauth_label .. " API key", lio)
		else
			lib.fail("llm.login_failed", ("unsupported login method: %s"):format(tostring(method)))
		end
	end

	auth.oauth_key = oauth_key
	auth.oauth_label = oauth_label
	auth.auth_keys = { oauth_key, name }
	auth.login = {
		methods = { "device", "api_key" },
		run = login_run,
	}
	auth.login_label = oauth_label .. " or API key"
	auth.use_oauth = use_oauth

	auth.api_key = function(eff, respect_no_key)
		if respect_no_key and eff and eff.no_key then
			return nil
		end
		if use_oauth() then
			local tok = fresh_oauth(false)
			return tok and tok.access or nil
		end
		return base_api_key(eff, respect_no_key)
	end

	auth.is_configured = function()
		local has_oauth = llm:has_auth(oauth_key)
		local has_key = base_is_configured()
		return has_oauth or has_key
	end

	auth.catalog_scope = function()
		if use_oauth() then
			return nil
		end
		return base_catalog_scope()
	end

	auth.auth_mode = function()
		return use_oauth() and "oauth" or "api_key"
	end

	---@param opts? { cancel?: mare.Token }
	auth.prepare = function(_, opts)
		if not use_oauth() then
			return
		end
		---@type mare.Token|nil
		local cancel = type(opts) == "table" and opts.cancel or nil
		local ok, err = pcall(fresh_oauth, false, cancel)
		if ok then
			return
		elseif type(err) == "table" and (err.kind == "auth" or err.retryable == false) then
			error(err, 0)
		end
		local t = type(err) == "table" and err or {}
		error({
			message = type(err) == "table" and tostring(err.message) or tostring(err),
			kind = t.kind or "transport",
			retryable = true,
			retry_after_ms = t.retry_after_ms,
		}, 0)
	end

	auth.on_unauthorized = function(ev)
		if not use_oauth() then
			return false
		end
		local used = extract_sent_token(ev and ev.wire and ev.wire.headers)
		local disk = llm:auth_get(oauth_key)
		if type(disk) ~= "table" or type(disk.access) ~= "string" then
			return false
		end
		if disk.access ~= used then
			return true
		end
		if not has_refresh(disk) then
			error({
				message = "Your access token was rejected and no refresh token is stored. Please sign in again.",
				kind = "auth",
			}, 0)
		end
		local okr, rerr = pcall(fresh_oauth, true)
		if not okr then
			local msg = lib.error_message(rerr) or "refresh failed"
			mare.log("warn", ("%s: token refresh after a 401 failed: %s"):format(name, msg))
			if type(rerr) == "table" and rerr.kind == "auth" then
				error(rerr, 0)
			end
			return false
		end
		return true
	end

	if type(oauth.revoke_url) == "string" and oauth.revoke_url ~= "" then
		auth.revoke = function(key, record)
			if key ~= oauth_key then
				return
			end
			oauth_device.revoke(oauth, record, http_opts())
		end
	end
end

-- mare_lib.internal.oauth_device: internal RFC 8628 device-code login, refresh and RFC 7009
-- revoke helpers, plus shared device-code polling and prompt formatting used by both
-- provider_oauth and provider-openai. Not public API; do not install into mare_lib.
local lib = require("mare_lib")

local M = {}

local DEVICE_GRANT = "urn:ietf:params:oauth:grant-type:device_code"
local MIN_INTERVAL_S = 1
local DEFAULT_INTERVAL_S = 5
local MAX_INTERVAL_S = 60
local SLOW_DOWN_STEP_S = 5
local DEFAULT_DEVICE_EXPIRES_S = 15 * 60
local MIN_DEVICE_EXPIRES_S = 1
local MAX_DEVICE_EXPIRES_S = 30 * 60
local DEFAULT_TOKEN_EXPIRES_S = 3600
local MAX_TOKEN_EXPIRES_S = 365 * 24 * 3600
local HTTP_TIMEOUT_MS = 30000
local REVOKE_TIMEOUT_MS = 5000

M.DEVICE_WARNING =
	"Continue only if you started this login in mare. If a website or another person gave you this code, cancel."

local PERMANENT_REFRESH_ERRORS = {
	invalid_grant = "Your access token could not be refreshed because your refresh token was revoked. Please sign in again.",
	refresh_token_expired = "Your access token could not be refreshed because your refresh token has expired. Please sign in again.",
	refresh_token_reused = "Your access token could not be refreshed because your refresh token was already used. Please sign in again.",
	refresh_token_invalidated = "Your access token could not be refreshed because your refresh token was revoked. Please sign in again.",
	revoked = "Your access token could not be refreshed because your refresh token was revoked. Please sign in again.",
}

local function finite_number(v)
	local n = tonumber(v)
	if not n or n ~= n or n == math.huge or n == -math.huge then
		return nil
	end
	return n
end

local function clamp_interval_s(v, fallback_s)
	local n = finite_number(v)
	if not n or n <= 0 then
		return fallback_s
	end
	return math.max(MIN_INTERVAL_S, math.min(MAX_INTERVAL_S, n))
end

local function clamp_device_expires_s(v)
	local n = finite_number(v)
	if not n or n <= 0 then
		return DEFAULT_DEVICE_EXPIRES_S
	end
	return math.max(MIN_DEVICE_EXPIRES_S, math.min(MAX_DEVICE_EXPIRES_S, math.floor(n)))
end

local function compute_token_expires_ms(v)
	local n = finite_number(v)
	if not n or n <= 0 then
		n = DEFAULT_TOKEN_EXPIRES_S
	else
		n = math.max(1, math.min(MAX_TOKEN_EXPIRES_S, n))
	end
	return math.floor(mare.task.now() + n * 1000)
end

local function redact_secret(text, secret)
	if type(secret) ~= "string" or secret == "" then
		return text
	end
	local out, at = {}, 1
	while true do
		local first, last = text:find(secret, at, true)
		if not first then
			out[#out + 1] = text:sub(at)
			break
		end
		out[#out + 1] = text:sub(at, first - 1)
		out[#out + 1] = "[redacted]"
		at = last + 1
	end
	return table.concat(out)
end

local function sanitize_err_text(text, secrets)
	local s = mare.text.redact(tostring(text or ""))
	for _, secret in ipairs(secrets or {}) do
		s = redact_secret(s, secret)
	end
	return mare.text.cut(lib.sanitize_label(s), 200)
end

---@return table<string, any>|nil
local function decode_json_object(text)
	if type(text) ~= "string" or text == "" then
		return nil
	end
	local ok, val = pcall(mare.json.decode, text)
	if not ok or type(val) ~= "table" or lib.is_json_array(val) then
		return nil
	end
	return val
end

local function error_code_of(body)
	if type(body) ~= "table" then
		return nil
	end
	local code = type(body.error) == "table" and body.error.code or body.error or body.code
	if type(code) ~= "string" or code == "" then
		return nil
	end
	return code:lower()
end

local function error_detail_of(body, secrets)
	if type(body) ~= "table" then
		return nil
	end
	local desc = body.error_description
	if type(desc) ~= "string" or desc == "" then
		desc = type(body.error) == "table" and body.error.message or nil
	end
	if type(desc) ~= "string" or desc == "" then
		return nil
	end
	local clean = sanitize_err_text(desc, secrets)
	return clean ~= "" and clean or nil
end

local function format_http_error(prefix, status, body, secrets)
	local code = error_code_of(body)
	local detail = error_detail_of(body, secrets)
	if code and detail then
		return ("%s (HTTP %d, %s: %s)"):format(prefix, status, sanitize_err_text(code, secrets), detail)
	elseif code then
		return ("%s (HTTP %d, %s)"):format(prefix, status, sanitize_err_text(code, secrets))
	elseif detail then
		return ("%s (HTTP %d: %s)"):format(prefix, status, detail)
	elseif not body then
		return ("%s (HTTP %d: non-JSON response)"):format(prefix, status)
	end
	return ("%s (HTTP %d)"):format(prefix, status)
end

local function check_not_cancelled(cancel)
	if cancel and cancel:is_cancelled() then
		lib.fail("cancelled", "login cancelled")
	end
end

--- Validate an OAuth URL: https:// anywhere, or http:// only on loopback (127.0.0.1, localhost,
--- ::1). Rejects whitespace, control characters, and userinfo. Fragments are allowed only when
--- `allow_fragment` is true (for browser verification URIs).
---@param url any
---@param allow_fragment? boolean
---@return boolean, string?
function M.validate_url(url, allow_fragment)
	if type(url) ~= "string" or url == "" then
		return false, "must be a non-empty URL string"
	end
	if url:find("[%c%s]") then
		return false, "must not contain whitespace or control characters"
	end
	local scheme, rest = url:match("^([%a][%w+.-]*)://(.*)$")
	if not scheme or not rest then
		return false, "must use https:// (or http:// on loopback)"
	end
	scheme = scheme:lower()
	local authority = rest:match("^([^/?#]*)") or ""
	if authority == "" then
		return false, "must include a host"
	end
	if authority:find("@", 1, true) then
		return false, "must not contain userinfo"
	end
	if not allow_fragment and rest:find("#", 1, true) then
		return false, "must not contain a URL fragment"
	end
	local host
	if authority:sub(1, 1) == "[" then
		local h, after = authority:match("^%[([^%]]+)%](.*)$")
		if not h or (after ~= "" and not after:match("^:%d+$")) then
			return false, "has an invalid host"
		end
		host = h
	else
		local h, port = authority:match("^([^:]+):?(.*)$")
		if not h or (port ~= "" and not port:match("^%d+$")) then
			return false, "has an invalid host"
		end
		host = h
	end
	host = host:lower()
	if scheme == "https" then
		return true
	end
	if scheme == "http" and (host == "127.0.0.1" or host == "localhost" or host == "::1") then
		return true
	end
	return false, "must use https:// (http:// is allowed only for loopback hosts)"
end

--- Shared anti-phishing device-code prompt text.
---@param opts { heading: string, url: string, user_code: string, expires_minutes: integer }
---@return string
function M.format_device_prompt(opts)
	local mins = math.max(1, math.floor(finite_number(opts.expires_minutes) or 15))
	local expiry = mins == 1 and "1 minute" or (mins .. " minutes")
	return opts.heading
		.. "\n  1. Open "
		.. opts.url
		.. " in a browser and sign in"
		.. "\n  2. Enter this one-time code (expires in "
		.. expiry
		.. "): "
		.. opts.user_code
		.. "\n"
		.. M.DEVICE_WARNING
end

--- Shared device-code polling loop used by both RFC 8628 flows and ChatGPT device sign-in.
--- `opts.poll()` returns:
---   - `{ status = "complete", value = any }`
---   - `{ status = "pending" }`
---   - `{ status = "slow_down", interval? = number }`
---   - `{ status = "failed", err = any }`
---@param opts { deadline: number, interval_s?: number, wait_first?: boolean, cancel?: mare.Token, poll: (fun(): table), on_timeout: (fun(): any), on_cancel?: (fun(): any) }
function M.poll_device(opts)
	local interval_s = clamp_interval_s(opts.interval_s, DEFAULT_INTERVAL_S)
	local function cancel_now()
		if opts.on_cancel then
			opts.on_cancel()
		end
		lib.fail("cancelled", "login cancelled")
	end
	local function sleep_remaining()
		local remaining = opts.deadline - mare.task.clock()
		if remaining <= 0 then
			return false
		end
		local wait_ms = math.min(math.floor(interval_s * 1000), math.floor(remaining))
		if wait_ms <= 0 then
			return false
		end
		if not mare.task.sleep(wait_ms, opts.cancel) then
			cancel_now()
		end
		return true
	end
	if opts.wait_first then
		if opts.cancel and opts.cancel:is_cancelled() then
			cancel_now()
		end
		if not sleep_remaining() then
			error(opts.on_timeout(), 0)
		end
	end
	while true do
		if opts.cancel and opts.cancel:is_cancelled() then
			cancel_now()
		end
		local res = opts.poll()
		if res.status == "complete" then
			return res.value
		elseif res.status == "failed" then
			error(res.err, 0)
		elseif res.status == "slow_down" then
			local next_interval = finite_number(res.interval)
			if next_interval and next_interval > 0 then
				interval_s = clamp_interval_s(next_interval, interval_s)
			else
				interval_s = math.min(MAX_INTERVAL_S, interval_s + SLOW_DOWN_STEP_S)
			end
		end
		if mare.task.clock() >= opts.deadline then
			error(opts.on_timeout(), 0)
		end
		if not sleep_remaining() then
			error(opts.on_timeout(), 0)
		end
	end
end

---@param url string
---@param form table<string, string>
---@param cancel? mare.Token
---@param http_opts? table
---@param timeout_ms? integer
local function http_post_form(url, form, cancel, http_opts, timeout_ms)
	http_opts = type(http_opts) == "table" and http_opts or {}
	local ok_url, why = M.validate_url(url, false)
	if not ok_url then
		lib.fail("llm.login_failed", ("invalid OAuth endpoint URL: %s"):format(why))
	end
	check_not_cancelled(cancel)
	local ok, res = pcall(mare.http.request, {
		method = "POST",
		url = url,
		form = form,
		cancel = cancel,
		timeout_ms = timeout_ms or HTTP_TIMEOUT_MS,
		proxy = http_opts.proxy,
		connect_timeout_ms = http_opts.connect_timeout_ms,
		redirect = "same-origin",
	})
	check_not_cancelled(cancel)
	if not ok then
		return nil, res
	end
	return res
end

--- Run an RFC 8628 device-code login and return `{ type = "oauth", access, refresh?, expires }`.
---@param oauth table
---@param lio table
---@param opts? { label?: string, http_opts?: table, cancel?: mare.Token }
function M.login(oauth, lio, opts)
	opts = opts or {}
	local cancel = opts.cancel
	local http_opts = opts.http_opts
	local label = lib.sanitize_label(opts.label or oauth.label or "OAuth")
	if label == "" then
		label = "OAuth"
	end

	local device_form = { client_id = oauth.client_id }
	if type(oauth.scope) == "string" and oauth.scope ~= "" then
		device_form.scope = oauth.scope
	end
	if type(oauth.params) == "table" then
		for k, v in pairs(oauth.params) do
			if type(k) == "string" and type(v) == "string" then
				device_form[k] = v
			end
		end
	end

	local r, req_err = http_post_form(oauth.device_url, device_form, cancel, http_opts, HTTP_TIMEOUT_MS)
	if not r then
		lib.fail("llm.login_failed", "device code request failed: " .. sanitize_err_text(req_err))
	end
	local dc_text = r:text()
	local dc = decode_json_object(dc_text)
	if not r.ok then
		lib.fail("llm.login_failed", format_http_error("device code request failed", r.status, dc))
	end
	if not dc then
		lib.fail("llm.login_failed", "device code request returned an unexpected non-JSON response")
	end
	if type(dc.device_code) ~= "string" or dc.device_code == "" or type(dc.user_code) ~= "string" then
		lib.fail("llm.login_failed", "device code request: unexpected response")
	end
	local device_code = dc.device_code
	local user_code = lib.sanitize_label(dc.user_code)
	if user_code == "" then
		lib.fail("llm.login_failed", "device code request: empty user_code")
	end
	local uri
	if dc.verification_uri_complete ~= nil then
		if type(dc.verification_uri_complete) ~= "string" then
			lib.fail("llm.login_failed", "device code verification URL is invalid")
		end
		uri = dc.verification_uri_complete
	else
		uri = dc.verification_uri
	end
	local ok_uri, uri_why = M.validate_url(uri, true)
	if not ok_uri then
		lib.fail("llm.login_failed", ("refusing device code verification URL (%s)"):format(uri_why))
	end

	local interval_s = clamp_interval_s(dc.interval, DEFAULT_INTERVAL_S)
	local expires_s = clamp_device_expires_s(dc.expires_in)
	local expires_minutes = math.max(1, math.ceil(expires_s / 60))

	if lio.say then
		lio.say(M.format_device_prompt({
			heading = ("Sign in to %s with a device code:"):format(label),
			url = uri,
			user_code = user_code,
			expires_minutes = expires_minutes,
		}))
	end

	local deadline = mare.task.clock() + expires_s * 1000
	local function fail_login(msg)
		return { code = "llm.login_failed", message = msg }
	end

	return M.poll_device({
		deadline = deadline,
		interval_s = interval_s,
		wait_first = true,
		cancel = cancel,
		on_timeout = function()
			return fail_login("device code login timed out")
		end,
		poll = function()
			local t, t_err = http_post_form(oauth.token_url, {
				grant_type = DEVICE_GRANT,
				device_code = device_code,
				client_id = oauth.client_id,
			}, cancel, http_opts, HTTP_TIMEOUT_MS)
			if not t then
				return {
					status = "failed",
					err = fail_login("device code login failed: " .. sanitize_err_text(t_err, { device_code })),
				}
			end
			local body = decode_json_object(t:text())
			local code = error_code_of(body)
			if code == "authorization_pending" then
				return { status = "pending" }
			elseif code == "slow_down" then
				return { status = "slow_down", interval = type(body) == "table" and body.interval or nil }
			elseif code == "expired_token" then
				return { status = "failed", err = fail_login("device code expired — start the login again") }
			elseif code == "access_denied" or code == "authorization_denied" then
				return { status = "failed", err = fail_login("device code login was denied") }
			elseif not t.ok or code then
				return {
					status = "failed",
					err = fail_login(format_http_error("device code login failed", t.status, body, { device_code })),
				}
			end
			if not body then
				return {
					status = "failed",
					err = fail_login("device code login returned an unexpected non-JSON response"),
				}
			end
			if type(body.access_token) ~= "string" or body.access_token == "" then
				return {
					status = "failed",
					err = fail_login("device code login response did not include an access_token"),
				}
			end
			local refresh = (type(body.refresh_token) == "string" and body.refresh_token ~= "") and body.refresh_token
				or nil
			return {
				status = "complete",
				value = {
					type = "oauth",
					access = body.access_token,
					refresh = refresh,
					expires = compute_token_expires_ms(body.expires_in),
				},
			}
		end,
	})
end

--- Refresh an OAuth record via `refresh_token` grant, keeping `current.refresh` if unrotated.
--- Raises structured errors: `kind = "auth"` for permanent failures, `retryable = true` for
--- 408/429/5xx/network errors.
---@param oauth table
---@param current table
---@param opts? { http_opts?: table, cancel?: mare.Token }
function M.refresh(oauth, current, opts)
	opts = opts or {}
	local refresh_token = type(current) == "table" and current.refresh or nil
	if type(refresh_token) ~= "string" or refresh_token == "" then
		error({
			message = "Your access token has expired and no refresh token is stored. Please sign in again.",
			kind = "auth",
		}, 0)
	end
	local secrets = { refresh_token, current.access }
	local ok_url, why = M.validate_url(oauth.token_url, false)
	if not ok_url then
		error({ message = ("invalid OAuth token URL: %s"):format(why), kind = "auth" }, 0)
	end
	local http_opts = type(opts.http_opts) == "table" and opts.http_opts or {}
	local ok_req, r = pcall(mare.http.request, {
		method = "POST",
		url = oauth.token_url,
		form = {
			grant_type = "refresh_token",
			refresh_token = refresh_token,
			client_id = oauth.client_id,
		},
		cancel = opts.cancel,
		timeout_ms = 15000,
		proxy = http_opts.proxy,
		connect_timeout_ms = http_opts.connect_timeout_ms,
		redirect = "same-origin",
	})
	if not ok_req then
		if opts.cancel and opts.cancel:is_cancelled() then
			error({ message = "OAuth refresh cancelled", kind = "cancelled", retryable = false }, 0)
		end
		error({
			message = "token refresh failed (temporary — will retry): " .. sanitize_err_text(r, secrets),
			kind = "transport",
			retryable = true,
		}, 0)
	end
	local body = decode_json_object(r:text())
	local code = error_code_of(body)
	local known = code and PERMANENT_REFRESH_ERRORS[code]
	if r.status == 401 or r.status == 403 or known then
		error({
			message = known or "Your access token could not be refreshed. Please sign in again.",
			kind = "auth",
		}, 0)
	end
	if not r.ok then
		local kind = (r.status == 429 and "rate_limit")
			or ((r.status == 408 or r.status >= 500) and "server")
			or "transport"
		local retryable = r.status == 429 or r.status == 408 or r.status >= 500
		error({
			message = format_http_error(
				retryable and "token refresh failed (temporary — will retry)" or "token refresh failed",
				r.status,
				body,
				secrets
			),
			kind = kind,
			status = r.status,
			retryable = retryable,
			retry_after_ms = mare.http.retry_after(r.headers or {}),
		}, 0)
	end
	if not body or type(body.access_token) ~= "string" or body.access_token == "" then
		error({
			message = "token refresh returned an unexpected response",
			kind = "transport",
			retryable = false,
		}, 0)
	end
	local next_refresh = (type(body.refresh_token) == "string" and body.refresh_token ~= "") and body.refresh_token
		or refresh_token
	return {
		type = "oauth",
		access = body.access_token,
		refresh = next_refresh,
		expires = compute_token_expires_ms(body.expires_in),
	}
end

--- Best-effort RFC 7009 token revocation (5 s timeout).
---@param oauth table
---@param record table
---@param http_opts? table
function M.revoke(oauth, record, http_opts)
	if type(oauth.revoke_url) ~= "string" or oauth.revoke_url == "" then
		return
	end
	local tok, hint = type(record) == "table" and record.refresh or nil, "refresh_token"
	if type(tok) ~= "string" or tok == "" then
		tok, hint = type(record) == "table" and record.access or nil, "access_token"
	end
	if type(tok) ~= "string" or tok == "" then
		return
	end
	local ok_url, why = M.validate_url(oauth.revoke_url, false)
	if not ok_url then
		error(("invalid OAuth revoke URL: %s"):format(why), 0)
	end
	http_opts = type(http_opts) == "table" and http_opts or {}
	local r = mare.http.request({
		method = "POST",
		url = oauth.revoke_url,
		form = {
			token = tok,
			token_type_hint = hint,
			client_id = oauth.client_id,
		},
		timeout_ms = REVOKE_TIMEOUT_MS,
		proxy = http_opts.proxy,
		connect_timeout_ms = http_opts.connect_timeout_ms,
		redirect = "same-origin",
	})
	if not r.ok then
		error(("revoking the %s failed (HTTP %d)"):format(hint, r.status), 0)
	end
end

return M

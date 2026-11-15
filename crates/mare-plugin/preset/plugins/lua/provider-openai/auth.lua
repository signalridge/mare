-- provider-openai.auth: credentials (ChatGPT OAuth token, API key) and the token refresh;
-- part of the `provider-openai` plugin (plugins/provider-openai.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local CLIENT_ID, AUTH_BASE = D.CLIENT_ID, D.AUTH_BASE

	local JWT_CLAIM = "https://api.openai.com/auth"
	local function decode_jwt(token)
		local payload = string.match(token or "", "^[^.]+%.([^.]+)")
		local raw = payload and mare.crypto.base64url_decode(payload)
		return raw and mare.json.decode(raw) or nil
	end

	local llm = ctx.llm

	local function oauth()
		return llm:auth_get("openai-codex")
	end
	-- whether a ChatGPT login exists, without reading it (status and readiness checks)
	local function has_oauth()
		return llm:has_auth("openai-codex")
	end
	local function api_key()
		return llm:api_key("openai", { "OPENAI_API_KEY" })
	end
	local function has_key()
		return llm:has_api_key("openai", { "OPENAI_API_KEY" })
	end

	-- refresh failures the user must act on (Codex login/src/auth/manager.rs:185-190, 1383-1401)
	local REFRESH_FAILED = {
		refresh_token_expired = "Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.",
		refresh_token_reused = "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.",
		refresh_token_invalidated = "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again.",
	}
	local function auth_http_opts(req_opts)
		local pc = llm:provider_config("openai") or {}
		local opts = type(req_opts) == "table" and req_opts or {}
		return {
			proxy = opts.proxy ~= nil and opts.proxy or pc.proxy,
			connect_timeout_ms = opts.connect_timeout_ms ~= nil and opts.connect_timeout_ms or pc.connect_timeout_ms,
		}
	end

	local function token_request(form, timeout_ms, req_opts)
		local http_opts = auth_http_opts(req_opts)
		local r = mare.http.request({
			method = "POST",
			url = (cfg.auth_base_url or AUTH_BASE) .. "/oauth/token",
			form = form,
			timeout_ms = timeout_ms or 30000,
			proxy = http_opts.proxy,
			connect_timeout_ms = http_opts.connect_timeout_ms,
			redirect = "same-origin",
		})
		local text = r:text()
		local body = mare.json.decode(text)
		if not r.ok or type(body) ~= "table" or not body.access_token then
			local code = type(body) == "table"
				and (type(body.error) == "table" and body.error.code or body.error or body.code)
			local known = code and REFRESH_FAILED[string.lower(tostring(code))]
			-- only a 401 or a known refresh-token code is permanent (log in again); 408, 429,
			-- 5xx and other failures are transient: reported, retried by the next request
			-- (Codex login/src/auth/manager.rs:1367-1376)
			if form.grant_type == "refresh_token" and (r.status == 401 or known) then
				error({
					message = known or "Your access token could not be refreshed. Please log out and sign in again.",
					kind = "auth",
				})
			elseif form.grant_type == "refresh_token" then
				local kind = (r.status == 429 and "rate_limit")
					or ((r.status == 408 or r.status >= 500) and "server")
					or "transport"
				error({
					message = ("token refresh failed (HTTP %d, temporary — will retry): %s"):format(
						r.status,
						text:sub(1, 300)
					),
					kind = kind,
					status = r.status,
					retry_after_ms = mare.http.retry_after(r.headers or {}),
				})
			end
			error("token request failed (" .. r.status .. "): " .. text:sub(1, 300))
		end
		local claims = decode_jwt(body.access_token) or {}
		local acct = claims[JWT_CLAIM] and claims[JWT_CLAIM].chatgpt_account_id
		-- the account's e-mail, shown masked by /status and `mare login status`
		local idc = body.id_token and decode_jwt(body.id_token) or {}
		local profile = claims["https://api.openai.com/profile"]
		local email = idc.email or (type(profile) == "table" and profile.email) or nil
		return {
			type = "oauth",
			access = body.access_token,
			refresh = body.refresh_token,
			expires = mare.task.now() + (body.expires_in or 3600) * 1000,
			account_id = acct,
			email = type(email) == "string" and email or nil,
		}
	end

	--- A valid ChatGPT token, refreshed when needed (pi ai/src/auth/resolve.ts:102-156, Codex
	--- manager.rs): refresh 5 minutes early; several mare processes (sub-agents) share auth.json,
	--- so the refresh runs under a cross-process lock and re-checks inside it — another process
	--- may have refreshed already (its token is used, the refresh token is not spent twice). A
	--- cancel only ends the wait for the lock, never a refresh in flight (the server would have
	--- rotated the token and the new one would be lost). The refresh itself has 15 s.
	local EARLY_MS = 5 * 60 * 1000
	local function fresh_oauth(force, cancel, req_opts)
		local a = oauth()
		if not a then
			return nil
		end
		local function valid(t)
			return t and t.expires and t.expires - EARLY_MS > mare.task.now()
		end
		if not force and valid(a) then
			return a
		end
		-- A cancelled admission withdraws its waiter, not an already dispatched rotation.
		-- The independent owner keeps the existing lock and 15s exchange through persistence.
		-- Codex @336b19ab26e0d4e36b16d8a21d668632cd800207 manager.rs:3744-3816,
		-- :1760-1802: refresh+persist one attempted generation; reject a changed login.
		local waiting = cancel and cancel:child() or mare.task.token()
		local withdraw <close> = setmetatable({}, {
			__close = function()
				waiting:cancel()
			end,
		})
		local owner = mare.task.spawn(function()
			local guard
			local release <close> = setmetatable({}, {
				__close = function()
					if guard then
						guard:release()
					end
				end,
			})
			local ok, res = pcall(function()
				guard = mare.lock.file(mare.paths.auth .. ".lock", { cancel = waiting, timeout_ms = 30000 })
				if waiting:is_cancelled() then
					error("OAuth preparation cancelled before dispatch", 0)
				end
				local d = oauth()
				if not d then
					return nil
				end
				if a.account_id and d.account_id and d.account_id ~= a.account_id then
					-- Codex manager.rs:1715: logged out / into another account meanwhile
					error({
						message = "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.",
						kind = "auth",
					})
				end
				if d.access ~= a.access and valid(d) then
					return d -- refreshed by another process while we waited
				end
				if not force and valid(d) then
					return d
				end
				if waiting:is_cancelled() then
					error("OAuth preparation cancelled before dispatch", 0)
				end
				local n = token_request(
					{ grant_type = "refresh_token", refresh_token = d.refresh, client_id = CLIENT_ID },
					15000,
					req_opts
				)
				n.refresh = n.refresh or d.refresh
				n.account_id = n.account_id or d.account_id
				if not llm:auth_set("openai-codex", n, { locked = true, expected = d }) then
					error({ message = "Account credentials changed during refresh.", kind = "auth" }, 0)
				end
				return n
			end)
			return ok, res
		end)
		local ok, res = owner:wait()
		if not ok then
			error(res, 0)
		end
		return res
	end

	return {
		llm = llm,
		oauth = oauth,
		has_oauth = has_oauth,
		api_key = api_key,
		has_key = has_key,
		token_request = token_request,
		fresh_oauth = fresh_oauth,
	}
end
